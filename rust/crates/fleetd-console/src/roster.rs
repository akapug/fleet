//! Live `/team` (process tree + exact-session child census) and `/roster` (9 capability dots +
//! autofold + can-work + last-turn + code-mode + live children) enrichment over the single `SeatWalk` pass.

use crate::backing::{
    open_read, read_cached_append_tail_bytes, read_json_document, read_tail_unheld, settled_dir_stamp,
    settled_file_stamp, whole_tail_lines, FileStamp, PageData, ReadError,
};
use crate::byte_cache::ByteCache;
use crate::seat_walk::{ChildCensus, RosterSources};
use fleetd_chat::store::{seat_key, ChatStore};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript;
use fleetd_seats::census::{Census, Row as ProcRow};
use fleetd_seats::host::Settings as SeatSettings;
use fleetd_seats::recipe::{Lookup, Settings as RecipeSettings};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

mod rules;
pub(crate) use rules::*;

const STALE_TURN_S: f64 = 3600.0;
const RECENT_UNANSWERED_S: u64 = 3600;
const RULES_WINDOW_S: f64 = 86_400.0;
const MEMO_FRESH_S: f64 = 1800.0;
const DEFAULT_MCP_LIMIT: u64 = 1 << 20;
const MAX_TAIL_BYTES: u64 = 512 << 10;
const MAX_SETTINGS_BYTES: u64 = 256 << 10;
const EPOCH_MS_FLOOR: f64 = 1e12;
const RULES_CACHE_MAX_FILES: usize = 1024;
const ALWAYS_ROWS_MAX: usize = 64;
const RULES_CACHE_MAX_EVENTS_PER_FILE: usize = 65_536;
const RULES_CACHE_MAX_BYTES: usize = 16 << 20;
const MEMO_SEATS_CACHE_MAX: usize = 32;
const MEMO_SLOTS_DIR_CACHE_MAX: usize = 32;
const MEMO_SLOT_FILE_CACHE_MAX: usize = 512;
const MEMO_UNANSWERED_CACHE_MAX: usize = 16;
const MEMO_MOODS_CACHE_MAX: usize = 16;
const STOP_SLOTS_MAX_FILES: usize = 512;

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
    let slice: &[u8] = whole_tail_lines(&raw, start > 0);
    Ok(String::from_utf8_lossy(slice).lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect())
}

/// The settings-file parse count the hot-path test holds: a parse is counted exactly when the
/// shared reader got as far as parsing — a read that failed never reached it.
#[cfg(test)]
fn count_settings_parse(path: &Path, parsed: bool) {
    if parsed
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "settings.json" || n == "settings.local.json")
    {
        TEST_SETTINGS_JSON_PARSES.with(|c| c.set(c.get() + 1));
    }
}

#[cfg(not(test))]
fn count_settings_parse(_path: &Path, _parsed: bool) {}

