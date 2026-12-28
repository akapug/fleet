//! Live `/team` (process tree + exact-session child census) and `/roster` (9 capability dots +
//! autofold + can-work + last-turn + code-mode + live children) enrichment over the single `SeatWalk` pass.

use crate::backing::{
    open_read, read_cached_append_tail_bytes, read_cached_bounded_bytes, read_tail_unheld, settled_dir_stamp,
    settled_file_stamp, FileStamp, PageData, ReadError,
};
use crate::seat_walk::{ChildCensus, RosterSources};
use fleetd_chat::store::{seat_key, ChatStore};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript;
use fleetd_seats::census::{Census, Row as ProcRow};
use fleetd_seats::host::Settings as SeatSettings;
use fleetd_seats::recipe::{Lookup, Settings as RecipeSettings};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const STALE_TURN_S: f64 = 3600.0;
const RECENT_UNANSWERED_S: u64 = 3600;
const RULES_WINDOW_S: f64 = 86_400.0;
const MEMO_FRESH_S: f64 = 1800.0;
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
const MEMO_UNANSWERED_CACHE_MAX: usize = 16;
const MEMO_MOODS_CACHE_MAX: usize = 16;
const STOP_SLOTS_MAX_FILES: usize = 512;
const TRANSCRIPT_RULES_CACHE_MAX: usize = 256;
const PACKED_RULES_CACHE_MAX: usize = 256;
const PACKED_STREAM_LINE_CAP: usize = 256 << 10;
const PACKED_STREAM_OVERLAP: usize = 192;
const PACKED_STREAM_MAX_IDS: usize = 2048;
const TRANSCRIPT_RULES_STEPS: [u64; 3] = [1 << 20, 4 << 20, 16 << 20];
const TRANSCRIPT_RULES_MAX_BYTES: u64 = 16 << 20;
const TRANSCRIPT_RULES_MARK_BYTES: usize = 256;
const DEVIN_TALK_MAX_NODES: usize = 4096;
const DEVIN_RULES_CACHE_MAX: usize = 64;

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
    #[cfg(test)]
    if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == "settings.json" || n == "settings.local.json") {
        TEST_SETTINGS_JSON_PARSES.with(|c| c.set(c.get() + 1));
    }
    match serde_json::from_slice::<Value>(&bytes) { Ok(Value::Object(map)) => Ok(Some(map)), Ok(_) => Err("expected JSON object".into()), Err(e) => Err(e.to_string()) }
}

type SeatMemo = (Option<i64>, Option<i64>, Option<i64>);
type ParsedSeatsRow = (Option<f64>, String, SeatMemo);
type ParsedSlotRow = (f64, String, SeatMemo);
type SlotFileEntry = (String, PathBuf);
type CachedSlotDir = (u64, FileStamp, Vec<SlotFileEntry>);

/// When, which agent, and whether the server's own absence explains the miss.
type ParsedUnansweredRow = (Option<f64>, String, bool);
type ParsedMoodsMap = HashMap<String, (String, f64, bool)>;

#[derive(Default)]
struct MemoCache {
    tick: u64,
    seats_jsonl: HashMap<PathBuf, (u64, FileStamp, Vec<ParsedSeatsRow>)>,
    slots_dirs: HashMap<PathBuf, CachedSlotDir>,
    slot_files: HashMap<PathBuf, (u64, FileStamp, Option<ParsedSlotRow>)>,
    unanswered: HashMap<PathBuf, (u64, FileStamp, Vec<ParsedUnansweredRow>)>,
    moods: HashMap<PathBuf, (u64, FileStamp, ParsedMoodsMap)>,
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
            let bound = MEMO_SEATS_CACHE_MAX
                + MEMO_SLOTS_DIR_CACHE_MAX
                + MEMO_SLOT_FILE_CACHE_MAX
                + MEMO_UNANSWERED_CACHE_MAX
                + MEMO_MOODS_CACHE_MAX;
            let r = Reading::new("console.roster.memo_cache", "roster.rs:MEMO_CACHE", "stat-keyed seats.jsonl, stopguard-slots, unanswered, and moods cache")
                .bound(bound);
            let Some(held) = MEMO_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                r.entries(c.seats_jsonl.len() + c.slots_dirs.len() + c.slot_files.len() + c.unanswered.len() + c.moods.len())
            })])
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
    read_seats_memos_pair(global_dir, chat_dir, now, fresh_s, fresh_s).0
}

fn read_seats_memos_pair(
    global_dir: Option<&Path>,
    chat_dir: &Path,
    now: f64,
    fresh_s: f64,
    team_fresh_s: f64,
) -> (HashMap<String, SeatMemo>, HashMap<String, SeatMemo>) {
    #[cfg(test)]
    TEST_SEATS_MEMOS_CALLS.with(|c| c.set(c.get() + 1));
    let mut out = HashMap::new();
    let mut team = HashMap::new();
    let max_s = fresh_s.max(team_fresh_s);
    for (at, seat, memo) in parsed_seats_jsonl(&chat_dir.join("seats.jsonl")) {
        if at.is_some_and(|t| now - t > max_s) {
            continue;
        }
        if !at.is_some_and(|t| now - t > fresh_s) {
            out.insert(seat.clone(), memo);
        }
        if !at.is_some_and(|t| now - t > team_fresh_s) {
            team.insert(seat, memo);
        }
    }
    if let Some(g) = global_dir {
        for (stem, path) in list_stopguard_slot_files(&g.join(".state")) {
            let Some((at, seat, memo)) = parsed_slot_file(&path, &stem) else { continue };
            let age = now - at;
            if (0.0..fresh_s).contains(&age) {
                out.insert(seat.clone(), memo);
            }
            if (0.0..team_fresh_s).contains(&age) {
                team.insert(seat, memo);
            }
        }
    }
    (out, team)
}

/// Where the mood files live: `<global>/.state` when its history or seat files are there, else the front's own state root
/// (the same two places `read_moods` reads).
fn mood_state_dir(state_root: &Path, global_dir: &Path) -> PathBuf {
    let g = global_dir.join(".state");
    if g.join("seat-mood.jsonl").is_file() || g.join("seat-mood").is_dir() { g } else { state_root.to_path_buf() }
}

/// [`fleetd_seats::home::left`] of one of the page's rows.
pub(crate) fn has_left(rec: &Map<String, Value>, rest_dir: &Path, now: f64) -> bool {
    let word = |key: &str| rec.get(key).and_then(Value::as_str).unwrap_or("");
    fleetd_seats::home::left(rest_dir, word("seat"), rec, word("state"), now)
}

pub(crate) fn mood_rollup(records: &[Value], state_root: &Path, global_dir: &Path) -> Value {
    let seats: Vec<(String, Value)> = records.iter()
        .filter(|r| r.get("state").and_then(Value::as_str) != Some("Retired"))
        .filter_map(|r| r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map(|s| (s.to_owned(), r.get("project").cloned().unwrap_or(Value::Null))))
        .collect();
    fleetd_seats::mood::rollup(&mood_state_dir(state_root, global_dir), &seats, &fleetd_seats::mood::Knobs::read(&Map::new()), now_s())
}

fn ask_dot(mood_dir: &Path, seat: &str, said_at: Option<f64>, elsewhere: bool, now: f64) -> Value {
    // fail-open-allow: an ask mark that does not read is a cell that says no ask, never a wrong mood
    let asks: Vec<f64> = fleetd_infra::fs::read_no_follow(&mood_dir.join("seat-mood").join(format!("{}.asked", seat.to_lowercase())), 1 << 20, false).ok()
        .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|mark| mark["asks"].as_array().map(|a| a.iter().filter_map(Value::as_f64).filter(|at| *at > said_at.unwrap_or(0.0)).collect()))
        .unwrap_or_default();
    match asks.last() {
        Some(last) if asks.len() > 1 => dot_obj("partial", format!("asked {} times, no answer", asks.len()), Some(age_since(now, *last))),
        Some(last) => dot_obj("ok", "asked, no answer yet", Some(age_since(now, *last))),
        None if elsewhere && said_at.is_none() => dot_obj("ok", "no check-in found", None),
        None => dot_obj("ok", "not asked since it last said", said_at.map(|at| age_since(now, at))),
    }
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

fn is_resting(rest_dir: &Path, seat: &str, now: f64) -> bool {
    matches!(
        fleetd_seats::wake::read::rest_record_in(rest_dir, seat),
        fleetd_seats::wake::Reader::Read(rest) if !fleetd_seats::wake::rest::over(&rest, now)
    )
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
    let mood_dir = mood_state_dir(state_root, global_dir);
    let knobs = fleetd_seats::mood::Knobs::read(&Map::new());
    let roll = mood_rollup(records, state_root, global_dir);
    // The day's totals hold the agents still here; a row that left keeps its cell and counts nowhere.
    let seat_names: Vec<String> = records.iter()
        .filter_map(Value::as_object)
        .filter(|r| !has_left(r, &rest_dir, now))
        .filter_map(|r| r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    let here: std::collections::HashSet<&str> = seat_names.iter().map(String::as_str).collect();
    let day = fleetd_seats::mood::day_series(&mood_dir, &seat_names, &knobs, now);
    let by_seat: HashMap<&str, &Value> = roll["seats"].as_array().into_iter().flatten()
        .filter_map(|r| r["seat"].as_str().map(|s| (s, r))).collect();
    let (mut unhappy, mut longest_unhappy_s, mut no_checkin, mut unread_count) = (0u64, None::<u64>, 0u64, 0u64);
    let mut unhappy_seats = Vec::new();
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(seat_name) = obj.get("seat").and_then(Value::as_str).map(str::to_owned) else { continue };
        let series_24h = day["seats"].get(&seat_name).and_then(Value::as_array).filter(|a| !a.is_empty()).cloned();
        let day_unread = day.get("unread").and_then(|u| u.get(&seat_name)).and_then(Value::as_str).map(str::to_owned);
        if here.contains(seat_name.as_str()) {
            if day_unread.is_some() && series_24h.is_none() {
                unread_count += 1;
            } else if series_24h.is_none() {
                no_checkin += 1;
            }
            if let Some(since) = day["unhappy_since"].get(&seat_name).and_then(Value::as_f64) {
                if !is_resting(&rest_dir, &seat_name, now) {
                    unhappy += 1;
                    let dur = (now - since).max(0.0) as u64;
                    longest_unhappy_s = Some(longest_unhappy_s.map_or(dur, |prev| prev.max(dur)));
                    unhappy_seats.push(json!({"seat": seat_name, "since": since}));
                }
            }
        }
        if let Some(row) = by_seat.get(seat_name.as_str()) {
            let down_since = obj.get("state").and_then(Value::as_str)
                .and_then(|state| events["down"][format!("{seat_name}#{state}")].as_f64());
            if let Some(at) = down_since { obj.insert("down_since".into(), json!(at)); }
            let measured = row["source"] == "measured";
            let said = if measured { row["measured"]["reason"].as_str().or_else(|| row["measured"]["state"].as_str()) } else {
                ["blocker", "why", "word"].iter().find_map(|k| row["report"][*k].as_str())
            };
            let at = row["age_s"].as_f64().map(|age| now - age);
            let old = at.is_some_and(|at| now - at > old_s || state_changed_at(obj, down_since, &rest_dir).is_some_and(|changed| changed > at));
            let mut mood = json!({"level": row["level"], "mood": row["mood"], "face": row["face"], "stale": row["stale"], "old": old, "at": at,
                "blocked": !measured && row["report"]["blocker"].is_string(),
                "age_s": row["age_s"].as_f64().map(|a| a as u64), "said": said.unwrap_or(""), "source": row["source"]});
            if let Some(why) = row.get("unread").and_then(Value::as_str).or(day_unread.as_deref()) {
                mood["unread"] = json!(why);
            }
            obj.entry("mood").or_insert(mood);
        }
        if let (Some(series), Some(m)) = (series_24h, obj.get_mut("mood").and_then(Value::as_object_mut)) {
            m.entry("series_24h").or_insert(Value::Array(series));
        }
    }
    let here_count = here.len() as u64;
    if here_count > 0 || day["checkins"].as_u64().unwrap_or(0) > 0 || unhappy > 0 {
        let mut mood_day = json!({
            "window_s": day["window_s"],
            "seats": here_count,
            "no_checkin": no_checkin,
            "rated": day["rated"],
            "fives": day["fives"],
            "fives_share": day["fives_share"],
            "checkins": day["checkins"],
            "unhappy": unhappy,
            "longest_unhappy_s": longest_unhappy_s,
        });
        if unread_count > 0 {
            mood_day["unread"] = json!(unread_count);
        }
        if !unhappy_seats.is_empty() {
            mood_day["unhappy_seats"] = Value::Array(unhappy_seats);
        }
        data.facts.insert("mood_day".into(), mood_day);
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
    enrich_team_with_memos(data, census, child_census, &memos, now);
}

fn enrich_team_with_memos(
    data: &mut PageData,
    census: Option<&Census>,
    child_census: Option<&dyn ChildCensus>,
    memos: &HashMap<String, SeatMemo>,
    now: f64,
) {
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
    let mut of_program = BTreeMap::new();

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
                of_program.insert(seat.clone(), cc.of_program(obj, &root_pids));
                None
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

    let mut snap = if proved.is_empty() { BTreeMap::new() } else { cc.snapshot(&proved, now) };
    snap.append(&mut of_program);
    let started = cc.started();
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
        match &started {
            Ok(rows) => if let Some(Value::Array(agents)) = obj.get_mut("agents") {
                agents.extend(rows.iter().filter(|(of, _)| of.eq_ignore_ascii_case(&seat)).map(|(_, row)| row.clone()));
            },
            Err(why) => { obj.entry("agents_why").or_insert_with(|| json!(format!("UNKNOWN: the helpers fleet started did not read ({why})"))); }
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

const SEEN_DIR_CACHE_MAX: usize = 16;
type CachedSeenDir = (u64, FileStamp, Vec<(String, PathBuf)>);

#[derive(Default)]
struct SeenDirCache {
    tick: u64,
    dirs: HashMap<PathBuf, CachedSeenDir>,
}

static SEEN_DIR_CACHE: OnceLock<Mutex<SeenDirCache>> = OnceLock::new();

fn seen_dir_cache() -> &'static Mutex<SeenDirCache> {
    SEEN_DIR_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.seen_dir_cache",
                "roster.rs:SEEN_DIR_CACHE",
                "stat-keyed .seen.* directory listing cache",
            )
            .bound(SEEN_DIR_CACHE_MAX);
            let Some(held) = SEEN_DIR_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.dirs.len()))])
        });
        Mutex::new(SeenDirCache::default())
    })
}

fn list_seen_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let stamp = settled_dir_stamp(dir);
    if let Some(st) = stamp {
        if let Ok(mut c) = seen_dir_cache().lock() {
            if c.dirs.get(dir).is_some_and(|(_, s, _)| *s == st) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.dirs.get_mut(dir) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    #[cfg(test)]
    TEST_SEEN_DIR_SCANS.with(|c| c.set(c.get() + 1));
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else { return files };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some(key) = name.strip_prefix(".seen.") else { continue };
        files.push((key.to_owned(), entry.path()));
    }
    if let Some(st) = stamp {
        if settled_dir_stamp(dir) == Some(st) {
            if let Ok(mut c) = seen_dir_cache().lock() {
                while c.dirs.len() >= SEEN_DIR_CACHE_MAX && !c.dirs.contains_key(dir) {
                    let Some(oldest) = c.dirs.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                        break;
                    };
                    c.dirs.remove(&oldest);
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.dirs.insert(dir.to_path_buf(), (tick, st, files.clone()));
            }
        }
    }
    files
}

fn read_seen_beats(store: &ChatStore) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for dir in [store.state_path("seen", ""), store.chat_dir.clone()] {
        for (key, path) in list_seen_files(&dir) {
            let Ok(at) = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(|t| t.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()))
            else {
                continue;
            };
            let slot = out.entry(key).or_insert(0.0);
            if at > *slot {
                *slot = at;
            }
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
    if let Some(lock) = TRANSCRIPT_RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).entries.retain(|(p, _), _| p != path);
    }
    if let Some(lock) = PLAIN_RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).entries.remove(path);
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
    /// The newest miss that was the server's absence and not the agent's; 0 is none.
    away_ts: f64,
}

/// A dial nobody answered is the server away, not the agent's fault, when this many agents missed one within
/// [`AWAY_WITHIN_S`] of it (a planned stop, a crash, a switch of version). One agent that cannot dial alone is its own.
const AWAY_AGENTS: usize = 3;
const AWAY_WITHIN_S: f64 = 60.0;

fn mark_server_away(rows: &mut [ParsedUnansweredRow]) {
    let mut dials: Vec<(f64, usize)> = rows.iter().enumerate().filter_map(|(i, r)| r.2.then_some((r.0?, i))).collect();
    dials.sort_by(|a, b| a.0.total_cmp(&b.0));
    let away: Vec<bool> = rows.iter().map(|r| {
        let Some(at) = r.0.filter(|_| r.2) else { return false };
        let from = dials.partition_point(|d| d.0 < at - AWAY_WITHIN_S);
        let mut agents: Vec<&str> = Vec::new();
        dials[from..].iter().take_while(|d| d.0 <= at + AWAY_WITHIN_S).any(|d| {
            let seat = rows[d.1].1.as_str();
            if !agents.contains(&seat) {
                agents.push(seat);
            }
            agents.len() >= AWAY_AGENTS
        })
    }).collect();
    for (row, away) in rows.iter_mut().zip(away) {
        row.2 = away;
    }
}

fn parsed_unanswered_rows(path: &Path) -> Vec<ParsedUnansweredRow> {
    let stamp = settled_file_stamp(path);
    if let Some(st) = stamp {
        if let Ok(mut c) = memo_cache().lock() {
            if c.unanswered.get(path).is_some_and(|(_, s, _)| *s == st) {
                let tick = c.next_tick();
                if let Some(entry) = c.unanswered.get_mut(path) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut rows = Vec::new();
    if let Ok((raw, start)) = read_tail_unheld(path, MAX_TAIL_BYTES as usize) {
        let slice: &[u8] = if start > 0 {
            if let Some(nl) = raw.iter().position(|&b| b == b'\n') { &raw[nl + 1..] } else { &[] }
        } else {
            &raw
        };
        for line in slice.split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
            let ev = obj.get("event").and_then(Value::as_str).unwrap_or("");
            if crate::unanswered::is_cli_verb_event(ev)
                || obj.get("why").and_then(Value::as_str) == Some(crate::unanswered::CLIENT_REFUSED)
            {
                continue;
            }
            if let Some(seat) = non_empty(&obj, "seat") {
                let dial = obj.get("why").and_then(Value::as_str) == Some("dial_failed");
                rows.push((field_epoch_s(&obj, &["at", "ts"]), seat.to_owned(), dial));
            }
        }
    }
    mark_server_away(&mut rows);
    if let Some(st) = stamp {
        if settled_file_stamp(path) == Some(st) {
            if let Ok(mut c) = memo_cache().lock() {
                MemoCache::bound_map(&mut c.unanswered, MEMO_UNANSWERED_CACHE_MAX);
                let tick = c.next_tick();
                c.unanswered.insert(path.to_path_buf(), (tick, st, rows.clone()));
            }
        }
    }
    rows
}

fn read_unanswered(state_root: &Path, now: f64) -> HashMap<String, UnansweredStats> {
    let mut out: HashMap<String, UnansweredStats> = HashMap::new();
    let floor = now - RULES_WINDOW_S;
    for (ts_opt, seat, away) in parsed_unanswered_rows(&state_root.join("hooks-unanswered.jsonl")) {
        let ts = ts_opt.unwrap_or(now);
        if ts < floor {
            continue;
        }
        let e = out.entry(seat).or_default();
        if away {
            e.away_ts = e.away_ts.max(ts);
            continue;
        }
        e.total += 1;
        if age_since(now, ts) < RECENT_UNANSWERED_S {
            e.recent += 1;
        }
        e.newest_ts = e.newest_ts.max(ts);
    }
    out
}

fn read_moods(state_root: &Path, global_dir: &Path) -> HashMap<String, (String, f64, bool)> {
    let primary = global_dir.join(".state/seat-mood.jsonl");
    let path = if primary.is_file() { primary } else { state_root.join("seat-mood.jsonl") };
    let stamp = settled_file_stamp(&path);
    if let Some(st) = stamp {
        if let Ok(mut c) = memo_cache().lock() {
            if c.moods.get(&path).is_some_and(|(_, s, _)| *s == st) {
                let tick = c.next_tick();
                if let Some(entry) = c.moods.get_mut(&path) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut out = HashMap::new();
    let read_ok = if let Ok((raw, start)) = read_tail_unheld(&path, MAX_TAIL_BYTES as usize) {
        let slice: &[u8] = if start > 0 {
            if let Some(nl) = raw.iter().position(|&b| b == b'\n') { &raw[nl + 1..] } else { &[] }
        } else {
            &raw
        };
        for line in slice.split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
            let (Some(seat), Some(mood)) = (non_empty(&obj, "seat"), non_empty_any(&obj, &["mood", "word"])) else { continue };
            let at = field_epoch_s(&obj, &["at", "ts"]).unwrap_or(0.0);
            out.insert(seat.to_owned(), (mood.to_owned(), at, obj.get("source").and_then(Value::as_str) == Some("measured")));
        }
        true
    } else {
        false
    };
    if read_ok {
        if let Some(st) = stamp {
            if settled_file_stamp(&path) == Some(st) {
                if let Ok(mut c) = memo_cache().lock() {
                    MemoCache::bound_map(&mut c.moods, MEMO_MOODS_CACHE_MAX);
                    let tick = c.next_tick();
                    c.moods.insert(path, (tick, st, out.clone()));
                }
            }
        }
    }
    out
}

const SETTINGS_SUMMARY_CACHE_MAX: usize = 256;
type CachedSettingsSummary = (u64, FileStamp, std::sync::Arc<SettingsSummary>);

#[derive(Clone, Debug, Default)]
struct SettingsSummary {
    hook_programs: Vec<(String, String)>,
    code_mode_env: bool,
}

#[derive(Default)]
struct SettingsSummaryCache {
    tick: u64,
    entries: HashMap<PathBuf, CachedSettingsSummary>,
}

static SETTINGS_SUMMARY_CACHE: OnceLock<Mutex<SettingsSummaryCache>> = OnceLock::new();

fn settings_summary_cache() -> &'static Mutex<SettingsSummaryCache> {
    SETTINGS_SUMMARY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.settings_summary_cache",
                "roster.rs:SETTINGS_SUMMARY_CACHE",
                "stat-keyed compact settings.json summary cache",
            )
            .bound(SETTINGS_SUMMARY_CACHE_MAX);
            let Some(held) = SETTINGS_SUMMARY_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(SettingsSummaryCache::default())
    })
}

fn read_settings_summary(path: &Path) -> Result<Option<std::sync::Arc<SettingsSummary>>, String> {
    let stamp = settled_file_stamp(path);
    if let Some(st) = stamp {
        if let Ok(mut c) = settings_summary_cache().lock() {
            if c.entries.get(path).is_some_and(|(_, s, _)| *s == st) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(path) {
                    entry.0 = tick;
                    return Ok(Some(std::sync::Arc::clone(&entry.2)));
                }
            }
        }
    }
    let Some(doc) = read_json_obj(path, MAX_SETTINGS_BYTES)? else {
        return Ok(None);
    };
    let mut hook_programs = Vec::new();
    if let Some(hooks) = doc.get("hooks").and_then(Value::as_object) {
        for (ev, groups) in hooks {
            for grp in groups.as_array().into_iter().flatten() {
                for hook in grp.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                    let Some(prog) = hook
                        .get("command")
                        .and_then(Value::as_str)
                        .and_then(|c| c.split_whitespace().next())
                        .filter(|p| p.starts_with('/'))
                    else {
                        continue;
                    };
                    hook_programs.push((ev.clone(), prog.to_owned()));
                }
            }
        }
    }
    let code_mode_env = doc
        .get("env")
        .and_then(Value::as_object)
        .and_then(|e| e.get(fleetd_seats::seathooks::CODE_MODE_ENV))
        .is_some_and(|v| v.as_str() == Some("1") || v.as_bool() == Some(true));
    let summary = std::sync::Arc::new(SettingsSummary { hook_programs, code_mode_env });
    if let Some(st) = stamp {
        if settled_file_stamp(path) == Some(st) {
            if let Ok(mut c) = settings_summary_cache().lock() {
                while c.entries.len() >= SETTINGS_SUMMARY_CACHE_MAX && !c.entries.contains_key(path) {
                    let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                        break;
                    };
                    c.entries.remove(&oldest);
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(path.to_path_buf(), (tick, st, std::sync::Arc::clone(&summary)));
            }
        }
    }
    Ok(Some(summary))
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
        let Ok(Some(summary)) = read_settings_summary(&path) else { continue };
        read_any = true;
        for (ev, prog) in &summary.hook_programs {
            checked += 1;
            if !Path::new(prog).exists() { missing.push(format!("{ev}: {prog}")); }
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

/// The Code Mode dot's first half, from the seat's record and its home's settings: `Ok` when Code Mode is set, so the
/// conversation decides ([`code_mode_talk`]); `Err` is the dot unless the conversation uses it all the same.
fn code_mode_set(rec: &Map<String, Value>, seat: &str, opted_seats: &std::collections::HashSet<String>) -> Result<(), Value> {
    match rec.get("harness").and_then(Value::as_str).unwrap_or("") {
        "claude-native" => {}
        "" => return Err(dot_obj("unknown", "seat record names no program", None)),
        _ => return Err(dot_obj("n/a", "not offered", None)),
    }
    let opted = opted_seats.contains(seat);
    let unset = |why: &str| {
        if opted { dot_obj("disagree", format!("seatconfig.code_mode_seats names this seat, but {why}"), None) }
        else { dot_obj("n/a", "not set", None) }
    };
    let Some(ch) = non_empty(rec, "config_home") else {
        return Err(if opted { dot_obj("unknown", "record names no config home", None) } else { unset("") });
    };
    match read_settings_summary(&Path::new(ch).join("settings.json")) {
        Ok(Some(summary)) => {
            if summary.code_mode_env { Ok(()) } else { Err(unset("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE is not set")) }
        }
        Ok(None) => Err(unset("settings.json is absent")),
        Err(why) => Err(dot_obj("unknown", format!("settings.json unreadable: {why}"), None)),
    }
}

/// The dot of a seat with Code Mode set: what its conversation's newest own call says. A call from before the program
/// started says nothing about this one.
fn code_mode_talk(talk: Option<&Result<TranscriptRulesHit, String>>, started_at: Option<f64>, now: f64) -> Value {
    let hit = match talk {
        Some(Ok(hit)) => hit,
        Some(Err(why)) => return dot_obj("unknown", format!("transcript unreadable: {why}"), None),
        None => return dot_obj("unknown", "no readable transcript for this seat", None),
    };
    match hit.call.filter(|c| started_at.is_none_or(|at| c.at >= at)) {
        // Just started: nothing to judge, and not a fault that keeps it from being ready.
        None => dot_obj("n/a", "no call seen since its start", None),
        Some(c) if c.repl => dot_obj("trusted", format!("used {} ago", crate::render::ago_words(age_since(now, c.at))), None),
        Some(_) => dot_obj("disagree", "Code Mode is set, this conversation does not use it", None),
    }
}

/// The newest call the main conversation made itself: whether it was a Code Mode script's (or the wait on one), and when.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OwnCall {
    repl: bool,
    at: f64,
}

/// The newest [`OwnCall`] in these transcript lines. Calls a script makes inside (ids `repl_`), side chains and virtual
/// rows are not the conversation's own; the resume notice that pins a session off counts as an ordinary call.
fn newest_own_call(bytes: &[u8]) -> Option<OwnCall> {
    bytes.rsplit(|&b| b == b'\n').find_map(|line| {
        let text = std::str::from_utf8(line).ok()?;
        if !text.contains("\"tool_use\"") && !text.contains(transcript::CODE_MODE_OFF_NOTE) {
            return None;
        }
        let row: Value = serde_json::from_str(text).ok()?;
        if ["isSidechain", "isVirtual"].iter().any(|k| row.get(*k) == Some(&Value::Bool(true))) {
            return None;
        }
        let repl = match row.get("type").and_then(Value::as_str)? {
            "system" if row.get("content").and_then(Value::as_str).is_some_and(|c| c.contains(transcript::CODE_MODE_OFF_NOTE)) => false,
            "assistant" => {
                let call = row.pointer("/message/content")?.as_array()?.iter().rev().find(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && !b.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with("repl_"))
                })?;
                let name = call.get("name").and_then(Value::as_str)?;
                name == "Poll" || transcript::REPL_TOOLS.contains(&name)
            }
            _ => return None,
        };
        let at = UtcTimestamp::parse_iso_utc(row.get("timestamp")?.as_str()?)?.as_unix_f64();
        Some(OwnCall { repl, at })
    })
}

#[derive(Clone, Debug)]
struct ExpectedRule {
    id: String,
    pin_ts: Option<f64>,
}

/// When the rule was written. The store keeps no time of a later `store pin`, and `last_updated` moves at every edit, so
/// it would excuse an old rule that is really missing. `stated_ts` is never later than the pin.
fn rule_pin_ts(e: &fleetd_store::store_model::StoreEntry) -> Option<f64> {
    let ts = fleetd_store::store_model::recency(&e.stated_ts);
    (ts > 0.0).then_some(ts)
}

fn seat_started_at(rec: &Map<String, Value>) -> Option<f64> {
    field_epoch_s(rec, &["started_at", "ts"]).filter(|&t| t > 0.0)
}

/// Partition `expected` into `(found, owed_total, newer_excluded)` against `found_mask` and the
/// agent's last start-or-compaction timestamp `seat_since`. Any rule already present counts as
/// found/owed; a missing rule whose pin time is newer than `seat_since` is not owed yet.
fn summarize_rules(expected: &[ExpectedRule], found_mask: &[bool], seat_since: Option<f64>) -> (usize, usize, usize) {
    let mut found = 0usize;
    let mut owed = 0usize;
    let mut newer = 0usize;
    for (i, rule) in expected.iter().enumerate() {
        if found_mask.get(i).copied().unwrap_or(false) {
            found += 1;
            owed += 1;
        } else if let (Some(since), Some(pin_ts)) = (seat_since, rule.pin_ts) {
            if pin_ts > since {
                newer += 1;
            } else {
                owed += 1;
            }
        } else {
            owed += 1;
        }
    }
    (found, owed, newer)
}

fn format_rules_reading(found: usize, total: usize, place: &str, newer: usize) -> String {
    if newer > 0 {
        format!("{found} of {total} rules {place} (+{newer} new, comes at its next start)")
    } else {
        format!("{found} of {total} rules {place}")
    }
}

#[derive(Clone, Debug)]
struct TranscriptRulesHit {
    found: usize,
    found_mask: Vec<bool>,
    after_compaction: bool,
    compact_at: Option<f64>,
    over_window: bool,
    mtime_s: Option<f64>,
    call: Option<OwnCall>,
}

#[derive(Clone)]
struct IncrementalRulesCursor {
    offset: u64,
    head_mark: Vec<u8>,
    tail_mark: Vec<u8>,
    found_mask: Vec<bool>,
    after_compaction: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<OwnCall>,
}

#[derive(Clone)]
struct TranscriptRulesEntry {
    tick: u64,
    stamp: Option<FileStamp>,
    dev: u64,
    ino: u64,
    inc: Option<IncrementalRulesCursor>,
    hit: TranscriptRulesHit,
}

#[derive(Default)]
struct TranscriptRulesCache {
    tick: u64,
    entries: HashMap<(PathBuf, u64), TranscriptRulesEntry>,
}

static TRANSCRIPT_RULES_CACHE: OnceLock<Mutex<TranscriptRulesCache>> = OnceLock::new();

fn transcript_rules_cache() -> &'static Mutex<TranscriptRulesCache> {
    TRANSCRIPT_RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.transcript_rules_cache",
                "roster.rs:TRANSCRIPT_RULES_CACHE",
                "stat- and append-cursor-keyed transcript always-on rules presence cache",
            )
            .bound(TRANSCRIPT_RULES_CACHE_MAX);
            let Some(held) = TRANSCRIPT_RULES_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|((p, _), e)| {
                        let inc_b = e.inc.as_ref().map_or(0, |ic| {
                            ic.head_mark.capacity() + ic.tail_mark.capacity() + ic.found_mask.capacity()
                        });
                        (p.as_os_str().len() + inc_b + e.hit.found_mask.capacity() + 160) as u64
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(TranscriptRulesCache::default())
    })
}