fn read_json_obj(path: &Path, max_bytes: u64) -> Result<Option<Map<String, Value>>, String> {
    let res = read_json_document(path, max_bytes as usize);
    count_settings_parse(path, matches!(&res, Ok(_) | Err(ReadError::Shape(_))));
    match res {
        Ok((Value::Object(map), _)) => Ok(Some(map)),
        Ok(_) => Err("expected JSON object".into()),
        Err(ReadError::NotFound) => Ok(None),
        Err(ReadError::TooLarge) => Err("exceeds byte bound".into()),
        Err(ReadError::Shape(e)) => Err(e),
        Err(e) => Err(e.to_string()),
    }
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
    // fail-open-allow: an ask mark that does not read is a cell that says no ask, never a wrong mood.
    // read_bounded keeps read_no_follow's guarantees (no-follow open, regular file, same bound) and
    // serves a settled mark from the filecache instead of re-reading it on every agents read.
    let asks: Vec<f64> = fleetd_infra::filecache::read_bounded(&mood_dir.join("seat-mood").join(format!("{}.asked", seat.to_lowercase())), 1 << 20).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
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

/// A measured mood's reason as the owner reads it.
fn plain_why(why: &str) -> String {
    if why == "no refusal in the window" { return "fleet's guards have not stopped it lately".to_owned(); }
    let words: Vec<&str> = why.split_whitespace().collect();
    let count = match words.first() {
        Some(&"1") => "once".to_owned(),
        Some(n) if words.get(1).is_some_and(|w| w.starts_with("refusal")) => format!("{n} times"),
        _ => return why.to_owned(),
    };
    if words.get(2..5) == Some(&["in", "a", "row"][..]) { return format!("fleet's guards stopped it {count} in a row"); }
    match words.iter().position(|w| *w == "in").and_then(|at| words.get(at + 1)) {
        Some(mins) => format!("fleet's guards stopped it {count} in {mins} min"),
        None => why.to_owned(),
    }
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
            let said = if measured { row["measured"]["reason"].as_str().map(plain_why).or_else(|| row["measured"]["state"].as_str().map(str::to_owned)) } else {
                ["blocker", "why", "word"].iter().find_map(|k| row["report"][*k].as_str()).map(str::to_owned)
            };
            let at = row["age_s"].as_f64().map(|age| now - age);
            let old = at.is_some_and(|at| now - at > old_s || state_changed_at(obj, down_since, &rest_dir).is_some_and(|changed| changed > at));
            let mut mood = json!({"level": row["level"], "mood": row["mood"], "face": row["face"], "stale": row["stale"], "old": old, "at": at,
                "blocked": !measured && row["report"]["blocker"].is_string(),
                "age_s": row["age_s"].as_f64().map(|a| a as u64), "said": said.unwrap_or_default(), "source": row["source"]});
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

/// A record's role is a copy of its team's, taken at the agent's first start and not written again, so a lead named
/// since then read "builder". Where the project's authored team names the agent, its role is the team's.
pub(crate) fn enrich_team_roles(data: &mut PageData, global: &Path) {
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    let doc = |path: &Path| crate::backing::read_json_document(path, 8 << 20).ok().map(|(v, _)| v);
    // The authored teams first: where nobody wrote one, no role is a copy, and the registry, a store of its own, is not read.
    let Some(authored) = doc(&fleetd_seats::team::authored_path(global)) else { return };
    let Some(authored) = authored.as_object() else { return };
    let (Ok(policy), Some(registry)) = (fleetd_seats::team::home_policy(global), doc(&global.join("registry.json"))) else { return };
    let mut teams = HashMap::new();
    for rec in records.iter_mut() {
        // A record that names no project has the team's that lists it in team_project, as its other readers take it.
        let named = rec["project"].as_str().filter(|p| !p.trim().is_empty()).or_else(|| rec["team_project"].as_str());
        let (Some(seat), Some(project)) = (rec["seat"].as_str(), named) else { continue };
        let members = teams.entry(project.to_owned()).or_insert_with(|| {
            let at = registry["projects"][project]["path"].as_str()?;
            fleetd_seats::team::team_in(authored, project, at, &policy).ok()?.map(|team| team.members)
        });
        let role = members.iter().flatten().find(|m| m["seat"] == seat).and_then(|m| m["role"].as_str()).map(str::to_owned);
        if let Some(role) = role { rec["role"] = Value::from(role); }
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

/// One turn's firing; `seat` where it is not the one the file is named for.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuleEvent {
    #[serde(rename = "l")]
    line_start: u64,
    #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
    seat: Option<String>,
    #[serde(rename = "f")]
    fired: u64,
    #[serde(rename = "a")]
    at: f64,
}

impl RuleEvent {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.seat.as_ref().map_or(0, String::capacity)
    }
}

#[derive(Serialize, Deserialize)]
struct CachedRulesFile {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    offset: u64,
    file_len: u64,
    events: VecDeque<RuleEvent>,
    trailing: Option<RuleEvent>,
}

impl CachedRulesFile {
    fn approx_bytes(&self, path: &Path) -> usize {
        let ev_bytes: usize = self.events.iter().map(RuleEvent::approx_bytes).sum();
        let tr_bytes = self.trailing.as_ref().map_or(0, RuleEvent::approx_bytes);
        path
            .as_os_str()
            .len()
            .saturating_add(ev_bytes)
            .saturating_add(tr_bytes)
            .saturating_add(std::mem::size_of::<Self>())
    }
}

struct RulesFileCache {
    cache: ByteCache<PathBuf, CachedRulesFile>,
    /// The always-on rules of a store by the state of all its files ([`always_rows`]).
    always: HashMap<u64, Vec<AlwaysRow>>,
}

impl RulesFileCache {
    fn new(max_files: usize, max_bytes: usize) -> Self {
        Self {
            cache: ByteCache::new(max_files, max_bytes),
            always: HashMap::new(),
        }
    }
}

/// A live always-on rule: its id, when it was written, the project it is for (`*`: every one) and until when it holds.
type AlwaysRow = (String, Option<f64>, String, String);

/// The live always-on rules `project` reads, of every owner. The store's 2,900 files are read only where one of them moved.
fn always_rows(global_dir: &Path, project: Option<&str>, now: f64) -> Vec<AlwaysRow> {
    use fleetd_store::{store_jit, store_model};
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let roots = store_model::scoped_roots(global_dir, &BTreeMap::new(), project);
    let files = store_model::scoped_files(&roots);
    let mut state = DefaultHasher::new();
    for f in &files { (f.root_idx, &f.sig).hash(&mut state); }
    let (state, racy) = (state.finish(), store_jit::RACY_S);
    if let Some(rows) = rules_cache().lock().ok().and_then(|c| c.always.get(&state).cloned()) { return rows; }
    let read = store_model::rows_of_read_shared(global_dir, &roots, &files, racy, now);
    let rows: Vec<AlwaysRow> = read.rows.iter().filter(|e| e.load_class == "always" && e.status == "live")
        .map(|e| (e.id.clone(), rule_pin_ts(e), e.project_owner().to_owned(), e.valid_until.clone())).collect();
    if read.unread.is_empty() && !read.unverified && files.iter().all(|f| now - f.sig.changed_s() > racy) {
        if let Ok(mut c) = rules_cache().lock() {
            if c.always.len() >= ALWAYS_ROWS_MAX { c.always.clear(); }
            c.always.insert(state, rows.clone());
        }
    }
    rows
}

impl RulesFileCache {
    fn remove_path(&mut self, path: &Path) {
        self.cache.remove(path);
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
        Mutex::new(RulesFileCache::new(RULES_CACHE_MAX_FILES, RULES_CACHE_MAX_BYTES))
    })
}

fn evict_rules_path(path: &Path) {
    if let Some(lock) = RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).remove_path(path);
    }
    evict_transcript_path(path);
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