fn read_mark_at(file: &mut fs::File, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn scan_chunk_into_mask(chunk: &[u8], expected: &[String], mask: &mut [bool]) {
    if chunk.is_empty() || mask.iter().all(|&b| b) {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    for (slot, id) in mask.iter_mut().zip(expected.iter()) {
        if !*slot && has_injected_rule_id(&text, id) {
            *slot = true;
        }
    }
}

fn store_transcript_rules_entry(key: (PathBuf, u64), mut entry: TranscriptRulesEntry) {
    if let Ok(mut c) = transcript_rules_cache().lock() {
        if !c.entries.contains_key(&key) {
            while c.entries.len() >= TRANSCRIPT_RULES_CACHE_MAX {
                let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                    break;
                };
                c.entries.remove(&oldest);
            }
        }
        c.tick = c.tick.wrapping_add(1);
        entry.tick = c.tick;
        c.entries.insert(key, entry);
    }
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

fn find_last_compact_boundary(bytes: &[u8]) -> Option<(usize, Option<f64>)> {
    let mut search_end = bytes.len();
    while search_end > 0 {
        let pos = bytes[..search_end]
            .windows(b"compact_boundary".len())
            .rposition(|w| w == b"compact_boundary")?;
        let line_start = bytes[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = bytes[pos..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| pos + i);
        let line = &bytes[line_start..line_end];
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
            if let Some(at) = transcript::compact_boundary(&obj) {
                return Some((line_end.min(bytes.len()), at));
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
        if crate::seat_culture::vendor_cli_word(rec) == Some("agy") {
            let home = crate::seat_culture::effective_home(rec, user_home)?;
            let p = home
                .join(".gemini/antigravity-cli/brain")
                .join(session)
                .join(".system_generated/logs/transcript.jsonl");
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
                return Some(p);
            }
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

#[derive(Clone)]
struct PackedRulesEntry {
    tick: u64,
    stamp: FileStamp,
    cut: bool,
    after_compaction: bool,
    compact_at: Option<f64>,
    found_ids: BTreeSet<String>,
    mtime_s: Option<f64>,
}

#[derive(Default)]
struct PackedRulesCache {
    tick: u64,
    entries: HashMap<PathBuf, PackedRulesEntry>,
}

static PACKED_RULES_CACHE: OnceLock<Mutex<PackedRulesCache>> = OnceLock::new();

fn packed_rules_cache() -> &'static Mutex<PackedRulesCache> {
    PACKED_RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.packed_rules_cache",
                "roster.rs:PACKED_RULES_CACHE",
                "rule-set-independent stat-keyed packed (.jsonl.zst) injected-rule-id summary cache",
            )
            .bound(PACKED_RULES_CACHE_MAX);
            let Some(held) = PACKED_RULES_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|(p, e)| {
                        let ids_b: usize = e.found_ids.iter().map(|s| s.capacity() + 24).sum();
                        (p.as_os_str().len() + ids_b + 128) as u64
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(PackedRulesCache::default())
    })
}

fn is_standard_rule_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn extract_injected_rule_ids(text: &str, mut on_id: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    for tag in ["PREMISE", "MOVE", "PRIOR", "LEXICON", "REF"] {
        let mut off = 0usize;
        while let Some(rel) = text[off..].find(tag) {
            let pos = off + rel;
            let preceded_ok = pos == 0 || !(bytes[pos - 1].is_ascii_uppercase() || bytes[pos - 1] == b'_');
            let mut p = pos + tag.len();
            if preceded_ok {
                let max_prefix = (p + 32).min(bytes.len());
                while p < max_prefix && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                // Optional numeric weight (e.g. `PRIOR 0.90 id:`), only skipped when followed by whitespace.
                let num_start = p;
                while p < max_prefix && (bytes[p].is_ascii_digit() || bytes[p] == b'.') {
                    p += 1;
                }
                if p > num_start && p < max_prefix && bytes[p].is_ascii_whitespace() {
                    while p < max_prefix && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                } else {
                    p = num_start;
                }
                let id_start = p;
                let max_id = (id_start + 128).min(bytes.len());
                while p < max_id && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b'_' | b'.')) {
                    p += 1;
                }
                if p > id_start && bytes.get(p) == Some(&b':') {
                    on_id(&text[id_start..p]);
                }
            }
            off = pos + tag.len();
        }
    }
}

/// Stream a packed (`.jsonl.zst`) transcript without allocating a 16 MiB tail buffer or populating
/// `PACKED_TAIL_CACHE`, retaining only the set of injected rule IDs present after the newest
/// `compact_boundary` inside the final `TRANSCRIPT_RULES_MAX_BYTES` window.
fn scan_packed_transcript_ids(path: &Path) -> Result<(bool, bool, Option<f64>, BTreeSet<String>), String> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut line_oversized = false;
    let mut last_cb_end: Option<(u64, Option<f64>)> = None;
    let mut rule_offsets: HashMap<String, u64> = HashMap::new();

    let scan_ids = |raw: &[u8], end_off: u64, offsets: &mut HashMap<String, u64>| {
        let text = String::from_utf8_lossy(raw);
        extract_injected_rule_ids(&text, |id| {
            if let Some(slot) = offsets.get_mut(id) {
                if end_off > *slot {
                    *slot = end_off;
                }
            } else {
                if offsets.len() >= PACKED_STREAM_MAX_IDS {
                    let keep_after = end_off.saturating_sub(TRANSCRIPT_RULES_MAX_BYTES);
                    offsets.retain(|_, off| *off >= keep_after);
                    if offsets.len() >= PACKED_STREAM_MAX_IDS {
                        if let Some(oldest) = offsets.iter().min_by_key(|(_, off)| **off).map(|(k, _)| k.clone()) {
                            offsets.remove(&oldest);
                        }
                    }
                }
                offsets.insert(id.to_owned(), end_off);
            }
        });
    };

    let finish_line = |buf: &mut Vec<u8>,
                       oversized: &mut bool,
                       line_end: u64,
                       last_cb: &mut Option<(u64, Option<f64>)>,
                       offsets: &mut HashMap<String, u64>| {
        if !buf.is_empty() {
            if !*oversized && buf.windows(b"compact_boundary".len()).any(|w| w == b"compact_boundary") {
                if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(buf) {
                    if let Some(at) = transcript::compact_boundary(&obj) {
                        *last_cb = Some((line_end, at));
                    }
                }
            }
            scan_ids(buf, line_end, offsets);
            buf.clear();
        }
        *oversized = false;
    };

    let total_len = transcript::stream_chunks(path, |chunk_off, chunk| {
        let mut cursor = 0usize;
        while cursor < chunk.len() {
            if let Some(rel_nl) = chunk[cursor..].iter().position(|&b| b == b'\n') {
                let seg = &chunk[cursor..cursor + rel_nl];
                let line_end = chunk_off + (cursor + rel_nl) as u64;
                if line_buf.len().saturating_add(seg.len()) <= PACKED_STREAM_LINE_CAP {
                    line_buf.extend_from_slice(seg);
                    finish_line(&mut line_buf, &mut line_oversized, line_end, &mut last_cb_end, &mut rule_offsets);
                } else {
                    line_oversized = true;
                    line_buf.extend_from_slice(&seg[..seg.len().min(PACKED_STREAM_LINE_CAP.saturating_sub(line_buf.len()))]);
                    scan_ids(&line_buf, line_end, &mut rule_offsets);
                    scan_ids(seg, line_end, &mut rule_offsets);
                    line_buf.clear();
                    line_oversized = false;
                }
                cursor += rel_nl + 1;
            } else {
                let seg = &chunk[cursor..];
                if line_buf.len().saturating_add(seg.len()) <= PACKED_STREAM_LINE_CAP {
                    line_buf.extend_from_slice(seg);
                } else {
                    let flush_end = chunk_off + chunk.len() as u64;
                    line_oversized = true;
                    scan_ids(&line_buf, flush_end, &mut rule_offsets);
                    let carry = line_buf.len().min(PACKED_STREAM_OVERLAP);
                    let mut next = Vec::with_capacity(carry + seg.len().min(PACKED_STREAM_LINE_CAP));
                    next.extend_from_slice(&line_buf[line_buf.len() - carry..]);
                    next.extend_from_slice(seg);
                    if next.len() > PACKED_STREAM_LINE_CAP {
                        scan_ids(&next, flush_end, &mut rule_offsets);
                        let keep = next.len().min(PACKED_STREAM_OVERLAP);
                        line_buf.clear();
                        line_buf.extend_from_slice(&next[next.len() - keep..]);
                    } else {
                        line_buf = next;
                    }
                }
                break;
            }
        }
    })
    .map_err(|e| e.to_string())?;

    if !line_buf.is_empty() {
        finish_line(&mut line_buf, &mut line_oversized, total_len, &mut last_cb_end, &mut rule_offsets);
    }

    let cut = total_len > TRANSCRIPT_RULES_MAX_BYTES;
    let window_start = total_len.saturating_sub(TRANSCRIPT_RULES_MAX_BYTES);
    let (after_compaction, compact_at, cutoff) = match last_cb_end {
        Some((off, at)) if off >= window_start => (true, at, off),
        _ => (false, None, window_start),
    };
    let found_ids: BTreeSet<String> = rule_offsets
        .into_iter()
        .filter(|(_, off)| *off >= cutoff)
        .map(|(id, _)| id)
        .collect();
    Ok((cut, after_compaction, compact_at, found_ids))
}

#[derive(Clone)]
struct PlainRulesEntry {
    tick: u64,
    stamp: Option<FileStamp>,
    dev: u64,
    ino: u64,
    can_inc: bool,
    offset: u64,
    head_mark: Vec<u8>,
    tail_mark: Vec<u8>,
    found_ids: BTreeSet<String>,
    after_compaction: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<OwnCall>,
    trailing_resets: bool,
    trailing_ids: BTreeSet<String>,
    view_after_compaction: bool,
    view_compact_at: Option<f64>,
    view_cut: bool,
    view_call: Option<OwnCall>,
    mtime_s: Option<f64>,
}

#[derive(Default)]
struct PlainRulesCache {
    tick: u64,
    entries: HashMap<PathBuf, PlainRulesEntry>,
}

static PLAIN_RULES_CACHE: OnceLock<Mutex<PlainRulesCache>> = OnceLock::new();

fn plain_rules_cache() -> &'static Mutex<PlainRulesCache> {
    PLAIN_RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.plain_rules_cache",
                "roster.rs:PLAIN_RULES_CACHE",
                "rule-set-independent stat- and append-cursor-keyed plain (.jsonl) injected-rule-id cache",
            )
            .bound(TRANSCRIPT_RULES_CACHE_MAX);
            let Some(held) = PLAIN_RULES_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|(p, e)| {
                        let ids_b: usize = e
                            .found_ids
                            .iter()
                            .chain(e.trailing_ids.iter())
                            .map(|s| s.capacity() + 24)
                            .sum();
                        (p.as_os_str().len()
                            + e.head_mark.capacity()
                            + e.tail_mark.capacity()
                            + ids_b
                            + 192) as u64
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(PlainRulesCache::default())
    })
}

fn store_plain_rules_entry(path: PathBuf, mut entry: PlainRulesEntry, state_root: Option<&Path>) {
    let can_inc = entry.can_inc;
    let offset = entry.offset;
    let payload = can_inc.then(|| plain_ckpt_payload(&entry));
    let mut cursor_moved = true;
    if let Ok(mut c) = plain_rules_cache().lock() {
        cursor_moved = c.entries.get(&path).is_none_or(|old| plain_cursor_moved(old, &entry));
        if !c.entries.contains_key(&path) {
            while c.entries.len() >= TRANSCRIPT_RULES_CACHE_MAX {
                let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                    break;
                };
                c.entries.remove(&oldest);
            }
        }
        c.tick = c.tick.wrapping_add(1);
        entry.tick = c.tick;
        c.entries.insert(path.clone(), entry);
    }
    // The on-disk cursor is written only when the append state moved: a delta of zero bytes proves
    // nothing new, so the checkpoint keeps its bytes (and its mtime) instead of rewriting per look.
    if can_inc && cursor_moved {
        if let (Some(root), Some(payload)) = (state_root, payload) {
            save_plain_rules_ckpt(root, &path, offset, &payload);
        }
    }
}

/// Never beside the transcript: that folder is Claude Code's, and a file made in it moves its mtime, which the
/// session index reads as "read every copy in here again".
fn plain_rules_ckpt_path(state_root: &Path, path: &Path) -> PathBuf {
    let name = fleetd_infra::crypto::sha256_hex(path.as_os_str().as_encoded_bytes());
    state_root.join("plain-rules").join(format!("{name}.ckpt"))
}

/// Remove checkpoints not rewritten for 7 days (their transcript is gone or idle), at most once an hour.
// writes: fleet's own
fn sweep_plain_rules_ckpts(dir: &Path) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = now_s() as u64;
    if now < NEXT.load(Ordering::Relaxed) {
        return;
    }
    NEXT.store(now + 3600, Ordering::Relaxed);
    for file in fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = file.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age.as_secs() > 7 * 86_400) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// The persisted half of [`PlainRulesEntry`]: everything the append-delta gate and the id sets need,
/// minus the per-process tick, the settled stamp (re-proven live on resume) and the view-layer fields the
/// next delta recomputes. `call` flattens to `(repl, at)` for serde.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PlainRulesCkpt {
    v: u32,
    dev: u64,
    ino: u64,
    offset: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    found: Vec<String>,
    after: bool,
    compact_at: Option<f64>,
    cut: bool,
    call: Option<(bool, f64)>,
}

fn plain_ckpt_payload(entry: &PlainRulesEntry) -> Vec<u8> {
    let ck = PlainRulesCkpt {
        v: 1,
        dev: entry.dev,
        ino: entry.ino,
        offset: entry.offset,
        head: entry.head_mark.clone(),
        tail: entry.tail_mark.clone(),
        found: entry.found_ids.iter().cloned().collect(),
        after: entry.after_compaction,
        compact_at: entry.compact_at,
        cut: entry.cut,
        call: entry.call.map(|c| (c.repl, c.at)),
    };
    serde_json::to_vec(&ck).unwrap_or_default()
}

/// Whether the append cursor `new` would hand the next front differs from `old`'s — the fields the
/// checkpoint carries. A delta of zero bytes moves none of them.
fn plain_cursor_moved(old: &PlainRulesEntry, new: &PlainRulesEntry) -> bool {
    old.offset != new.offset
        || old.head_mark != new.head_mark
        || old.tail_mark != new.tail_mark
        || old.found_ids != new.found_ids
        || old.after_compaction != new.after_compaction
        || old.compact_at != new.compact_at
        || old.cut != new.cut
        || old.call != new.call
}

/// Write `payload` as `path`'s scan checkpoint through the one atomic private checkpoint port, one cursor
/// naming the file's device, inode, length and times. Best-effort is the caller's policy: a checkpoint
/// that cannot be written costs the next front a whole window read, never a wrong one.
fn save_plain_rules_ckpt(state_root: &Path, path: &Path, offset: u64, payload: &[u8]) {
    let Some(stamp) = FileStamp::of_file(path) else { return };
    let cursor = fleetd_infra::checkpoint::Cursor {
        path: path.to_string_lossy().into_owned(),
        identity: vec![
            stamp.dev as i64,
            stamp.ino as i64,
            stamp.len as i64,
            stamp.mtime,
            stamp.mtime_nsec,
            stamp.ctime,
            stamp.ctime_nsec,
        ],
        offset,
        sha256: None,
    };
    let kept = plain_rules_ckpt_path(state_root, path);
    let Some(dir) = kept.parent() else { return };
    if fleetd_infra::fs::create_private_dirs(dir).is_err() {
        return;
    }
    sweep_plain_rules_ckpts(dir);
    let _ = fleetd_infra::checkpoint::save(&kept, "console.roster.plain_rules", &[cursor], payload);
}

/// `path`'s checkpoint cursor when it still names this file — same device and inode, no shorter than the
/// offset it folded to — as the entry to resume from. Anything else is no checkpoint and the scan reads
/// the window whole, never a wrong state; the incremental gate re-proves the byte marks before any delta
/// is read, so a stale or planted checkpoint can only cost a full scan, never a wrong answer.
fn plain_rules_ckpt_entry(state_root: &Path, path: &Path) -> Option<PlainRulesEntry> {
    const MAX_PAYLOAD: u64 = 1 << 20;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let (dev, ino, flen) = (meta.dev(), meta.ino(), meta.len());
    let cp = fleetd_infra::checkpoint::load(&plain_rules_ckpt_path(state_root, path)).ok()?;
    if cp.payload.len() as u64 > MAX_PAYLOAD {
        return None;
    }
    let cursor = cp.cursors.iter().find(|c| c.path == path.to_string_lossy().as_ref())?;
    if cursor.identity.len() < 2 || cursor.identity[0] != dev as i64 || cursor.identity[1] != ino as i64 {
        return None;
    }
    let ck: PlainRulesCkpt = serde_json::from_slice(&cp.payload).ok()?;
    if ck.v != 1 || ck.dev != dev || ck.ino != ino || ck.offset != cursor.offset || flen < ck.offset {
        return None;
    }
    let call = ck.call.map(|(repl, at)| OwnCall { repl, at });
    Some(PlainRulesEntry {
        tick: 0,
        stamp: None,
        dev,
        ino,
        can_inc: true,
        offset: ck.offset,
        head_mark: ck.head,
        tail_mark: ck.tail,
        found_ids: ck.found.into_iter().collect(),
        after_compaction: ck.after,
        compact_at: ck.compact_at,
        cut: ck.cut,
        call,
        trailing_resets: false,
        trailing_ids: BTreeSet::new(),
        view_after_compaction: ck.after,
        view_compact_at: ck.compact_at,
        view_cut: ck.cut,
        view_call: call,
        mtime_s: None,
    })
}

fn extract_ids_into_set(chunk: &[u8], ids: &mut BTreeSet<String>, saturated: &mut bool) {
    if chunk.is_empty() || *saturated {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    extract_injected_rule_ids(&text, |id| {
        if *saturated || ids.contains(id) {
            return;
        }
        if ids.len() >= PACKED_STREAM_MAX_IDS {
            *saturated = true;
            return;
        }
        ids.insert(id.to_owned());
    });
}

fn mask_expected_in_plain(entry: &PlainRulesEntry, expected: &[String]) -> Vec<bool> {
    if entry.trailing_resets {
        expected.iter().map(|id| entry.trailing_ids.contains(id.as_str())).collect()
    } else {
        expected
            .iter()
            .map(|id| entry.found_ids.contains(id.as_str()) || entry.trailing_ids.contains(id.as_str()))
            .collect()
    }
}

struct PlainDisjointScan {
    dev: u64,
    ino: u64,
    can_inc: bool,
    safe_end: u64,
    head_mark: Option<Vec<u8>>,
    tail_mark: Option<Vec<u8>>,
    comm_after: bool,
    comm_compact_at: Option<f64>,
    comm_cut: bool,
    comm_call: Option<OwnCall>,
    comm_ids: BTreeSet<String>,
    comm_mask: Vec<bool>,
    saturated: bool,
    trailing_resets: bool,
    trailing_ids: BTreeSet<String>,
    trailing_mask: Vec<bool>,
    view_after: bool,
    view_compact_at: Option<f64>,
    view_cut: bool,
    view_call: Option<OwnCall>,
}

/// Read a plain transcript in disjoint reverse chunks (`1 MiB`, then `3 MiB`, then `12 MiB`) so a
/// cold scan reads at most `min(file_len, 16 MiB)` instead of re-reading overlapping `1+4+16 MiB` tails.
fn scan_plain_disjoint_reverse(
    path: &Path,
    is_jsonl: bool,
    expected: &[String],
    collect_ids: bool,
) -> Result<PlainDisjointScan, String> {
    let mut file = open_read(path).map_err(|e| e.to_string())?;
    let fmeta = file.metadata().map_err(|e| e.to_string())?;
    let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
    if flen == 0 {
        return Ok(PlainDisjointScan {
            dev,
            ino,
            can_inc: is_jsonl,
            safe_end: 0,
            head_mark: Some(Vec::new()),
            tail_mark: Some(Vec::new()),
            comm_after: false,
            comm_compact_at: None,
            comm_cut: false,
            comm_call: None,
            comm_ids: BTreeSet::new(),
            comm_mask: vec![false; expected.len()],
            saturated: false,
            trailing_resets: false,
            trailing_ids: BTreeSet::new(),
            trailing_mask: vec![false; expected.len()],
            view_after: false,
            view_compact_at: None,
            view_cut: false,
            view_call: None,
        });
    }

    let mut have_start = flen;
    let mut carry_head: Vec<u8> = Vec::new();
    let mut file_head: Vec<u8> = Vec::new();
    let mut safe_end = 0u64;
    let mut can_inc = is_jsonl;
    let mut tail_mark: Option<Vec<u8>> = None;
    let mut comm_after = false;
    let mut comm_compact_at: Option<f64> = None;
    let mut comm_call: Option<OwnCall> = None;
    let mut comm_ids = BTreeSet::new();
    let mut comm_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };
    let mut saturated = false;
    let mut trailing_resets = false;
    let mut trailing_after = false;
    let mut trailing_compact_at: Option<f64> = None;
    let mut trailing_call: Option<OwnCall> = None;
    let mut trailing_ids = BTreeSet::new();
    let mut trailing_mask = if collect_ids { Vec::new() } else { vec![false; expected.len()] };

    for (step_idx, &step) in TRANSCRIPT_RULES_STEPS.iter().enumerate() {
        let chunk_start = flen.saturating_sub(step);
        let chunk_end = have_start;
        if chunk_start >= chunk_end {
            break;
        }
        if chunk_start > 0 {
            file.seek(SeekFrom::Start(chunk_start)).map_err(|e| e.to_string())?;
        } else {
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        }
        let to_read = chunk_end.saturating_sub(chunk_start);
        let mut buf = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0) + carry_head.len());
        (&file).take(to_read).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed_range(&file, chunk_start, buf.len() as u64);
        }
        if chunk_start == 0 {
            let keep = buf.len().min(TRANSCRIPT_RULES_MARK_BYTES);
            file_head = buf[..keep].to_vec();
        }
        if !carry_head.is_empty() {
            buf.extend_from_slice(&carry_head);
            carry_head.clear();
        }

        let complete_end = if step_idx == 0 && is_jsonl {
            let last_nl = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            if chunk_start > 0 && last_nl == 0 {
                can_inc = false;
                buf.len()
            } else {
                safe_end = chunk_start.saturating_add(last_nl as u64);
                let trailing = &buf[last_nl..];
                if !trailing.is_empty() {
                    let t_slice = if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                        trailing_resets = true;
                        trailing_after = true;
                        trailing_compact_at = cb_at;
                        &trailing[cb_rel..]
                    } else {
                        trailing
                    };
                    if collect_ids {
                        extract_ids_into_set(t_slice, &mut trailing_ids, &mut saturated);
                    } else {
                        scan_chunk_into_mask(t_slice, expected, &mut trailing_mask);
                    }
                    trailing_call = newest_own_call(trailing);
                }
                let tlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                if last_nl >= tlen {
                    tail_mark = Some(buf[last_nl - tlen..last_nl].to_vec());
                }
                last_nl
            }
        } else {
            if step_idx == 0 {
                can_inc = false;
            }
            buf.len()
        };

        let complete_part = &buf[..complete_end];
        let has_older = chunk_start > 0 && step_idx + 1 < TRANSCRIPT_RULES_STEPS.len();
        let body = if has_older {
            if let Some(first_nl) = complete_part.iter().position(|&b| b == b'\n') {
                if first_nl < PACKED_STREAM_LINE_CAP {
                    carry_head = complete_part[..first_nl + 1].to_vec();
                    &complete_part[first_nl + 1..]
                } else {
                    carry_head = complete_part[..complete_part.len().min(PACKED_STREAM_OVERLAP)].to_vec();
                    complete_part
                }
            } else {
                carry_head = complete_part[..complete_part.len().min(PACKED_STREAM_OVERLAP)].to_vec();
                complete_part
            }
        } else {
            complete_part
        };

        if !comm_after {
            let scan_slice = if is_jsonl {
                if let Some((cb_off, cb_at)) = find_last_compact_boundary(body) {
                    comm_after = true;
                    comm_compact_at = cb_at;
                    &body[cb_off..]
                } else {
                    body
                }
            } else {
                body
            };
            if collect_ids {
                extract_ids_into_set(scan_slice, &mut comm_ids, &mut saturated);
            } else {
                scan_chunk_into_mask(scan_slice, expected, &mut comm_mask);
            }
        }
        if comm_call.is_none() {
            comm_call = newest_own_call(body);
        }

        have_start = chunk_start;
        let was_cut = chunk_start > 0;
        let have_cb = comm_after || trailing_after;
        let have_call = comm_call.is_some() || trailing_call.is_some();
        if !was_cut || (have_cb && have_call) {
            if !comm_after && !carry_head.is_empty() {
                if collect_ids {
                    extract_ids_into_set(&carry_head, &mut comm_ids, &mut saturated);
                } else {
                    scan_chunk_into_mask(&carry_head, expected, &mut comm_mask);
                }
            }
            break;
        }
    }

    let cut = have_start > 0;
    let comm_cut = cut && !comm_after;
    let view_after = trailing_after || comm_after;
    let view_compact_at = if trailing_after { trailing_compact_at } else { comm_compact_at };
    let view_cut = if trailing_resets { false } else { comm_cut };
    let view_call = trailing_call.or(comm_call);

    let (head_mark, tail_mark) = if can_inc {
        let hlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
        let head = if file_head.len() >= hlen {
            Some(file_head[..hlen].to_vec())
        } else {
            read_mark_at(&mut file, 0, hlen).ok()
        };
        let tail = match tail_mark {
            Some(t) => Some(t),
            None => {
                let tlen = (safe_end as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                read_mark_at(&mut file, safe_end.saturating_sub(tlen as u64), tlen).ok()
            }
        };
        (head, tail)
    } else {
        (None, None)
    };

    Ok(PlainDisjointScan {
        dev,
        ino,
        can_inc: can_inc && head_mark.is_some() && tail_mark.is_some(),
        safe_end,
        head_mark,
        tail_mark,
        comm_after,
        comm_compact_at,
        comm_cut,
        comm_call,
        comm_ids,
        comm_mask,
        saturated,
        trailing_resets,
        trailing_ids,
        trailing_mask,
        view_after,
        view_compact_at,
        view_cut,
        view_call,
    })
}

#[cfg(test)]
fn scan_transcript_rules(path: &Path, expected: &[String]) -> Result<TranscriptRulesHit, String> {
    scan_transcript_rules_kept(path, expected, None)
}