/// Drop what no later look counts: the turns before `floor`, which only moves on, and those before the tail window.
fn trim_rules_entry(entry: &mut CachedRulesFile, floor: f64) {
    entry.events.retain(|ev| ev.at <= 0.0 || ev.at >= floor);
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
            if let Some(entry) = guard.cache.peek(path) {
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
                if let Some(entry) = guard.cache.get(path) {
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
        let (mut new_events, trailing, new_offset) =
            parse_rules_chunk(&buf, seek_off, skip_first_partial, metrics);
        for ev in new_events.iter_mut().filter(|ev| ev.seat.is_some() && ev.seat.as_deref() == fallback_seat) { ev.seat = None; }
        let new_file_len = seek_off.saturating_add(buf.len() as u64);

        let mut guard = rules_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(eoff) = incremental {
            if let Some(entry) = guard.cache.peek(path) {
                if entry.dev == fdev && entry.ino == fino && entry.offset == eoff {
                    guard.cache.update_in_place(path, |entry| {
                        entry.events.extend(new_events);
                        entry.trailing = trailing;
                        entry.offset = new_offset;
                        entry.file_len = new_file_len;
                        entry.mtime = fmtime;
                        trim_rules_entry(entry, floor);
                        // Counted here: an entry that grew past the whole budget is gone after this call.
                        fold_rules_entry(entry, fallback_seat, floor, now, out, activity);
                        entry.approx_bytes(path)
                    });
                    return;
                }
                if entry.dev == fdev && entry.ino == fino && entry.file_len >= new_file_len {
                    if let Some(entry) = guard.cache.get(path) {
                        fold_rules_entry(entry, fallback_seat, floor, now, out, activity);
                    }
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
        };
        trim_rules_entry(&mut entry, floor);
        let bytes = entry.approx_bytes(path);
        fold_rules_entry(&entry, fallback_seat, floor, now, out, activity);
        guard.cache.insert(path.to_path_buf(), entry, bytes);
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
        let slice: &[u8] = whole_tail_lines(&raw, start > 0);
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
        let slice: &[u8] = whole_tail_lines(&raw, start > 0);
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
            None => match fleetd_seats::recipe::config_home(rec) {
                Some(home) => home.join("skills"),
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
    let seatkeeps_value = sources.settings.get(fleetd_infra::seatkeeps::KEY).ok();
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
            let mut by_id: BTreeMap<String, Option<f64>> = BTreeMap::new();
            for (id, ts, owner, until) in always_rows(&sources.global_dir, proj_key.as_deref(), now) {
                if owner != "*" && proj_key.as_ref() != Some(&owner) || fleetd_store::store_model::is_expired_until(&until, now) { continue; }
                by_id
                    .entry(id)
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
        let rules_off = seatkeeps_value.as_ref()
            .and_then(|v| fleetd_infra::seatkeeps::of_value(Some(v), Some(&seat)))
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
        if let Some(t) = last_at {
            obj.insert("last_turn_age".into(), json!(age_since(now, t)));
            obj.insert("last_seen_at".into(), json!(t));
        }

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

    /// danger: reached-people: read_seen_beats scans all 5000+ chat_dir entries on every /seats build even when chat_dir holds zero .seen.* files.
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

    /// The fault: `enrich_roster` fetches the whole seatkeeps setting inside the per-record loop
    /// (roster.rs:1686, inside the loop opened at :1641), so every build re-reads it for every seat.
    /// The once-per-build mechanism already exists for the sibling invariant settings (`vendor_words`
    /// and `code_mode_seats`, read before the loop at :1627-1637); seatkeeps was never hoisted onto it.
    ///
    /// Red on the fault: the current loop calls `settings.get(seatkeeps::KEY)` once per record, so with
    /// two seats a build makes two gets and the `== 1` assertion fails. Green on the cure: the setting is
    /// read once before the loop and applied per seat, so one build makes exactly one get. The dot verdicts
    /// (`n/a` only on the opted-out seat, reversing when the overrides swap) stay correct across both builds.
    ///
    /// The reviewer's scope names this DRAFT ONLY, not run; see the row comment. It is left uncommitted.
    #[test]
    fn enrich_roster_reads_seatkeeps_once_per_build() {
        let root = unique_tmp("seatkeeps-once");
        let global = root.join("global");
        let state = root.join("state");
        let chat = root.join("chat");
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&chat).unwrap();

        static SEATKEEPS_GETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static SEATKEEPS_BUILD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        struct CountingSeatkeeps;
        impl SeatSettings for CountingSeatkeeps {
            fn get(&self, key: &str) -> Result<Value, String> {
                if key == fleetd_infra::seatkeeps::KEY {
                    SEATKEEPS_GETS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let build = SEATKEEPS_BUILD.load(std::sync::atomic::Ordering::SeqCst);
                    if build == 0 {
                        Ok(json!(["s1=store", "s2=none"]))
                    } else {
                        Ok(json!(["s1=none", "s2=store"]))
                    }
                } else {
                    Err(format!("key {key} does not resolve"))
                }
            }
        }
        let gets = || SEATKEEPS_GETS.load(std::sync::atomic::Ordering::SeqCst);

        let sources = RosterSources {
            global_dir: global.clone(),
            chat_dir: chat.clone(),
            settings: Arc::new(CountingSeatkeeps),
            seat_health: None,
        };

        // Build one: s1 keeps "store" (rules stay on), s2 keeps "none" (rules off -> n/a).
        SEATKEEPS_GETS.store(0, std::sync::atomic::Ordering::SeqCst);
        let mut facts = Map::new();
        facts.insert(
            "records".into(),
            json!([
                {"seat": "s1", "state": "Working", "harness": "vendor-cli"},
                {"seat": "s2", "state": "Working", "harness": "vendor-cli"},
            ]),
        );
        let mut data = PageData::ready(Vec::new(), facts);
        enrich_roster(&mut data, &state, &sources, None, None);
        assert_eq!(
            gets(),
            1,
            "one /seats build must read inject.seat_keeps once, not once per seat (read {} times for 2 seats)",
            gets()
        );
        assert_eq!(data.facts["records"][0]["dots"]["rules"]["verdict"], json!("unknown"), "s1 keeps store, so its rules dot is not n/a");
        assert_eq!(data.facts["records"][1]["dots"]["rules"]["verdict"], json!("n/a"), "s2 keeps none, so its rules dot is n/a");

        // Build two: swap the overrides (s1 opts out, s2 keeps store); the dots reverse and the setting is read once again.
        SEATKEEPS_BUILD.store(1, std::sync::atomic::Ordering::SeqCst);
        SEATKEEPS_GETS.store(0, std::sync::atomic::Ordering::SeqCst);
        let mut facts2 = Map::new();
        facts2.insert(
            "records".into(),
            json!([
                {"seat": "s1", "state": "Working", "harness": "vendor-cli"},
                {"seat": "s2", "state": "Working", "harness": "vendor-cli"},
            ]),
        );
        let mut data2 = PageData::ready(Vec::new(), facts2);
        enrich_roster(&mut data2, &state, &sources, None, None);
        assert_eq!(gets(), 1, "the swapped build must also read inject.seat_keeps exactly once");
        assert_eq!(data2.facts["records"][0]["dots"]["rules"]["verdict"], json!("n/a"), "after the swap s1 opts out, so its rules dot is n/a");
        assert_eq!(data2.facts["records"][1]["dots"]["rules"]["verdict"], json!("unknown"), "after the swap s2 keeps store, so its rules dot is not n/a");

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
    fn rules_cache_zero_reread_at_rest_exact_delta_on_append() {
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
        assert_eq!(bad[0], json!(["stuck", "stuck", "bad", "looks stuck: agent health: sensor firing"]));
        let mut empty = row;
        empty["dots"]["health"]["reading"] = json!("its credit is empty: the vendor refuses each request");
        let doc = seat_check_doc(&page_data(json!([empty])), "alpha");
        assert_eq!(doc["bad"], json!([["credit", "credit", "bad", "its credit is empty: agent health: its credit is empty: the vendor refuses each request"]]));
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
        rows.retain(|r| r[0][0].as_str() == path.to_str());
        assert_eq!(rows.len(), 1, "the settled answer is kept");
        rows[0][1]["hit"]["found"] = json!(2);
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

        // Replacing the .zst invalidates immediately.
        let replacement = format!("{}\n", json!({"type": "system", "content": "MOVE rule-gamma: fresh"}));
        fs::write(&zst_path, stored_zst_blocks(replacement.as_bytes())).unwrap();
        let after = scan_transcript_rules(&zst_path, &["rule-alpha".into(), "rule-gamma".into()]).unwrap();
        assert_eq!((after.found, after.after_compaction), (1, false));
        let _ = fs::remove_dir_all(&root);
    }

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
    #[test]
    fn ask_dot_reads_the_asked_mark_and_a_link_still_refuses() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-ask-dot-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let marks = root.join("seat-mood");
        fs::create_dir_all(&marks).unwrap();
        let now = 1_798_200_000.0;
        let asked = marks.join("seat-a.asked");
        fs::write(&asked, json!({"asks": [now - 60.0, now - 30.0]}).to_string()).unwrap();
        let dot = ask_dot(&root, "Seat-A", Some(now - 120.0), false, now);
        assert_eq!(dot["verdict"], "partial");
        assert_eq!(dot["reading"], "asked 2 times, no answer");
        // A symlinked mark is refused exactly as read_no_follow refused it: the cell falls back to "not asked".
        std::os::unix::fs::symlink(&asked, marks.join("seat-b.asked")).unwrap();
        let dot = ask_dot(&root, "Seat-B", Some(now - 120.0), false, now);
        assert_eq!(dot["verdict"], "ok");
        assert_eq!(dot["reading"], "not asked since it last said");
        // Once settled, the mark's bytes come from the filecache: warm reads pay a stat, not a read.
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let _ = ask_dot(&root, "Seat-A", Some(now - 120.0), false, now);
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..8 {
            assert_eq!(ask_dot(&root, "Seat-A", Some(now - 120.0), false, now)["verdict"], "partial");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        assert!(warm_rchar < 8 * 1024, "8 warm ask_dot calls read {warm_rchar} B (expected < 8 KiB)");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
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

    // danger: reached-people: a build of the Agents page reads ~22 MiB of transcript per build because the rules cache
    // keys (path, ids_hash) is busted whenever a rule set changes, and the settled answer is kept per rule set, not per
    // file. Two builds over unchanged transcripts, sized so the parsed events pass 16 MiB: the second must read no
    // transcript bytes, the answer per file, whatever the rule set.
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_transcript_rules_two_builds_over_unchanged_transcripts_read_no_transcript_bytes_on_the_second() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-unchanged-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let talk = root.join("talk");
        fs::create_dir_all(&talk).unwrap();
        let path = talk.join("sess.jsonl");
        let pad = "x".repeat(4000);
        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"system","content":"PREMISE rule-a: keep clean"})).unwrap();
        for _ in 0..1300 {
            writeln!(f, "{}", json!({"type":"assistant","content":pad})).unwrap();
        }
        f.flush().unwrap();
        drop(f);
        let flen = fs::metadata(&path).unwrap().len();
        assert!(flen > 5 * 1024 * 1024, "the transcript must be large enough that a cold read shows");

        let expected = vec!["rule-a".to_owned(), "rule-b".to_owned()];
        // Let the file settle past the racy window so a settled stamp is kept and a hit is told from a fresh read.
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let m0 = fleetd_infra::proc::thread_read_mark();
        let cold = scan_transcript_rules(&path, &expected).unwrap();
        let cold_read = fleetd_infra::proc::thread_read_delta(m0).unwrap();
        assert_eq!(cold.found, 1);
        assert!(!cold.after_compaction);
        assert!(cold_read > flen / 2, "a cold build must read most of the file, read {cold_read} B of {flen} B");

        // A second build over the unchanged transcript: whatever the rule set, the answer is per file, not per rule set,
        // so the second build reads no transcript bytes.
        let m1 = fleetd_infra::proc::thread_read_mark();
        let warm = scan_transcript_rules(&path, &expected).unwrap();
        let warm_read = fleetd_infra::proc::thread_read_delta(m1).unwrap();
        assert_eq!(warm.found, 1, "the answer is the same");
        assert!(!warm.after_compaction);
        assert_eq!(warm_read, 0, "the second build over the unchanged transcript read {warm_read} B, expected 0");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_transcript_rules_over_a_live_unsettled_transcript_resumes_its_cursor_across_a_new_front() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-roster-live-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (talk, state) = (root.join("talk"), root.join("state"));
        fs::create_dir_all(&talk).unwrap();
        fs::create_dir_all(&state).unwrap();
        let path = talk.join("sess.jsonl");
        let pad = "x".repeat(4000);
        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "{}", json!({"type":"system","content":"PREMISE rule-a: keep clean"})).unwrap();
        for _ in 0..1300 {
            writeln!(f, "{}", json!({"type":"assistant","content":pad})).unwrap();
        }
        f.flush().unwrap();
        drop(f);
        let flen = fs::metadata(&path).unwrap().len();
        assert!(flen > 5 * 1024 * 1024, "the transcript must be large enough that a cold read shows");

        let expected = vec!["rule-a".to_owned(), "rule-b".to_owned()];
        // No settling clock here: the transcript is a live one, written a moment ago, so its settled stamp is None.
        assert!(crate::backing::settled_file_stamp(&path).is_none(), "the fixture must stand inside the racy window");

        let m0 = fleetd_infra::proc::thread_read_mark();
        let cold = scan_transcript_rules_kept(&path, &expected, Some(&state)).unwrap();
        let cold_read = fleetd_infra::proc::thread_read_delta(m0).unwrap();
        assert_eq!(cold.found, 1);
        assert!(cold_read > flen / 2, "a cold build must read most of the file, read {cold_read} B of {flen} B");

        // The seat writes a turn: the transcript moves, so it stands inside the racy window again. A new front
        // follows: the process's own caches go, and only the kept cursor can carry the append state across.
        let mut app = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(app, "{}", json!({"type":"assistant","content":"a turn written while the page is open"})).unwrap();
        drop(app);
        evict_rules_path(&path);
        let m1 = fleetd_infra::proc::thread_read_mark();
        let next = scan_transcript_rules_kept(&path, &expected, Some(&state)).unwrap();
        let next_read = fleetd_infra::proc::thread_read_delta(m1).unwrap();
        assert_eq!(next.found, 1, "the answer is the same");
        assert!(
            next_read < 64 * 1024,
            "a new front over a live transcript must read only the appended delta (< 64 KiB), read {next_read} B of {flen} B"
        );

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod team_role_tests {
    use super::*;

    #[test]
    fn a_lead_named_after_its_first_start_reads_as_lead() {
        let global = std::env::temp_dir().join(format!("fleet-team-role-{}", std::process::id()));
        std::fs::create_dir_all(&global).unwrap();
        let team = json!({"v": 2, "members": [{"seat": "app-claude", "family": "anthropic", "role": "lead"}]});
        for (file, project) in [("registry.json", json!({"path": global})), ("registry-authored.json", json!({"path": global, "team": team}))] {
            std::fs::write(global.join(file), json!({"version": 1, "projects": {"app": project}}).to_string()).unwrap();
        }
        let mut facts = serde_json::Map::new();
        facts.insert("records".into(), json!([{"seat": "app-claude", "project": "app", "role": "builder"}, {"seat": "other", "project": "app", "role": "builder"}, {"seat": "app-claude", "team_project": "app", "role": "builder"}]));
        let mut data = PageData::ready(Vec::new(), facts);
        enrich_team_roles(&mut data, &global);
        let role = |at: usize| data.facts["records"][at]["role"].as_str();
        // The third record names its project in team_project alone, as one a team lists does.
        assert_eq!((role(0), role(1), role(2)), (Some("lead"), Some("builder"), Some("lead")));
        let _ = std::fs::remove_dir_all(&global);
    }
}