/// `state_root` is where a plain transcript's cursor is kept across fronts; with none, none is kept.
fn scan_transcript_rules_kept(path: &Path, expected: &[String], state_root: Option<&Path>) -> Result<TranscriptRulesHit, String> {
    let stamp = settled_file_stamp(path);
    let key_hash = ids_hash(expected);
    let key = (path.to_path_buf(), key_hash);
    if let Some(st) = stamp {
        if let Ok(mut c) = transcript_rules_cache().lock() {
            if c.entries.get(&key).is_some_and(|e| e.stamp == Some(st)) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(&key) {
                    entry.tick = tick;
                    return Ok(entry.hit.clone());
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

    // Streaming rule-set-independent fast path for packed (`.jsonl.zst`) transcripts: never allocates
    // 16 MiB or pins 4 MiB windows in `PACKED_TAIL_CACHE`, and reuses extracted IDs across rule-set changes.
    if packed && expected.iter().all(|id| is_standard_rule_id(id)) {
        if let Some(st) = stamp {
            if let Ok(mut c) = packed_rules_cache().lock() {
                if c.entries.get(path).is_some_and(|e| e.stamp == st) {
                    c.tick = c.tick.wrapping_add(1);
                    let tick = c.tick;
                    if let Some(entry) = c.entries.get_mut(path) {
                        entry.tick = tick;
                        let found_mask: Vec<bool> = expected.iter().map(|id| entry.found_ids.contains(id.as_str())).collect();
                        let found = found_mask.iter().filter(|&&b| b).count();
                        let hit = TranscriptRulesHit {
                            found,
                            found_mask,
                            after_compaction: entry.after_compaction,
                            compact_at: entry.compact_at,
                            over_window: entry.cut && !entry.after_compaction && found == 0,
                            mtime_s: entry.mtime_s,
                            // A packed conversation is over: its calls say nothing about an agent at work.
                            call: None,
                        };
                        return Ok(hit);
                    }
                }
            }
        }
        let (cut, after_compaction, compact_at, found_ids) = scan_packed_transcript_ids(path)?;
        let found_mask: Vec<bool> = expected.iter().map(|id| found_ids.contains(id.as_str())).collect();
        let found = found_mask.iter().filter(|&&b| b).count();
        let hit = TranscriptRulesHit {
            found,
            found_mask,
            after_compaction,
            compact_at,
            over_window: cut && !after_compaction && found == 0,
            mtime_s,
            call: None,
        };
        if let Some(st) = stamp.filter(|st| settled_file_stamp(path) == Some(*st)) {
            if let Ok(mut c) = packed_rules_cache().lock() {
                if !c.entries.contains_key(path) {
                    while c.entries.len() >= PACKED_RULES_CACHE_MAX {
                        let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                            break;
                        };
                        c.entries.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(
                    path.to_path_buf(),
                    PackedRulesEntry { tick, stamp: st, cut, after_compaction, compact_at, found_ids, mtime_s },
                );
            }
            store_transcript_rules_entry(
                key,
                TranscriptRulesEntry {
                    tick: 0,
                    stamp: Some(st),
                    dev: meta.dev(),
                    ino: meta.ino(),
                    inc: None,
                    hit: hit.clone(),
                },
            );
        }
        return Ok(hit);
    }

    let standard_ids = expected.iter().all(|id| is_standard_rule_id(id));

    // Rule-set-independent fast path (settled + incremental append) for plain `.jsonl` transcripts:
    // adding or removing an always-on rule reuses the extracted IDs without re-reading the file.
    if !packed && is_jsonl && standard_ids {
        let cached = plain_rules_cache().lock().ok().and_then(|mut c| {
            let tick = c.tick.wrapping_add(1);
            let out = {
                let entry = c.entries.get_mut(path)?;
                entry.tick = tick;
                entry.clone()
            };
            c.tick = tick;
            Some(out)
        });
        let prev = cached.or_else(|| plain_rules_ckpt_entry(state_root?, path));
        if let Some(prev) = prev {
            if let Some(st) = stamp {
                if prev.stamp == Some(st) {
                    let found_mask = mask_expected_in_plain(&prev, expected);
                    let found = found_mask.iter().filter(|&&b| b).count();
                    let hit = TranscriptRulesHit {
                        found,
                        found_mask,
                        after_compaction: prev.view_after_compaction,
                        compact_at: prev.view_compact_at,
                        over_window: prev.view_cut && !prev.view_after_compaction && found == 0,
                        mtime_s: prev.mtime_s,
                        call: prev.view_call,
                    };
                    store_transcript_rules_entry(
                        key,
                        TranscriptRulesEntry {
                            tick: 0,
                            stamp: Some(st),
                            dev: prev.dev,
                            ino: prev.ino,
                            inc: None,
                            hit: hit.clone(),
                        },
                    );
                    return Ok(hit);
                }
            }
            if prev.can_inc {
                let mut file = open_read(path).map_err(|e| e.to_string())?;
                let fmeta = file.metadata().map_err(|e| e.to_string())?;
                let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
                if dev == prev.dev
                    && ino == prev.ino
                    && flen >= prev.offset
                    && flen.saturating_sub(prev.offset) <= TRANSCRIPT_RULES_MAX_BYTES
                {
                    let head_ok = read_mark_at(&mut file, 0, prev.head_mark.len())
                        .ok()
                        .is_some_and(|b| b == prev.head_mark);
                    let tail_start = prev.offset.saturating_sub(prev.tail_mark.len() as u64);
                    let tail_ok = head_ok
                        && read_mark_at(&mut file, tail_start, prev.tail_mark.len())
                            .ok()
                            .is_some_and(|b| b == prev.tail_mark);
                    if tail_ok {
                        let to_read = flen.saturating_sub(prev.offset);
                        let mut delta = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
                        if to_read > 0 {
                            file.seek(SeekFrom::Start(prev.offset)).map_err(|e| e.to_string())?;
                            (&file).take(to_read).read_to_end(&mut delta).map_err(|e| e.to_string())?;
                        }
                        let complete_end = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                        let complete = &delta[..complete_end];
                        let trailing = &delta[complete_end..];

                        let mut comm_ids = prev.found_ids;
                        let mut comm_after = prev.after_compaction;
                        let mut comm_compact_at = prev.compact_at;
                        let mut comm_cut = prev.cut;
                        let mut saturated = false;
                        if let Some((cb_rel, cb_at)) = find_last_compact_boundary(complete) {
                            comm_ids.clear();
                            comm_after = true;
                            comm_compact_at = cb_at;
                            comm_cut = false;
                            extract_ids_into_set(&complete[cb_rel..], &mut comm_ids, &mut saturated);
                        } else {
                            extract_ids_into_set(complete, &mut comm_ids, &mut saturated);
                        }

                        let mut trailing_resets = false;
                        let mut trailing_ids = BTreeSet::new();
                        let mut view_after = comm_after;
                        let mut view_compact_at = comm_compact_at;
                        let mut view_cut = comm_cut;
                        if !trailing.is_empty() {
                            if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                                trailing_resets = true;
                                view_after = true;
                                view_compact_at = cb_at;
                                view_cut = false;
                                extract_ids_into_set(&trailing[cb_rel..], &mut trailing_ids, &mut saturated);
                            } else {
                                extract_ids_into_set(trailing, &mut trailing_ids, &mut saturated);
                            }
                        }

                        if !saturated {
                            let comm_call = newest_own_call(complete).or(prev.call);
                            let view_call = newest_own_call(trailing).or(comm_call);
                            let new_offset = prev.offset.saturating_add(complete_end as u64);
                            let new_head = if prev.head_mark.len() == TRANSCRIPT_RULES_MARK_BYTES {
                                prev.head_mark
                            } else {
                                let hlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                                read_mark_at(&mut file, 0, hlen).unwrap_or_default()
                            };
                            let new_tail = if complete_end == 0 {
                                prev.tail_mark
                            } else if complete_end >= TRANSCRIPT_RULES_MARK_BYTES {
                                complete[complete_end - TRANSCRIPT_RULES_MARK_BYTES..complete_end].to_vec()
                            } else {
                                let tlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                                read_mark_at(&mut file, new_offset.saturating_sub(tlen as u64), tlen).unwrap_or_default()
                            };
                            let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
                            let entry = PlainRulesEntry {
                                tick: 0,
                                stamp: verified_stamp,
                                dev,
                                ino,
                                can_inc: true,
                                offset: new_offset,
                                head_mark: new_head,
                                tail_mark: new_tail,
                                found_ids: comm_ids,
                                after_compaction: comm_after,
                                compact_at: comm_compact_at,
                                cut: comm_cut,
                                call: comm_call,
                                trailing_resets,
                                trailing_ids,
                                view_after_compaction: view_after,
                                view_compact_at,
                                view_cut,
                                view_call,
                                mtime_s,
                            };
                            let found_mask = mask_expected_in_plain(&entry, expected);
                            let found = found_mask.iter().filter(|&&b| b).count();
                            let hit = TranscriptRulesHit {
                                found,
                                found_mask,
                                after_compaction: view_after,
                                compact_at: view_compact_at,
                                over_window: view_cut && !view_after && found == 0,
                                mtime_s,
                                call: view_call,
                            };
                            store_plain_rules_entry(path.to_path_buf(), entry, state_root);
                            if verified_stamp.is_some() {
                                store_transcript_rules_entry(
                                    key,
                                    TranscriptRulesEntry {
                                        tick: 0,
                                        stamp: verified_stamp,
                                        dev,
                                        ino,
                                        inc: None,
                                        hit: hit.clone(),
                                    },
                                );
                            }
                            return Ok(hit);
                        }
                    }
                }
            }
        }
    }

    // Incremental append-delta fast path for plain `.jsonl` transcripts with non-standard rule IDs.
    if !packed && is_jsonl && !standard_ids {
        let cached = transcript_rules_cache()
            .lock()
            .ok()
            .and_then(|c| c.entries.get(&key).cloned());
        if let Some(prev) = cached {
            if let Some(inc) = prev.inc.filter(|ic| ic.found_mask.len() == expected.len()) {
                let mut file = open_read(path).map_err(|e| e.to_string())?;
                let fmeta = file.metadata().map_err(|e| e.to_string())?;
                let (dev, ino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
                if dev == prev.dev
                    && ino == prev.ino
                    && flen >= inc.offset
                    && flen.saturating_sub(inc.offset) <= TRANSCRIPT_RULES_MAX_BYTES
                {
                    let head_ok = read_mark_at(&mut file, 0, inc.head_mark.len())
                        .ok()
                        .is_some_and(|b| b == inc.head_mark);
                    let tail_start = inc.offset.saturating_sub(inc.tail_mark.len() as u64);
                    let tail_ok = head_ok
                        && read_mark_at(&mut file, tail_start, inc.tail_mark.len())
                            .ok()
                            .is_some_and(|b| b == inc.tail_mark);
                    if tail_ok {
                        let to_read = flen.saturating_sub(inc.offset);
                        let mut delta = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
                        if to_read > 0 {
                            file.seek(SeekFrom::Start(inc.offset)).map_err(|e| e.to_string())?;
                            (&file).take(to_read).read_to_end(&mut delta).map_err(|e| e.to_string())?;
                        }
                        let complete_end = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                        let complete = &delta[..complete_end];
                        let trailing = &delta[complete_end..];

                        let mut comm_mask = inc.found_mask;
                        let mut comm_after = inc.after_compaction;
                        let mut comm_compact_at = inc.compact_at;
                        let mut comm_cut = inc.cut;
                        if let Some((cb_rel, cb_at)) = find_last_compact_boundary(complete) {
                            comm_mask.fill(false);
                            comm_after = true;
                            comm_compact_at = cb_at;
                            comm_cut = false;
                            scan_chunk_into_mask(&complete[cb_rel..], expected, &mut comm_mask);
                        } else {
                            scan_chunk_into_mask(complete, expected, &mut comm_mask);
                        }

                        let mut view_mask = comm_mask.clone();
                        let mut view_after = comm_after;
                        let mut view_compact_at = comm_compact_at;
                        let mut view_cut = comm_cut;
                        if !trailing.is_empty() {
                            if let Some((cb_rel, cb_at)) = find_last_compact_boundary(trailing) {
                                view_mask.fill(false);
                                view_after = true;
                                view_compact_at = cb_at;
                                view_cut = false;
                                scan_chunk_into_mask(&trailing[cb_rel..], expected, &mut view_mask);
                            } else {
                                scan_chunk_into_mask(trailing, expected, &mut view_mask);
                            }
                        }

                        let found = view_mask.iter().filter(|&&b| b).count();
                        let comm_call = newest_own_call(complete).or(inc.call);
                        let hit = TranscriptRulesHit {
                            call: newest_own_call(trailing).or(comm_call),
                            found,
                            found_mask: view_mask,
                            after_compaction: view_after,
                            compact_at: view_compact_at,
                            over_window: view_cut && !view_after && found == 0,
                            mtime_s,
                        };
                        let new_offset = inc.offset.saturating_add(complete_end as u64);
                        let new_head = if inc.head_mark.len() == TRANSCRIPT_RULES_MARK_BYTES {
                            inc.head_mark
                        } else {
                            let hlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                            read_mark_at(&mut file, 0, hlen).unwrap_or_default()
                        };
                        let new_tail = if complete_end == 0 {
                            inc.tail_mark
                        } else if complete_end >= TRANSCRIPT_RULES_MARK_BYTES {
                            complete[complete_end - TRANSCRIPT_RULES_MARK_BYTES..complete_end].to_vec()
                        } else {
                            let tlen = (new_offset as usize).min(TRANSCRIPT_RULES_MARK_BYTES);
                            read_mark_at(&mut file, new_offset.saturating_sub(tlen as u64), tlen).unwrap_or_default()
                        };
                        let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
                        store_transcript_rules_entry(
                            key,
                            TranscriptRulesEntry {
                                tick: 0,
                                stamp: verified_stamp,
                                dev,
                                ino,
                                inc: Some(IncrementalRulesCursor {
                                    offset: new_offset,
                                    head_mark: new_head,
                                    tail_mark: new_tail,
                                    found_mask: comm_mask,
                                    after_compaction: comm_after,
                                    compact_at: comm_compact_at,
                                    cut: comm_cut,
                                    call: comm_call,
                                }),
                                hit: hit.clone(),
                            },
                        );
                        return Ok(hit);
                    }
                }
            }
        }
    }

    if !packed {
        let mut scan = scan_plain_disjoint_reverse(path, is_jsonl, expected, is_jsonl && standard_ids)?;
        if is_jsonl && standard_ids && scan.saturated {
            scan = scan_plain_disjoint_reverse(path, is_jsonl, expected, false)?;
        }
        let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
        if is_jsonl && standard_ids && !scan.saturated {
            let entry = PlainRulesEntry {
                tick: 0,
                stamp: verified_stamp,
                dev: scan.dev,
                ino: scan.ino,
                can_inc: scan.can_inc,
                offset: scan.safe_end,
                head_mark: scan.head_mark.unwrap_or_default(),
                tail_mark: scan.tail_mark.unwrap_or_default(),
                found_ids: scan.comm_ids,
                after_compaction: scan.comm_after,
                compact_at: scan.comm_compact_at,
                cut: scan.comm_cut,
                call: scan.comm_call,
                trailing_resets: scan.trailing_resets,
                trailing_ids: scan.trailing_ids,
                view_after_compaction: scan.view_after,
                view_compact_at: scan.view_compact_at,
                view_cut: scan.view_cut,
                view_call: scan.view_call,
                mtime_s,
            };
            let found_mask = mask_expected_in_plain(&entry, expected);
            let found = found_mask.iter().filter(|&&b| b).count();
            let hit = TranscriptRulesHit {
                found,
                found_mask,
                after_compaction: scan.view_after,
                compact_at: scan.view_compact_at,
                over_window: scan.view_cut && !scan.view_after && found == 0,
                mtime_s,
                call: scan.view_call,
            };
            if verified_stamp.is_some() || entry.can_inc {
                store_plain_rules_entry(path.to_path_buf(), entry, state_root);
            }
            if verified_stamp.is_some() {
                store_transcript_rules_entry(
                    key,
                    TranscriptRulesEntry {
                        tick: 0,
                        stamp: verified_stamp,
                        dev: scan.dev,
                        ino: scan.ino,
                        inc: None,
                        hit: hit.clone(),
                    },
                );
            }
            return Ok(hit);
        }

        let found_mask: Vec<bool> = if scan.trailing_resets {
            scan.trailing_mask
        } else {
            scan.comm_mask
                .iter()
                .zip(scan.trailing_mask.iter())
                .map(|(&a, &b)| a || b)
                .collect()
        };
        let found = found_mask.iter().filter(|&&b| b).count();
        let hit = TranscriptRulesHit {
            found,
            found_mask,
            after_compaction: scan.view_after,
            compact_at: scan.view_compact_at,
            over_window: scan.view_cut && !scan.view_after && found == 0,
            mtime_s,
            call: scan.view_call,
        };
        let inc = if scan.can_inc {
            scan.head_mark.zip(scan.tail_mark).map(|(head_mark, tail_mark)| IncrementalRulesCursor {
                offset: scan.safe_end,
                head_mark,
                tail_mark,
                found_mask: scan.comm_mask,
                after_compaction: scan.comm_after,
                compact_at: scan.comm_compact_at,
                cut: scan.comm_cut,
                call: scan.comm_call,
            })
        } else {
            None
        };
        if verified_stamp.is_some() || inc.is_some() {
            store_transcript_rules_entry(
                key,
                TranscriptRulesEntry {
                    tick: 0,
                    stamp: verified_stamp,
                    dev: scan.dev,
                    ino: scan.ino,
                    inc,
                    hit: hit.clone(),
                },
            );
        }
        return Ok(hit);
    }

    // Packed fallback for non-standard rule IDs: decoded from byte 0 so asked once for the max window.
    let step = *TRANSCRIPT_RULES_STEPS.last().unwrap_or(&TRANSCRIPT_RULES_MAX_BYTES);
    let (chosen_bytes, cut) = transcript::tail(path, step).map_err(|e| e.to_string())?;
    let cb_hit = if is_jsonl { find_last_compact_boundary(&chosen_bytes) } else { None };
    let cb_off = cb_hit.map(|(off, _)| off);
    let cb_at = cb_hit.and_then(|(_, at)| at);
    let call = newest_own_call(&chosen_bytes);
    let slice = match cb_off {
        Some(off) => &chosen_bytes[off..],
        None => &chosen_bytes[..],
    };
    let mut view_mask = vec![false; expected.len()];
    scan_chunk_into_mask(slice, expected, &mut view_mask);
    let found = view_mask.iter().filter(|&&b| b).count();
    let hit = TranscriptRulesHit {
        found,
        found_mask: view_mask,
        after_compaction: cb_off.is_some(),
        compact_at: cb_at,
        over_window: cut && cb_off.is_none() && found == 0,
        mtime_s,
        call,
    };
    let verified_stamp = stamp.filter(|st| settled_file_stamp(path) == Some(*st));
    if verified_stamp.is_some() {
        store_transcript_rules_entry(
            key,
            TranscriptRulesEntry {
                tick: 0,
                stamp: verified_stamp,
                dev: meta.dev(),
                ino: meta.ino(),
                inc: None,
                hit: hit.clone(),
            },
        );
    }
    Ok(hit)
}

/// Moves when the reading rules above change: a kept answer of another reader is no answer.
const RULES_READER: u64 = 3;

/// One transcript's answer as the kept read of the agents carries it: path, the asked ids' hash, the file's stamp (dev,
/// ino, len, mtime, ctime), found, after compaction, over the window, written at, newest own call (in Code Mode, when),
/// compaction timestamp, and per-rule presence mask.
type KeptRules = (
    String,
    u64,
    (u64, u64, u64, i64, i64, i64, i64),
    usize,
    bool,
    bool,
    Option<f64>,
    Option<(bool, f64)>,
    Option<f64>,
    Vec<bool>,
);

/// The answers held for settled files, for the next front (http.rs keep_seats): a packed transcript never changes, and
/// decoding every one again took most of the first read after a start.
pub(crate) fn rules_kept() -> Value {
    let Ok(cache) = transcript_rules_cache().lock() else { return Value::Null };
    let rows: Vec<KeptRules> = cache
        .entries
        .iter()
        .filter_map(|((path, ids), e)| {
            let s = e.stamp?;
            let stamp = (s.dev, s.ino, s.len, s.mtime, s.mtime_nsec, s.ctime, s.ctime_nsec);
            Some((
                path.to_str()?.to_owned(),
                *ids,
                stamp,
                e.hit.found,
                e.hit.after_compaction,
                e.hit.over_window,
                e.hit.mtime_s,
                e.hit.call.map(|c| (c.repl, c.at)),
                e.hit.compact_at,
                e.hit.found_mask.clone(),
            ))
        })
        .collect();
    json!({"reader": RULES_READER, "rows": rows})
}

pub(crate) fn rules_held() -> bool { transcript_rules_cache().lock().is_ok_and(|c| !c.entries.is_empty()) }

/// Hold what the last front read. Each answer counts only while its file has the very stamp it was read at
/// (scan_transcript_rules); one that does not parse is as if absent.
pub(crate) fn hold_kept_rules(kept: &Value) {
    if kept.get("reader").and_then(Value::as_u64) != Some(RULES_READER) { return; }
    for row in kept.get("rows").and_then(Value::as_array).into_iter().flatten() {
        let Ok((path, ids, s, found, after_compaction, over_window, mtime_s, call, compact_at, found_mask)) =
            serde_json::from_value::<KeptRules>(row.clone())
        else { continue };
        let stamp = FileStamp { dev: s.0, ino: s.1, len: s.2, mtime: s.3, mtime_nsec: s.4, ctime: s.5, ctime_nsec: s.6 };
        let call = call.map(|(repl, at)| OwnCall { repl, at });
        let hit = TranscriptRulesHit { found, found_mask, after_compaction, compact_at, over_window, mtime_s, call };
        store_transcript_rules_entry((PathBuf::from(path), ids), TranscriptRulesEntry { tick: 0, stamp: Some(stamp), dev: s.0, ino: s.1, inc: None, hit });
    }
}

/// agy sends its rules file in the system prompt, which no transcript of it holds; its store keeps the newest request to the
/// model whole (`gen_metadata`), so the rules the model was given last are read there. Err: why that cannot be told.
fn agy_newest_request(rec: &Map<String, Value>, session: &str, user_home: Option<&Path>, ids: &[String]) -> Result<TranscriptRulesHit, String> {
    if !transcript::session_id(session) { return Err("its record names no session".into()); }
    let home = crate::seat_culture::effective_home(rec, user_home).ok_or("its record names no home")?;
    let db = home.join(".gemini/antigravity-cli/conversations").join(format!("{session}.db"));
    let wal = db.with_extension("db-wal");
    let written = if wal.is_file() { &wal } else { &db };
    let (stamp, key) = (settled_file_stamp(written), (db.clone(), ids_hash(ids)));
    let mtime_s = fs::metadata(written).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    let still = |hit: &TranscriptRulesHit| hit.found > 0 && hit.mtime_s.zip(mtime_s).is_some_and(|(read, now)|
        now - read < fleetd_infra::filecache::IDLE.as_secs_f64() && seat_started_at(rec).is_none_or(|start| read >= start));
    if let Some(hit) = transcript_rules_cache().lock().ok()
        .and_then(|c| c.entries.get(&key).filter(|e| stamp.is_some() && e.stamp == stamp || still(&e.hit)).map(|e| e.hit.clone())) { return Ok(hit); }
    let data = fleetd_seats::agy_signin::newest_request(&db)?;
    let mut found_mask = vec![false; ids.len()];
    scan_chunk_into_mask(&data, ids, &mut found_mask);
    let found = found_mask.iter().filter(|&&b| b).count();
    let hit = TranscriptRulesHit { found, found_mask, after_compaction: false, compact_at: None, over_window: false, mtime_s, call: None };
    let (dev, ino) = stamp.map_or((0, 0), |s| (s.dev, s.ino));
    store_transcript_rules_entry(key, TranscriptRulesEntry { tick: 0, stamp, dev, ino, inc: None, hit: hit.clone() });
    Ok(hit)
}

/// The rules dot of an agy agent: what its newest request holds, and what stands in its transcript. Rules that
/// neither shows are not known to be missing.
fn check_rules_from_agy(
    rec: &Map<String, Value>,
    talk: Option<&Result<TranscriptRulesHit, String>>,
    asked: Result<TranscriptRulesHit, String>,
    expected: &[ExpectedRule],
    now: f64,
) -> Value {
    let said = talk.and_then(|t| t.as_ref().ok());
    let holds = |hit: Option<&TranscriptRulesHit>, i: usize| hit.is_some_and(|h| h.found_mask.get(i).copied().unwrap_or(false));
    let mask: Vec<bool> = (0..expected.len()).map(|i| holds(said, i) || holds(asked.as_ref().ok(), i)).collect();
    let (found, total, newer) = summarize_rules(expected, &mask, seat_started_at(rec));
    let age = asked.as_ref().ok().or(said).and_then(|h| h.mtime_s).map(|t| age_since(now, t));
    let why = match &asked {
        Ok(hit) if hit.found > 0 => return dot_obj(rules_verdict(found, total), format_rules_reading(found, total, "in its newest request", newer), age),
        _ if found >= total => return dot_obj("trusted", format_rules_reading(found, total, "in transcript", newer), age),
        Ok(_) => "its newest request shows none",
        Err(why) => why.as_str(),
    };
    dot_obj("unknown", format!("cannot tell: agy sends its rules file in the system prompt, and {why}; {found} of {total} rules in transcript"), age)
}

fn check_rules_from_transcript(
    rec: &Map<String, Value>,
    session: &str,
    talk: Option<&Result<TranscriptRulesHit, String>>,
    expected: &[ExpectedRule],
    expected_ids: &[String],
    now: f64,
) -> Value {
    if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") && crate::seat_culture::vendor_cli_word(rec) == Some("devin") {
        return with_guide_file(rec, check_rules_from_devin_talk(rec, session, expected, expected_ids, now), expected_ids);
    }
    let Some(talk) = talk else {
        return dot_obj("unknown", "no readable transcript for this seat", None);
    };
    match talk {
        Ok(hit) => {
            let age = hit.mtime_s.map(|t| age_since(now, t));
            if hit.over_window {
                return dot_obj(
                    "unknown",
                    format!("compaction boundary past {} MiB transcript window", TRANSCRIPT_RULES_MAX_BYTES >> 20),
                    age,
                );
            }
            // A compaction whose time does not read may be newer than any rule: every rule is owed.
            let seat_since = [seat_started_at(rec), hit.compact_at].into_iter().flatten().reduce(f64::max);
            let seat_since = seat_since.filter(|_| !hit.after_compaction || hit.compact_at.is_some());
            let (found, total, newer) = summarize_rules(expected, &hit.found_mask, seat_since);
            let place = if hit.after_compaction { "in transcript since compaction" } else { "in transcript" };
            let reading = format_rules_reading(found, total, place, newer);
            dot_obj(rules_verdict(found, total), reading, age)
        }
        Err(why) => dot_obj("unknown", format!("transcript unreadable: {why}"), None),
    }
}

fn with_guide_file(rec: &Map<String, Value>, mut cell: Value, expected_ids: &[String]) -> Value {
    use fleetd_seats::guide::{limited_rules_file, CUT_GUIDE_WORDS, NEXT_START_WORDS};
    let Some((path, max)) = limited_rules_file(rec) else { return cell };
    let Ok(got) = fleetd_infra::fs::configwrite::read_cached(&path) else { return cell };
    let text: &str = &got.content;
    let verdict = cell["verdict"].as_str().unwrap_or("").to_owned();
    let note = if text.len() > max {
        let read = &text[..(0..=max).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0)];
        let rules = expected_ids.iter().any(|id| has_injected_rule_id(text, id) && !has_injected_rule_id(read, id));
        if verdict == "trusted" {
            cell["verdict"] = json!("partial");
        }
        let cut = if rules { "the last rules are cut" } else { "its end is cut" };
        format!("its guide is {} {CUT_GUIDE_WORDS} Devin reads ({},{:03}): {cut}", text.len() - max, max / 1000, max % 1000)
    } else {
        let written = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
        let later = written.zip(seat_started_at(rec)).is_some_and(|(file, seat)| file > seat);
        if !later || !matches!(verdict.as_str(), "partial" | "disagree") {
            return cell;
        }
        format!("its guide was written again after it started: it reads that {NEXT_START_WORDS}")
    };
    let said = cell["reading"].as_str().unwrap_or("").to_owned();
    cell["reading"] = json!(format!("{said}; {note}"));
    cell
}

fn rules_verdict(found: usize, total: usize) -> &'static str {
    if found == 0 {
        "disagree"
    } else if found >= total {
        "trusted"
    } else {
        "partial"
    }
}

#[derive(Clone)]
struct DevinRulesEntry {
    tick: u64,
    known: fleetd_seats::devinstore::LiveTalkKnown,
    found_mask: Vec<bool>,
    newest_at: i64,
    nodes_walked: usize,
    bytes_walked: usize,
    cut: bool,
}

#[derive(Default)]
struct DevinRulesCache {
    tick: u64,
    entries: HashMap<(PathBuf, String, u64), DevinRulesEntry>,
}

static DEVIN_RULES_CACHE: OnceLock<Mutex<DevinRulesCache>> = OnceLock::new();

fn devin_rules_cache() -> &'static Mutex<DevinRulesCache> {
    DEVIN_RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.devin_rules_cache",
                "roster.rs:DEVIN_RULES_CACHE",
                "head-cursor-keyed Devin live-talk always-on rules cache",
            )
            .bound(DEVIN_RULES_CACHE_MAX);
            let Some(held) = DEVIN_RULES_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|((p, s, _), e)| (p.as_os_str().len() + s.capacity() + e.found_mask.capacity() + 128) as u64)
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(DevinRulesCache::default())
    })
}

fn store_devin_rules_entry(key: (PathBuf, String, u64), mut entry: DevinRulesEntry) {
    if let Ok(mut c) = devin_rules_cache().lock() {
        if !c.entries.contains_key(&key) {
            while c.entries.len() >= DEVIN_RULES_CACHE_MAX {
                let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                    break;
                };
                c.entries.remove(&oldest);
            }
        }
        c.tick = c.tick.wrapping_add(1);
        entry.tick = c.tick;
        c.entries.insert(key, entry);
    }
}

fn evict_devin_rules_entry(key: &(PathBuf, String, u64)) {
    if let Ok(mut c) = devin_rules_cache().lock() {
        c.entries.remove(key);
    }
}

/// A running Devin has no transcript file (it is written at exit): its rules are counted in the live store.
fn check_rules_from_devin_talk(
    rec: &Map<String, Value>,
    session: &str,
    expected: &[ExpectedRule],
    expected_ids: &[String],
    now: f64,
) -> Value {
    let raw_total = expected_ids.len();
    if !transcript::session_id(session) {
        return dot_obj("unknown", "seat record names no session", None);
    }
    let Some(store_path) = fleetd_seats::devinstore::store_of(rec) else {
        return dot_obj("unknown", "live talk unreadable: its record names no Devin data home", None);
    };
    let key = (store_path, session.to_owned(), ids_hash(expected_ids));
    let prev = devin_rules_cache()
        .lock()
        .ok()
        .and_then(|c| c.entries.get(&key).cloned())
        .filter(|e| e.found_mask.len() == raw_total);
    let prev_known = prev.as_ref().map(|e| e.known);
    let max_bytes = TRANSCRIPT_RULES_MAX_BYTES as usize;

    let mut mask = vec![false; raw_total];
    let step = match fleetd_seats::devinstore::live_talk_since(rec, session, DEVIN_TALK_MAX_NODES, max_bytes, prev_known, |said| {
        scan_chunk_into_mask(said.as_bytes(), expected_ids, &mut mask);
        !mask.iter().all(|&b| b)
    }) {
        Ok(step) => step,
        Err(why) => {
            evict_devin_rules_entry(&key);
            return dot_obj("unknown", format!("live talk unreadable: {why}"), None);
        }
    };

    let (final_mask, newest_at, cut) = if step.unchanged {
        let cached = prev.as_ref().expect("unchanged implies cached entry");
        if let Ok(mut c) = devin_rules_cache().lock() {
            c.tick = c.tick.wrapping_add(1);
            let tick = c.tick;
            if let Some(entry) = c.entries.get_mut(&key) {
                entry.tick = tick;
            }
        }
        (cached.found_mask.clone(), cached.newest_at, cached.cut)
    } else if step.reached_known {
        let cached = prev.as_ref().expect("reached_known implies cached entry");
        let all_in_delta = mask.iter().all(|&b| b);
        let merged_nodes = cached.nodes_walked.saturating_add(step.nodes_walked);
        let merged_bytes = cached.bytes_walked.saturating_add(step.bytes_walked);
        if all_in_delta {
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: step.ino,
                head: step.head,
                head_at: step.head_at,
                head_hash: step.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: mask.clone(),
                    newest_at: step.newest_at,
                    nodes_walked: step.nodes_walked,
                    bytes_walked: step.bytes_walked,
                    cut: false,
                },
            );
            (mask, step.newest_at, false)
        } else if !cached.cut && merged_nodes <= DEVIN_TALK_MAX_NODES && merged_bytes <= max_bytes {
            for (dst, &src) in mask.iter_mut().zip(cached.found_mask.iter()) {
                *dst |= src;
            }
            let newest = step.newest_at.max(cached.newest_at);
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: step.ino,
                head: step.head,
                head_at: step.head_at,
                head_hash: step.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: mask.clone(),
                    newest_at: newest,
                    nodes_walked: merged_nodes,
                    bytes_walked: merged_bytes,
                    cut: false,
                },
            );
            (mask, newest, false)
        } else {
            // Window bound crossed or prior snapshot was cut: take an exact fresh walk so semantics match uncached live_talk.
            let mut full_mask = vec![false; raw_total];
            let full = match fleetd_seats::devinstore::live_talk_since(rec, session, DEVIN_TALK_MAX_NODES, max_bytes, None, |said| {
                scan_chunk_into_mask(said.as_bytes(), expected_ids, &mut full_mask);
                !full_mask.iter().all(|&b| b)
            }) {
                Ok(full) => full,
                Err(why) => {
                    evict_devin_rules_entry(&key);
                    return dot_obj("unknown", format!("live talk unreadable: {why}"), None);
                }
            };
            let known = fleetd_seats::devinstore::LiveTalkKnown {
                ino: full.ino,
                head: full.head,
                head_at: full.head_at,
                head_hash: full.head_hash,
            };
            store_devin_rules_entry(
                key,
                DevinRulesEntry {
                    tick: 0,
                    known,
                    found_mask: full_mask.clone(),
                    newest_at: full.newest_at,
                    nodes_walked: full.nodes_walked,
                    bytes_walked: full.bytes_walked,
                    cut: full.cut,
                },
            );
            (full_mask, full.newest_at, full.cut)
        }
    } else {
        let known = fleetd_seats::devinstore::LiveTalkKnown {
            ino: step.ino,
            head: step.head,
            head_at: step.head_at,
            head_hash: step.head_hash,
        };
        store_devin_rules_entry(
            key,
            DevinRulesEntry {
                tick: 0,
                known,
                found_mask: mask.clone(),
                newest_at: step.newest_at,
                nodes_walked: step.nodes_walked,
                bytes_walked: step.bytes_walked,
                cut: step.cut,
            },
        );
        (mask, step.newest_at, step.cut)
    };

    let (found, total, newer) = summarize_rules(expected, &final_mask, seat_started_at(rec));
    let age = Some(age_since(now, newest_at as f64));
    if cut && (found < total || found == 0) {
        return dot_obj("unknown", format!("{found} of {total} rules in the newest part of a live talk too long to read whole"), age);
    }
    let reading = format_rules_reading(found, total, "in live talk", newer);
    dot_obj(rules_verdict(found, total), reading, age)
}

fn check_mcps_dot(rec: &Map<String, Value>, limit: u64, settings: &dyn RecipeSettings, global_dir: &Path) -> Value {
    let harness = rec.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness == "vendor-cli" { return dot_obj("n/a", "vendor-cli manages its own MCP config", None); }
    if !matches!(harness, "claude-native" | "claude-proxy") { return dot_obj("unknown", format!("a {harness} seat loads no claude MCP config"), None); }
    let (Some(cwd), true) = (non_empty_any(rec, &["worktree", "cwd"]), non_empty(rec, "config_home").is_some()) else {
        return dot_obj("unknown", "record names no config home or working directory", None);
    };
    match fleetd_seats::mcp::shown_inventory(rec, Path::new(cwd), limit, settings, global_dir) {
        Ok(inv) => { let n = inv.servers.len(); dot_obj(if n > 0 { "trusted" } else { "partial" }, format!("{n} server{} declared", if n == 1 { "" } else { "s" }), None) }
        Err(why) => dot_obj("unknown", format!("MCP config refused: {why}"), None),
    }
}

fn add_note(cell: &mut Map<String, Value>, note: String) {
    let base = cell.get("reading").and_then(Value::as_str).unwrap_or("");
    let joined = if base.is_empty() { note } else { format!("{base}; {note}") };
    cell.insert("reading".into(), json!(joined));
}

/// This many unanswered hook calls in the last hour are a sign; fewer are one only while the newest call is among them.
const SILENT_HOOKS_SIGN: u64 = 3;

fn check_hook_counters(global_dir: &Path, session: &str, now: f64, dropped: UnansweredStats, idle: bool) -> Value {
    let record = (!session.is_empty()).then(|| read_json_obj(&global_dir.join(".state/reflex-state").join(session).join("counters.json"), MAX_SETTINGS_BYTES));
    // The newest call went unanswered: it is later than every call or turn edge the hook record holds.
    let answered = record.as_ref().and_then(|r| r.as_ref().ok()?.as_ref()).and_then(|c| {
        ["call-at", "helper-call-at", "turn-opened-at", "turn-ended-at"].iter().filter_map(|k| field_epoch_s(c, &[*k])).reduce(f64::max)
    });
    let newest_silent = answered.is_some_and(|at| dropped.newest_ts > at);
    if dropped.recent >= SILENT_HOOKS_SIGN || (dropped.recent > 0 && newest_silent) {
        let age = Some(age_since(now, dropped.newest_ts));
        let mut reading = format!("{} of its safety checks got no answer in the last hour", dropped.recent);
        if dropped.total > dropped.recent {
            reading.push_str(&format!(" ({} in 24h)", dropped.total));
        }
        let mut cell = dot_obj("disagree", reading, age);
        if let Some(obj) = cell.as_object_mut() {
            obj.insert("unanswered_recent".into(), json!(dropped.recent));
            obj.insert("unanswered_total".into(), json!(dropped.total));
        }
        return cell;
    }
    let mut cell = if let Some(record) = record {
        match record {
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
    } else {
        dot_obj("unknown", "seat record names no session", None)
    };
    if dropped.total > 0 {
        let old_age = age_since(now, dropped.newest_ts);
        if let Some(obj) = cell.as_object_mut() {
            obj.insert("unanswered_recent".into(), json!(dropped.recent));
            obj.insert("unanswered_total".into(), json!(dropped.total));
            obj.insert("unanswered_age_s".into(), json!(old_age));
            add_note(obj, format!("{} hook call(s) unanswered {} ago", dropped.total, crate::render::ago_words(old_age)));
        }
    }
    if dropped.away_ts > 0.0 && age_since(now, dropped.away_ts) < RECENT_UNANSWERED_S {
        if let Some(obj) = cell.as_object_mut() {
            let at = fleetd_infra::time::Zone::local().clock_12h(dropped.away_ts as i64);
            add_note(obj, format!("the server was away {at}, not this agent"));
        }
    }
    cell
}

/// Enrich `/roster` with all 10 capability dots, autofold, can_work, last_turn_age, and live children.
pub(crate) fn enrich_roster(
    data: &mut PageData,
    state_root: &Path,
    sources: &RosterSources,
    census: Option<&Census>,
    child_census: Option<&dyn ChildCensus>,
) {
    let now = now_s();
    let memo_fresh_s = sources
        .settings
        .number("stopguard.slots_memo_s")
        .ok()
        .filter(|&v| v > 0.0)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("stopguard.slots_memo_s"));
    let (memos, team_memos) = read_seats_memos_pair(Some(&sources.global_dir), &sources.chat_dir, now, memo_fresh_s, MEMO_FRESH_S);
    enrich_team_with_memos(data, census, child_census, &team_memos, now);
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    let chat_store = ChatStore::new(&sources.chat_dir, &sources.global_dir);
    let (chat_roster, chat_failed) = fleetd_chat::roster::roster_checked_shared(&chat_store);
    let seen = read_seen_beats(&chat_store);
    let health = sources.seat_health.as_ref().map(|f| f());
    let (rules, activity) = read_rules_window(state_root, &sources.global_dir, now);
    let unanswered = read_unanswered(state_root, now);
    let moods = read_moods(state_root, &sources.global_dir);
    let mood_old_s = sources.settings.number("mood.old_s").ok().filter(|&v| v > 0.0).unwrap_or(DEFAULT_MOOD_OLD_S);
    let mcp_limit = DEFAULT_MCP_LIMIT;
    let recipe_settings = HostToRecipe(&*sources.settings);
    let rest_dir = fleetd_seats::lifecycle::rest_dir(&sources.global_dir);
    let wall_held = fleetd_seats::walldoor::Door::new(&sources.global_dir).held_shared();
    let mut beacon_snap = fleetd_chat::beacons::ListenSnapshot::new(&chat_store, now);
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
    let mut always_by_project: HashMap<Option<String>, (Vec<ExpectedRule>, Vec<String>)> = HashMap::new();

    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(seat) = non_empty(obj, "seat").map(str::to_owned) else { continue };
        let chat_row = chat_roster.get(&seat).and_then(Value::as_object);
        let session = non_empty(obj, "session").or_else(|| chat_row.and_then(|r| non_empty(r, "session"))).unwrap_or("").to_owned();
        let seat_state = non_empty_any(obj, &["state", "status"]).unwrap_or("");
        let idle = is_idle_state(seat_state);
        let elsewhere = seat_state == fleetd_seats::state::ELSEWHERE;
        let proj_key = non_empty(obj, "project").map(str::to_owned);
        let (expected_rules, expected_ids) = always_by_project.entry(proj_key.clone()).or_insert_with(|| {
            let rows = fleetd_store::store_model::load_all_rows_shared(&sources.global_dir, proj_key.as_deref(), now);
            let mut by_id: BTreeMap<String, Option<f64>> = BTreeMap::new();
            for e in rows.iter().filter(|e| {
                e.load_class == "always"
                    && e.status == "live"
                    && e.injects_into(proj_key.as_deref(), true)
                    && !fleetd_store::store_model::expired(e, now)
            }) {
                let ts = rule_pin_ts(e);
                by_id
                    .entry(e.id.clone())
                    .and_modify(|prev| {
                        if let Some(t) = ts {
                            *prev = Some(prev.map_or(t, |p| p.min(t)));
                        }
                    })
                    .or_insert(ts);
            }
            let rules: Vec<ExpectedRule> = by_id.into_iter().map(|(id, pin_ts)| ExpectedRule { id, pin_ts }).collect();
            let ids: Vec<String> = rules.iter().map(|r| r.id.clone()).collect();
            (rules, ids)
        });

        let mut dots = Map::new();
        let beacon = match beacon_snap.listens(&seat, chat_row.and_then(|r| r.get("attendance"))) {
            Some(l) => match l.armed {
                Some(_) => dot_obj("covered", "its listener waits for it, armed since the last beacon pass", None),
                None => dot_obj(l.word.as_str(), l.why.as_deref().unwrap_or(l.word.as_str()), l.at.map(|t| age_since(now, t))),
            },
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
        let rules_off = sources.settings.get(fleetd_infra::seatkeeps::KEY).ok()
            .and_then(|v| fleetd_infra::seatkeeps::of_value(Some(&v), Some(&seat)))
            .is_some_and(|kept| !kept.contains("store"));
        // One read of the seat's conversation, for the rules dot and the Code Mode dot.
        let code_mode = code_mode_set(obj, &seat, &code_mode_seats);
        let talk = (obj.get("harness").and_then(Value::as_str) == Some("claude-native") || (!rules_off && !expected_rules.is_empty()))
            .then(|| resolve_seat_transcript(obj, &session, user_home).map(|p| scan_transcript_rules_kept(&p, expected_ids, Some(state_root))))
            .flatten();
        // A conversation that uses it is right whatever the home says: a switch to another account changes the home under it.
        let used = code_mode_talk(talk.as_ref(), obj.get("started_at").and_then(Value::as_f64), now);
        let code_mode_dot = match code_mode {
            Err(dot) if used["verdict"] != "trusted" => dot,
            _ => used,
        };
        let rules_dot = if rules_off {
            dot_obj("n/a", format!("off by setting {}", fleetd_infra::seatkeeps::KEY), None)
        } else if !expected_rules.is_empty() {
            if obj.get("harness").and_then(Value::as_str) == Some("vendor-cli") && crate::seat_culture::vendor_cli_word(obj) == Some("agy") {
                check_rules_from_agy(obj, talk.as_ref(), agy_newest_request(obj, &session, user_home, expected_ids), expected_rules, now)
            } else {
                check_rules_from_transcript(obj, &session, talk.as_ref(), expected_rules, expected_ids, now)
            }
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
            Some((word, at, measured)) if *at <= 0.0 || (age_since(now, *at) as f64) <= mood_old_s => {
                let age = (*at > 0.0).then(|| age_since(now, *at));
                dot_obj("ok", format!("{word}{}", if *measured { ", measured" } else { "" }), age)
            }
            said => ask_dot(&mood_state_dir(state_root, &sources.global_dir), &seat, said.map(|(_, at, _)| *at), elsewhere, now),
        };
        // Between a wake and the re-arm no waiter runs: the beacon pass's WAKING is that grace, so no waiter is owed yet.
        if beacon["verdict"] == fleetd_chat::beacons::WAKING {
            if let Some(waiter) = obj.get_mut("traits").and_then(|t| t.get_mut("waiter")).filter(|w| w["color"] == "yellow") {
                *waiter = json!({"color": "green", "detail": "its wake was just delivered: inside the re-arm grace, re-arm expected"});
            }
        }
        dots.insert("beacon".into(), beacon);
        dots.insert("health".into(), health_dot);
        dots.insert("hooks".into(), check_hook_counters(&sources.global_dir, &session, now, unanswered.get(&seat).copied().unwrap_or_default(), idle));
        dots.insert("hookpaths".into(), check_hook_paths(obj));
        dots.insert("rules".into(), rules_dot);
        dots.insert("skills".into(), check_skills_dot(obj, &vendor_words, user_home));
        dots.insert("mcps".into(), check_mcps_dot(obj, mcp_limit, &recipe_settings, &sources.global_dir));
        dots.insert("lanes".into(), lanes_dot);
        dots.insert("mood".into(), mood_dot);
        dots.insert("code_mode".into(), code_mode_dot);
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

        let walled = wall_held
            .as_deref()
            .and_then(|held| fleetd_seats::walldoor::Door::open_wall_in(held, &seat, now))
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
        let away = matches!(can_work["verdict"].as_str(), Some("walled" | "resting"))
            || ["asleep", "paused", "unattended", "parked", "saved only", "retired", "archived"]
                .contains(&obj.get("state").and_then(Value::as_str).unwrap_or("").to_lowercase().as_str());
        if away {
            if let Some(dots) = obj.get_mut("dots").and_then(Value::as_object_mut) {
                dots.insert("mood".into(), dot_obj("n/a", "", None));
            }
        }
        obj.insert("can_work".into(), can_work);
        if elsewhere {
            told_signs(obj, &sources.global_dir, &seat, now);
            if let Some(machine) = fleetd_seats::told::machine(&sources.global_dir, &seat) {
                obj.insert("machine".into(), json!(machine));
            }
            match fleetd_seats::told::quiet(&sources.global_dir, &seat, now) {
                Some(quiet @ fleetd_seats::told::Quiet::Silent(_)) => {
                    // The one line to its keeper names the rows that wait for it: no reach alarm does (fleetd-chat reach.rs).
                    let waits = fleetd_chat::reach::unfetched(state_root, &seat).map_or_else(String::new, |(rows, since)| {
                        let since = fleetd_infra::time::Zone::local().clock_12h(since);
                        format!(" (rows to it not fetched: {rows}, the oldest from {since})")
                    });
                    obj.insert("silent".into(), json!(format!("{}{waits}", quiet.words())))
                }
                Some(quiet) => obj.insert("asleep".into(), json!(quiet.words())),
                None => None,
            };
        }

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

fn told_signs(obj: &mut Map<String, Value>, global_dir: &Path, seat: &str, now: f64) {
    let Ok(Some(told)) = fleetd_seats::told::read(global_dir, seat, now) else { return };
    if let Some(dots) = obj.get_mut("dots").and_then(Value::as_object_mut) {
        for key in ["hooks", "hookpaths", "rules", "skills", "mcps", "code_mode", "lanes", "beacon"] {
            dots.insert(key.into(), dot_obj("unknown", "on another computer, and it does not say", None));
        }
        for sign in told.signs(&fleetd_seats::guest::culture_of(global_dir)) {
            dots.insert(sign.key.into(), dot_obj(sign.verdict, sign.reading, Some(told.age_s)));
        }
    }
    // The badges of the same names were read off this box's files, which are not this seat's.
    if let Some(traits) = obj.get_mut("traits").and_then(Value::as_object_mut) {
        for key in ["hooks", "rules", "skills", "mcps", "waiter"] {
            traits.remove(key);
        }
    }
    if told.fresh {
        if let Some(model) = told.word("model") {
            obj.insert("model".into(), json!(model));
        }
        if let Some(helpers) = told.number("helpers") {
            obj.insert("running".into(), json!(helpers));
            obj.remove("cap");
        }
    }
    obj.insert("told".into(), json!({"fresh": told.fresh, "when": told.when()}));
}

const CHECK_DOT_ORDER: [&str; 10] = ["beacon", "health", "hooks", "hookpaths", "rules", "skills", "mcps", "lanes", "mood", "code_mode"];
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

    // What is not all right is the page's own list, never a second judgment: this seat's row, read as the column reads it.
    let mut facts: Map<String, Value> = data.facts.iter().filter(|(k, _)| *k != "records").map(|(k, v)| (k.clone(), v.clone())).collect();
    facts.insert("records".into(), json!([row]));
    let one = PageData { state: data.state.clone(), sources: Vec::new(), facts };
    let signs: Map<String, Value> = match crate::seat_card::dots_of(&one) {
        Err(why) => return json!({"state": "unknown", "why": why}),
        Ok(rows) => rows.into_iter().flat_map(|r| r.dots).collect(),
    };
    let text = |sign: &Value, k: &str| sign.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let (unread, faults): (Vec<_>, Vec<_>) = signs.iter().partition(|(_, sign)| text(sign, "color") == "unknown");
    let mut bad: Vec<Value> = faults.iter().map(|(key, sign)| {
        json!([key, key, if text(sign, "color") == "red" { "bad" } else { "warn" }, text(sign, "detail")])
    }).collect();
    // The column says nothing of a seat with no fault, unless more than three of its signs did not read.
    if bad.is_empty() && unread.len() > 3 {
        let keys: Vec<&str> = unread.iter().map(|(key, _)| key.as_str()).collect();
        bad.push(json!(["unread", "unread", "unknown", format!("{} signs not read: {}", keys.len(), keys.join(", "))]));
    }
    let green = bad.is_empty();
    json!({"state": "ok", "seat": seat, "row": row, "dots": dots, "green": green, "bad": bad})
}

#[cfg(test)]
thread_local! {
    static TEST_SETTINGS_JSON_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_SEEN_DIR_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_SEATS_MEMOS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod roster_hotspots_tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Arc;

    struct StubSettings;
    impl SeatSettings for StubSettings {
        fn get(&self, key: &str) -> Result<Value, String> {
            Err(format!("key {key} does not resolve"))
        }
    }

    fn unique_tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-roster-hotspots-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// danger: stuck: check_hook_paths and code_mode_set re-parse full settings.json DOMs on every seat per /seats build (~7 MiB/build).
    #[test]
    fn settings_summary_cache_avoids_reparsing_settled_settings_json_and_invalidates_on_edit() {
        let root = unique_tmp("settings-cache");
        let wt = root.join("wt");
        let ch = root.join("home");
        let bin = root.join("hook-ok");
        fs::create_dir_all(wt.join(".claude")).unwrap();
        fs::create_dir_all(&ch).unwrap();
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();

        let make_doc = |prog: &Path, code_mode: &str| {
            let pad = "p".repeat(1024);
            json!({
                "env": {
                    fleetd_seats::seathooks::CODE_MODE_ENV: code_mode,
                    "PAD": pad
                },
                "hooks": {
                    "PreToolUse": [{"hooks": [{"command": format!("{} --flag", prog.display())}]}]
                }
            })
            .to_string()
        };
        let ch_settings = ch.join("settings.json");
        let wt_settings = wt.join(".claude/settings.json");
        fs::write(&ch_settings, make_doc(&bin, "1")).unwrap();
        fs::write(&wt_settings, make_doc(&bin, "0")).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let opted: HashSet<String> = ["seat-a".to_owned()].into_iter().collect();

        TEST_SETTINGS_JSON_PARSES.with(|c| c.set(0));
        for _ in 0..20 {
            let rec = json!({
                "seat": "seat-a",
                "harness": "claude-native",
                "worktree": wt.display().to_string(),
                "config_home": ch.display().to_string(),
            })
            .as_object()
            .unwrap()
            .clone();
            let dot = check_hook_paths(&rec);
            assert_eq!(dot["verdict"], "trusted");
            assert_eq!(dot["reading"], "2 hook program(s) exist");
            assert!(code_mode_set(&rec, "seat-a", &opted).is_ok());
        }
        let parses = TEST_SETTINGS_JSON_PARSES.with(|c| c.get());
        assert!(
            parses <= 2,
            "20 warm check_hook_paths+code_mode_set passes must parse each settled settings.json at most once (parsed {parses} times)"
        );

        // Editing config_home/settings.json must invalidate immediately for both hooks and code_mode.
        let missing = root.join("hook-missing");
        let stage = ch.join("settings.json.tmp");
        fs::write(&stage, make_doc(&missing, "0")).unwrap();
        fs::rename(&stage, &ch_settings).unwrap();
        let rec = json!({
            "seat": "seat-a",
            "harness": "claude-native",
            "worktree": wt.display().to_string(),
            "config_home": ch.display().to_string(),
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(check_hook_paths(&rec)["verdict"], "disagree");
        let err_dot = code_mode_set(&rec, "seat-a", &opted).unwrap_err();
        assert_eq!(err_dot["verdict"], "disagree");

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: read_seen_beats scans all 5000+ chat_dir entries on every /seats build even when chat_dir holds zero .seen.* files.
    #[test]
    fn read_seen_beats_caches_settled_chat_dir_and_tracks_new_and_updated_seen_files() {
        let root = unique_tmp("seen-cache");
        let global = root.join("global");
        let chat = root.join("chat");
        let store = ChatStore::new(&chat, &global);
        let seen_dir = store.state_path("seen", "");
        fs::create_dir_all(&seen_dir).unwrap();
        fs::create_dir_all(&chat).unwrap();
        for i in 0..400 {
            fs::write(chat.join(format!("room-{i:04}.jsonl")), "").unwrap();
        }
        let bob = seen_dir.join(".seen.bob");
        fs::write(&bob, "1").unwrap();
        let t1 = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options().write(true).open(&bob).unwrap().set_modified(t1).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let cold = read_seen_beats(&store);
        assert_eq!(cold.get("bob").copied(), Some(1_700_000_000.0));
        assert!(!cold.contains_key("alice"));

        TEST_SEEN_DIR_SCANS.with(|c| c.set(0));
        for _ in 0..10 {
            let warm = read_seen_beats(&store);
            assert_eq!(warm.get("bob").copied(), Some(1_700_000_000.0));
        }
        let warm_scans = TEST_SEEN_DIR_SCANS.with(|c| c.get());
        assert_eq!(warm_scans, 0, "10 warm read_seen_beats calls on settled dirs must do 0 read_dir scans (did {warm_scans})");

        // In-place mtime update on an existing .seen.* file must still be observed immediately.
        let t2 = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_500);
        fs::File::options().write(true).open(&bob).unwrap().set_modified(t2).unwrap();
        let updated = read_seen_beats(&store);
        assert_eq!(updated.get("bob").copied(), Some(1_700_000_500.0));

        // Adding a brand-new .seen.alice in chat_dir must invalidate dir stamp immediately.
        let alice = chat.join(".seen.alice");
        fs::write(&alice, "1").unwrap();
        let with_alice = read_seen_beats(&store);
        assert!(with_alice.contains_key("alice"), "new .seen.* file in chat_dir must be seen immediately");

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: enrich_roster called read_seats_memos twice (once inside enrich_team, once in enrich_roster) on every /seats build.
    #[test]
    fn enrich_roster_reads_seats_memos_once_per_build() {
        let root = unique_tmp("memos-once");
        let global = root.join("global");
        let state = root.join("state");
        let chat = root.join("chat");
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&chat).unwrap();
        let now = now_s();
        fs::write(
            chat.join("seats.jsonl"),
            format!("{}\n", json!({"at": now - 10.0, "seat": "s1", "free": 2, "cap": 4, "running": 2})),
        )
        .unwrap();

        let mut facts = Map::new();
        facts.insert("records".into(), json!([{"seat": "s1", "state": "Working", "harness": "vendor-cli"}]));
        let mut data = PageData::ready(Vec::new(), facts);
        let sources = RosterSources {
            global_dir: global.clone(),
            chat_dir: chat.clone(),
            settings: Arc::new(StubSettings),
            seat_health: None,
        };

        TEST_SEATS_MEMOS_CALLS.with(|c| c.set(0));
        enrich_roster(&mut data, &state, &sources, None, None);
        let calls = TEST_SEATS_MEMOS_CALLS.with(|c| c.get());
        assert_eq!(calls, 1, "enrich_roster must read seats memos once per build, not twice (called {calls} times)");
        let rec = &data.facts["records"][0];
        assert_eq!(rec["cap"], json!(4));
        assert_eq!(rec["running"], json!(2));
        assert_eq!(rec["dots"]["lanes"]["verdict"], "ok");

        // Verify heap census registers both new bounded caches once touched.
        let _ = read_seen_beats(&ChatStore::new(&chat, &global));
        let _ = read_settings_summary(&root.join("missing-settings.json"));
        let _ = settings_summary_cache();
        let _ = seen_dir_cache();
        let registered = fleetd_infra::heap::registered();
        assert!(registered.iter().any(|r| r.owner == "console.roster.settings_summary_cache"));
        assert!(registered.iter().any(|r| r.owner == "console.roster.seen_dir_cache"));

        // Verify wall_held + roster_checked_shared + ListenSnapshot end-to-end in enrich_roster.
        let pid = u64::from(std::process::id());
        let beacons_dir = global.join(".state/beacons");
        fs::create_dir_all(&beacons_dir).unwrap();
        fs::write(
            beacons_dir.join(format!("s1.{pid}.json")),
            json!({"seat": "s1", "pid": pid, "phase": "waiting", "armed": now - 5.0, "waiter": {"follow": true}}).to_string(),
        )
        .unwrap();
        fs::write(
            chat.join(".roster.json"),
            json!({"s1": {"attendance": {"state": "DEAF", "at": now - 60.0, "why": "no live beacon"}}}).to_string(),
        )
        .unwrap();
        fs::write(
            global.join(".state/wall-door.json"),
            json!({"s1": {"since": now - 10.0, "until": now + 600.0, "hold": "watch"}}).to_string(),
        )
        .unwrap();
        let mut facts2 = Map::new();
        facts2.insert("records".into(), json!([{"seat": "s1", "state": "Working", "harness": "vendor-cli"}]));
        let mut data2 = PageData::ready(Vec::new(), facts2);
        enrich_roster(&mut data2, &state, &sources, None, None);
        let rec2 = &data2.facts["records"][0];
        assert_eq!(rec2["can_work"]["verdict"], "walled");
        assert_eq!(rec2["dots"]["beacon"]["verdict"], "covered");

        // Between the wake and the re-arm the beacon pass says WAKING: neither the beacon nor the waiter is a sign.
        fs::remove_file(beacons_dir.join(format!("s1.{pid}.json"))).unwrap();
        fs::remove_file(global.join(".state/wall-door.json")).unwrap();
        let none = json!({"color": "yellow", "detail": "no waiter running: nothing wakes this seat, rows wait unread"});
        for (word, signs) in [("WAKING", vec![]), ("DEAF", vec!["beacon", "waiter"])] {
            fs::write(
                chat.join(".roster.json"),
                json!({"s1": {"attendance": {"state": word, "at": now_s(), "why": "one-shot rang; re-arm expected"}}}).to_string(),
            )
            .unwrap();
            let mut facts = Map::new();
            facts.insert("records".into(), json!([{"seat": "s1", "state": "Listening", "harness": "vendor-cli", "traits": {"waiter": none}}]));
            let mut page = PageData::ready(Vec::new(), facts);
            enrich_roster(&mut page, &state, &sources, None, None);
            page.state = "ok".into();
            let told = crate::seat_card::dots_of(&page).unwrap().remove(0).dots;
            let heard: Vec<&str> = ["beacon", "waiter"].into_iter().filter(|k| told.get(*k).is_some_and(|s| s["color"] != "unknown")).collect();
            assert_eq!(heard, signs, "{word}: {told:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }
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
        assert_eq!(bad[0], json!(["stuck", "stuck", "bad", "looks stuck: seat health: sensor firing"]));
        let mut empty = row;
        empty["dots"]["health"]["reading"] = json!("its credit is empty: the vendor refuses each request");
        let doc = seat_check_doc(&page_data(json!([empty])), "alpha");
        assert_eq!(doc["bad"], json!([["credit", "credit", "bad", "its credit is empty: seat health: its credit is empty: the vendor refuses each request"]]));
    }

    #[test]
    fn seat_check_doc_marks_a_green_seat_and_names_an_unknown_one() {
        let row = json!({
            "seat": "alpha",
            "dots": {"beacon": {"dot": "ok", "reading": "live"}},
            "traits": {"carry": {"color": "green", "detail": "delivered"}},
            "can_work": {"verdict": "ok", "text": "can work now"},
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

    /// danger: stuck: scan_transcript_rules re-reads 1+4+16 MiB per active seat on every append, burning >1 MB/s real disk IO on fleetd-console-fill
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_transcript_rules_uses_incremental_append_delta_and_catches_compaction_and_rewrite() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-roster-rules-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("sess.jsonl");
        let pad = "x".repeat(4000);
        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"system","content":"PREMISE rule-a: keep clean"})).unwrap();
        for _ in 0..1300 {
            writeln!(f, "{}", json!({"type":"assistant","content":pad})).unwrap();
        }
        f.flush().unwrap();
        drop(f);
        assert!(fs::metadata(&path).unwrap().len() > 5 * 1024 * 1024);

        let expected = vec!["rule-a".to_owned(), "rule-b".to_owned()];
        let cold = scan_transcript_rules(&path, &expected).unwrap();
        assert_eq!((cold.found, cold.after_compaction), (1, false));

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for i in 0..5 {
            let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
            if i == 2 {
                writeln!(app, "{}", json!({"type":"system","content":"MOVE rule-b: act"})).unwrap();
            } else {
                writeln!(app, "{}", json!({"type":"user","content":format!("turn-{i}")})).unwrap();
            }
            drop(app);
            let h = scan_transcript_rules(&path, &expected).unwrap();
            assert_eq!(h.found, if i >= 2 { 2 } else { 1 });
            assert!(!h.after_compaction);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert!(delta < 64 * 1024, "5 small appends read {delta} B (expected < 64 KiB)");

        // Appending a compact_boundary resets pre-compaction matches.
        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"system","subtype":"compact_boundary"})).unwrap();
        writeln!(app, "{}", json!({"type":"system","content":"PRIOR 0.9 rule-b: post"})).unwrap();
        drop(app);
        let post = scan_transcript_rules(&path, &expected).unwrap();
        assert_eq!((post.found, post.after_compaction), (1, true));

        // In-place rewrite / truncation invalidates the incremental cursor.
        fs::write(&path, format!("{}\n", json!({"type":"user","content":"fresh"}))).unwrap();
        let rewritten = scan_transcript_rules(&path, &expected).unwrap();
        assert_eq!((rewritten.found, rewritten.after_compaction), (0, false));

        // Kept for the next front: held while the file has the very stamp, read again once it moved. The count is
        // falsified to 2 so that a hit is told from a fresh read.
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        scan_transcript_rules(&path, &expected).unwrap();
        let mut kept = rules_kept();
        let rows = kept["rows"].as_array_mut().unwrap();
        rows.retain(|r| r[0].as_str() == path.to_str());
        assert_eq!(rows.len(), 1, "the settled answer is kept");
        rows[0][3] = json!(2);
        evict_rules_path(&path);
        hold_kept_rules(&kept);
        assert_eq!(scan_transcript_rules(&path, &expected).unwrap().found, 2, "an unchanged file is not read again");
        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"system","content":"PREMISE rule-a: again"})).unwrap();
        drop(app);
        evict_rules_path(&path);
        hold_kept_rules(&kept);
        assert_eq!(scan_transcript_rules(&path, &expected).unwrap().found, 1, "a changed file is read again");
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: check_rules_from_devin_talk re-walks unchanged/appended Devin SQLite chains on every /seats fill
    #[cfg(target_os = "linux")]
    #[test]
    fn check_rules_from_devin_talk_caches_unchanged_and_appended_sessions_and_invalidates_edits() {
        let root = std::env::temp_dir().join(format!("fleet-roster-devin-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let db_dir = root.join("devin-cli/devin/cli");
        fs::create_dir_all(&db_dir).unwrap();
        let conn = rusqlite::Connection::open(db_dir.join("sessions.db")).unwrap();
        conn.execute_batch(
            "pragma journal_mode=wal;
             create table sessions (id text primary key, main_chain_id integer);
             create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, created_at integer, unique(session_id, node_id));",
        )
        .unwrap();
        let pad = "p".repeat(4000);
        let now = 1_798_200_000i64;
        let put = |c: &rusqlite::Connection, s: &str, id: i64, p: Option<i64>, msg: &str, t: i64| {
            c.execute("insert into message_nodes values (?,?,?,?,?)", rusqlite::params![s, id, p, msg, t]).unwrap();
        };
        let tx = conn.unchecked_transaction().unwrap();
        put(&tx, "sess-idle", 0, None, r#"{"role":"system","content":"PREMISE rule-a: alpha"}"#, now - 600);
        let pad_msg = json!({"role": "assistant", "content": pad}).to_string();
        for n in 1..600i64 {
            put(&tx, "sess-idle", n, Some(n - 1), &pad_msg, now - 600 + n);
        }
        tx.execute("insert into sessions values ('sess-idle', 599), ('sess-other', 0)", []).unwrap();
        tx.commit().unwrap();

        let rec = json!({"harness":"vendor-cli","config_home":root.join("devin-cli/config"),"agent_cmd":"devin --auto"})
            .as_object()
            .unwrap()
            .clone();
        let exp = vec!["rule-a".to_owned(), "rule-b".to_owned()];
        let exp_rules: Vec<ExpectedRule> = exp.iter().map(|id| ExpectedRule { id: id.clone(), pin_ts: None }).collect();
        let cold = check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, now as f64);
        assert_eq!((&cold["verdict"], &cold["reading"]), (&json!("partial"), &json!("1 of 2 rules in live talk")));

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for i in 0..10i64 {
            put(&conn, "sess-other", i + 1, Some(i), r#"{"role":"user","content":"sibling"}"#, now + i);
            conn.execute("update sessions set main_chain_id = ? where id = 'sess-other'", [i + 1]).unwrap();
            let warm = check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, (now + i) as f64);
            assert_eq!(warm["verdict"], "partial");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert!(warm_rchar < 512 * 1024, "10 warm calls read {warm_rchar} B");

        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        put(&conn, "sess-idle", 600, Some(599), r#"{"role":"user","content":"go"}"#, now + 20);
        put(&conn, "sess-idle", 601, Some(600), r#"{"role":"system","content":"MOVE rule-b: beta"}"#, now + 21);
        conn.execute("update sessions set main_chain_id = 601 where id = 'sess-idle'", []).unwrap();
        let app = check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, (now + 25) as f64);
        let app_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b1);
        assert_eq!((&app["verdict"], &app["reading"]), (&json!("trusted"), &json!("2 of 2 rules in live talk")));
        assert!(app_rchar < 512 * 1024, "2-node append read {app_rchar} B");

        put(&conn, "sess-idle", 700, None, r#"{"role":"user","content":"fresh"}"#, now + 30);
        conn.execute("update sessions set main_chain_id = 700 where id = 'sess-idle'", []).unwrap();
        assert_eq!(check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, (now + 35) as f64)["verdict"], "disagree");

        conn.execute("update message_nodes set chat_message = ? where session_id='sess-idle' and node_id=700", [r#"{"role":"system","content":"PREMISE rule-a: edit"}"#]).unwrap();
        assert_eq!(check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, (now + 40) as f64)["verdict"], "partial");

        drop(conn);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(check_rules_from_devin_talk(&rec, "sess-idle", &exp_rules, &exp, (now + 50) as f64)["verdict"], "unknown");
    }

    // danger: reached-people: a sign that does not name the cut has its remedy write the same file again
    #[test]
    fn a_devin_guide_over_what_devin_reads_is_named_on_the_rules_cell() {
        let root = std::env::temp_dir().join(format!("fleet-roster-devin-limit-{}", std::process::id()));
        let file = root.join("config/devin/AGENTS.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let rec = json!({"harness":"vendor-cli","cli":"devin","config_home":root.join("config"),"started_at":1_000.0}).as_object().unwrap().clone();
        let ids = vec!["rule-a".to_owned(), "rule-b".to_owned()];
        let cell = |guide: String, verdict: &str| {
            fs::write(&file, guide).unwrap();
            let got = with_guide_file(&rec, dot_obj(verdict, "1 of 2 rules in live talk", None), &ids);
            (got["verdict"].as_str().unwrap().to_owned(), got["reading"].as_str().unwrap().to_owned())
        };
        let pad = "x".repeat(16_384);
        assert_eq!(cell(format!("PREMISE rule-a: a\n{pad}\nPREMISE rule-b: b\n"), "partial").1,
                   "1 of 2 rules in live talk; its guide is 37 bytes over what Devin reads (16,384): the last rules are cut");
        let (verdict, said) = cell(format!("PREMISE rule-a: a\nPREMISE rule-b: b\n{pad}"), "trusted");
        assert!(verdict == "partial" && said.ends_with("(16,384): its end is cut"), "{verdict}: {said}");
        assert!(cell("PREMISE rule-a: a\nPREMISE rule-b: b\n".to_owned(), "partial").1.ends_with("it reads that from its next start"));
        assert_eq!(cell("PREMISE rule-a: a\n".to_owned(), "trusted").1, "1 of 2 rules in live talk");
        let _ = fs::remove_dir_all(&root);
    }

    /// Build a valid single-frame uncompressed zstd stream,
    /// splitting payloads into raw blocks <= 128 KiB so multi-MiB `.jsonl.zst` fixtures decode cleanly.
    fn stored_zst_blocks(bytes: &[u8]) -> Vec<u8> {
        // Zstd frame header: magic (4B) + FHD=0x00 (single_segment=0, no dict, no fcs) + window descriptor 0x38.
        let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38];
        let max_block = 64 * 1024;
        let mut off = 0usize;
        loop {
            let end = (off + max_block).min(bytes.len());
            let last = u32::from(end == bytes.len());
            let chunk = &bytes[off..end];
            // Block header (3B LE): bit0=last, bits1..2=0 (raw block), bits3..23=block_size.
            let head = ((u32::try_from(chunk.len()).unwrap() << 3) | last).to_le_bytes();
            out.extend_from_slice(&head[..3]);
            out.extend_from_slice(chunk);
            if last == 1 {
                break;
            }
            off = end;
        }
        out
    }

    /// danger: stuck: scan_transcript_rules decodes 16 MiB tails of >4 MiB packed .jsonl.zst transcripts on every rule-set change, missing PACKED_TAIL_CACHE (4 MiB cap) and pinning 34+ MiB live inuse heap
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_transcript_rules_packed_zst_streams_without_reread_on_rule_change() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-packed-stream-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let zst_path = root.join("asleep-seat.jsonl.zst");

        // Build >5 MiB uncompressed JSONL (> PACKED_TAIL_WINDOW_CAP = 4 MiB) with a compact_boundary and rules after it.
        let pad_line = format!("{}\n", json!({"type": "assistant", "content": "p".repeat(4000)}));
        let mut plain = String::with_capacity(5_500_000);
        plain.push_str(&format!("{}\n", json!({"type": "system", "content": "PREMISE pre-compact: old"})));
        for _ in 0..1300 {
            plain.push_str(&pad_line);
        }
        plain.push_str(&format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"})));
        plain.push_str(&format!("{}\n", json!({"type": "system", "content": "PREMISE rule-alpha: keep\nPRIOR 0.90 rule-beta: gate"})));
        assert!(plain.len() > 5 * 1024 * 1024);
        fs::write(&zst_path, stored_zst_blocks(plain.as_bytes())).unwrap();

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let cold = scan_transcript_rules(&zst_path, &["rule-alpha".into(), "rule-beta".into(), "pre-compact".into()]).unwrap();
        assert_eq!((cold.found, cold.after_compaction, cold.over_window), (2, true, false));

        // Varying expected rule sets must NOT re-decompress the >5 MiB packed transcript (was 4 x 5 MiB = 20+ MiB).
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let sets: [&[&str]; 4] = [
            &["rule-alpha", "rule-beta", "rule-gamma"],
            &["rule-alpha"],
            &["rule-beta", "pre-compact"],
            &["rule-gamma", "rule-delta"],
        ];
        let mut counts = Vec::new();
        for set in sets {
            let owned: Vec<String> = set.iter().map(|s| (*s).to_owned()).collect();
            let hit = scan_transcript_rules(&zst_path, &owned).unwrap();
            counts.push((hit.found, hit.after_compaction));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert_eq!(counts, vec![(2, true), (1, true), (1, true), (0, true)]);
        assert!(
            warm_rchar < 64 * 1024,
            "4 rule-set lookups over unchanged >5 MiB .jsonl.zst read {warm_rchar} B (expected < 64 KiB, not 20+ MiB re-decompression)"
        );
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "console.roster.packed_rules_cache"),
            "console.roster.packed_rules_cache must be registered in fleetd_infra::heap::registered()"
        );

        // Replacing the .zst invalidates immediately.
        let replacement = format!("{}\n", json!({"type": "system", "content": "MOVE rule-gamma: fresh"}));
        fs::write(&zst_path, stored_zst_blocks(replacement.as_bytes())).unwrap();
        let after = scan_transcript_rules(&zst_path, &["rule-alpha".into(), "rule-gamma".into()]).unwrap();
        assert_eq!((after.found, after.after_compaction), (1, false));
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: read_unanswered and read_moods pin raw 512 KiB JSONLs in FILE_CACHE and allocate+reparse every line on every /seats build
    #[cfg(target_os = "linux")]
    #[test]
    fn read_unanswered_and_moods_cache_parsed_without_pinning_file_cache_and_invalidate_on_edit() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-unans-mood-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let state = root.join("state");
        let global = root.join("global");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(global.join(".state")).unwrap();
        let now = 1_798_200_000.0;

        let mut unans = String::new();
        for i in 0..900 {
            let row = json!({"seat": format!("seat-{}", i % 10), "event": "PreToolUse", "at": now - 60.0 - (i as f64) * 10.0, "pad": "u".repeat(420)});
            unans.push_str(&row.to_string());
            unans.push('\n');
        }
        let unans_path = state.join("hooks-unanswered.jsonl");
        fs::write(&unans_path, unans.as_bytes()).unwrap();
        assert!(unans.len() > 400_000);

        let mut moods = String::new();
        for i in 0..300 {
            let row = json!({"seat": format!("seat-{}", i % 10), "mood": "steady", "at": now - 30.0 + (i as f64) * 0.01, "pad": "m".repeat(350)});
            moods.push_str(&row.to_string());
            moods.push('\n');
        }
        let moods_path = global.join(".state/seat-mood.jsonl");
        fs::write(&moods_path, moods.as_bytes()).unwrap();
        assert!(moods.len() > 100_000);

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let u0 = read_unanswered(&state, now);
        let m0 = read_moods(&state, &global);
        assert!(u0.get("seat-0").is_some_and(|s| s.total > 0 && s.recent > 0));
        assert_eq!(m0.get("seat-0").map(|v| v.0.as_str()), Some("steady"));
        assert!(
            !crate::backing::file_cache_contains(&unans_path),
            "read_unanswered must not pin raw hooks-unanswered.jsonl in FILE_CACHE"
        );
        assert!(
            !crate::backing::file_cache_contains(&moods_path),
            "read_moods must not pin raw seat-mood.jsonl in FILE_CACHE"
        );

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..16 {
            assert_eq!(read_unanswered(&state, now).get("seat-0").map(|s| (s.recent, s.total)), u0.get("seat-0").map(|s| (s.recent, s.total)));
            assert_eq!(read_moods(&state, &global), m0);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert!(warm_rchar < 16 * 1024, "16 warm read_unanswered+read_moods calls read {warm_rchar} B (expected < 16 KiB)");

        // Dynamic aging on cache hit: advancing `now` drops recent counts past 1h without re-reading disk.
        let later = read_unanswered(&state, now + RECENT_UNANSWERED_S as f64 + 120.0);
        assert_eq!(later.get("seat-0").map(|s| s.recent), Some(0));

        // Edit/append invalidates immediately.
        fs::write(&moods_path, format!("{}\n", json!({"seat": "seat-0", "mood": "bright", "at": now}))).unwrap();
        let m1 = read_moods(&state, &global);
        assert_eq!(m1.get("seat-0").map(|v| v.0.as_str()), Some("bright"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    // danger: stuck: adding one always-on rule busts (path, ids_hash) in TRANSCRIPT_RULES_CACHE for every live plain .jsonl seat, causing 21 MiB x 31 seats (~650 MiB) of triple-read transcript scans in seat-harness and /seats builds.
    #[test]
    fn scan_transcript_rules_plain_jsonl_reuses_ids_across_rule_changes_without_rereading() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-plain-ids-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (talk, state) = (root.join("talk"), root.join("state"));
        fs::create_dir_all(&talk).unwrap();
        let scan_transcript_rules = |p: &Path, ids: &[String]| scan_transcript_rules_kept(p, ids, Some(&state));
        let path = talk.join("sess.jsonl");
        let pad = "p".repeat(4000);
        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"system","content":"PREMISE rule-a: alpha"})).unwrap();
        writeln!(f, "{}", json!({"type":"system","content":"MOVE rule-b: beta"})).unwrap();
        for _ in 0..1500 {
            writeln!(f, "{}", json!({"type":"assistant","content":pad})).unwrap();
        }
        f.flush().unwrap();
        drop(f);
        let flen = fs::metadata(&path).unwrap().len();
        assert!(flen > 5 * 1024 * 1024);

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let cold = scan_transcript_rules(&path, &["rule-a".into(), "rule-b".into()]).unwrap();
        let cold_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert_eq!((cold.found, cold.after_compaction), (2, false));
        assert!(
            cold_read < flen + 256 * 1024,
            "cold plain scan must read disjoint reverse chunks (<= file size + 256 KiB), read {cold_read} B for {flen} B file"
        );

        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let h1 = scan_transcript_rules(&path, &["rule-a".into(), "rule-b".into(), "rule-c".into()]).unwrap();
        assert_eq!((h1.found, h1.after_compaction), (2, false));
        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"system","content":"PRIOR 0.90 rule-c: gamma"})).unwrap();
        drop(app);
        let h2 = scan_transcript_rules(&path, &["rule-a".into(), "rule-b".into(), "rule-c".into(), "rule-d".into()]).unwrap();
        assert_eq!((h2.found, h2.after_compaction), (3, false));
        let h3 = scan_transcript_rules(&path, &["rule-a".into(), "rule-c".into()]).unwrap();
        assert_eq!((h3.found, h3.after_compaction), (2, false));
        let warm_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b1);
        assert!(
            warm_read < 64 * 1024,
            "rule-set changes + small append on plain .jsonl must not re-read 6 MiB transcript (< 64 KiB), read {warm_read} B"
        );

        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"system","subtype":"compact_boundary"})).unwrap();
        writeln!(app, "{}", json!({"type":"system","content":"REF rule-d: post-compact"})).unwrap();
        drop(app);
        let post = scan_transcript_rules(&path, &["rule-a".into(), "rule-d".into()]).unwrap();
        assert_eq!((post.found, post.after_compaction), (1, true));
        assert!(plain_rules_ckpt_path(&state, &path).is_file(), "a can_inc scan keeps its cursor in the state folder");
        assert_eq!(fs::read_dir(&talk).unwrap().count(), 1, "nothing new stands in the transcript's folder");

        evict_rules_path(&path);
        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"system","content":"MOVE rule-a: again"})).unwrap();
        drop(app);
        let b2 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let resumed = scan_transcript_rules(&path, &["rule-a".into(), "rule-d".into()]).unwrap();
        let resumed_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b2);
        assert_eq!((resumed.found, resumed.after_compaction), (2, true));
        assert!(
            resumed_read < 64 * 1024,
            "restart resume via the kept checkpoint must read only the appended delta (< 64 KiB), read {resumed_read} B"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
