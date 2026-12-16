//! mood-ask's world-state reads and its ask mark (rules/mood_ask.ts; gen3 rust/crates/fleetd-rulehost/src/mood_facts.rs and
//! fleetd/hooks/rungs/mood_ask.py `mark_asked` at 53b388d0, fleetd/mood.py's seat-mood layout).
//!
//! The layout is gen3's, under `<global>/.state`: a seat's own check-in `seat-mood/<key>.json`, the history
//! `seat-mood.jsonl` (and its `.1` roll, read first), and the ask mark `seat-mood/<key>.asked`. `key` is the seat
//! lowercased when it is a seat token (`mood._SEAT`); Python casefolds, which differs only for a non-ASCII seat no token
//! admits either way.
//!
//! - `mood.checkin` (seat) answers `{now, state_dir, own, last}`: the own file as `{word, at}` when it holds an object,
//!   and the seat's last check-in row by append order as `{word, lane, at}` (`at` its `ts`, which must be spelled
//!   `YYYY-MM-DDTHH:MM:SSZ`, else its `at`); a row with a truthy `kind` is no check-in. What it cannot read as Python
//!   would is deferred (`{not_moved: "mood-ask.<checkin|history|ts>"}`), never guessed.
//! - `mood.asked` (seat) answers `{at}`, the mark's number or null.
//! - [`mark_asked`] is `mood_ask_mark`'s write once the answer has left: `{seat, at, asks, through}`, the last
//!   `KEEP_ASKS` asks, `json.dumps(indent=2)` and a newline, replaced whole.
//!
//! Every read goes through fleetd-infra's no-follow open (checks/failopen.go).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::heap::Reading;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::LiveFactContext;
use fleetd_infra::json::truthy;

/// One seat's check-in or ask mark, read whole.
const SEAT_FILE_MAX_BYTES: u64 = 1 << 20;
/// One history file (the live one or its `.1` roll), read whole.
const HISTORY_MAX_BYTES: u64 = 32 << 20;
/// `mood_ask.KEEP_ASKS`.
const KEEP_ASKS: usize = 8;
/// Bounded number of mood history files cached in memory (`seat-mood.jsonl` + `.1` per estate).
const MOOD_CACHE_CAP: usize = 8;
/// Tail overlap verified before trusting append-only growth on `seat-mood.jsonl`.
const MOOD_VERIFY_BYTES: usize = 4096;
/// Git racy-clean window (2 s).
const MOOD_RACY_NS: i64 = 2_000_000_000;
/// Max unparseable lines retained per file before falling back to a full scan.
const MAX_BAD_LINES: usize = 64;

type MoodStamp = (u64, u64, u64, i64, i64);
type SeatMoodFold = Result<(Value, Value), (usize, &'static str)>;

#[derive(Clone)]
struct MoodFileEntry {
    stamp: MoodStamp,
    settled: bool,
    offset: u64,
    tail_bytes: Vec<u8>,
    line_count: usize,
    per_seat: HashMap<String, SeatMoodFold>,
    bad_lines: Vec<(usize, String)>,
    bad_overflow: bool,
}

impl MoodFileEntry {
    fn fold_bytes(&mut self, data: &[u8]) {
        let mut consumed = 0usize;
        for raw in data.split_inclusive(|b| *b == b'\n') {
            if !raw.ends_with(b"\n") {
                break;
            }
            consumed += raw.len();
            self.line_count += 1;
            let line_no = self.line_count;
            let Ok(text) = std::str::from_utf8(raw) else { continue };
            let row = match fleetd_infra::json::decode::<Value>(text.trim_end().as_bytes()) {
                Ok(row) => row,
                Err(_) => {
                    if self.bad_lines.len() < MAX_BAD_LINES {
                        self.bad_lines.push((line_no, text.to_ascii_lowercase()));
                    } else {
                        self.bad_overflow = true;
                    }
                    continue;
                }
            };
            let Some(map) = row.as_object() else { continue };
            if map.get("kind").is_some_and(truthy) {
                continue;
            }
            let Some(seat_lc) = map.get("seat").and_then(Value::as_str).map(str::to_lowercase) else {
                continue;
            };
            if matches!(self.per_seat.get(&seat_lc), Some(Err(_))) {
                continue;
            }
            let at = match map.get("ts") {
                Some(Value::String(s)) => match UtcTimestamp::parse_utc_seconds(s) {
                    Some(t) => json!(t.as_unix_f64() as i64),
                    None => {
                        self.per_seat.insert(seat_lc, Err((line_no, "ts")));
                        continue;
                    }
                },
                _ => match map.get("at") {
                    Some(at @ Value::Number(_)) => at.clone(),
                    _ => continue,
                },
            };
            self.per_seat.insert(seat_lc, Ok((row, at)));
        }
        if consumed > 0 {
            self.offset += consumed as u64;
            let keep = &data[..consumed];
            if keep.len() >= MOOD_VERIFY_BYTES {
                self.tail_bytes = keep[keep.len() - MOOD_VERIFY_BYTES..].to_vec();
            } else {
                let mut merged = self.tail_bytes.clone();
                merged.extend_from_slice(keep);
                if merged.len() > MOOD_VERIFY_BYTES {
                    let drop_n = merged.len() - MOOD_VERIFY_BYTES;
                    merged.drain(..drop_n);
                }
                self.tail_bytes = merged;
            }
        }
    }

    fn query(&self, key: &str, last: &mut Option<(Value, Value)>) -> Result<(), &'static str> {
        let needle = format!("\"{key}\"");
        let bad_line = self.bad_lines.iter().find(|(_, line)| line.contains(&needle)).map(|(no, _)| *no);
        match self.per_seat.get(key) {
            Some(Err((ts_no, why))) => {
                if bad_line.is_some_and(|b_no| b_no < *ts_no) {
                    return Err("history");
                }
                return Err(why);
            }
            Some(Ok((row, at))) => {
                if bad_line.is_some() {
                    return Err("history");
                }
                *last = Some((row.clone(), at.clone()));
            }
            None => {
                if bad_line.is_some() {
                    return Err("history");
                }
            }
        }
        Ok(())
    }

    fn approx_bytes(&self) -> u64 {
        let seats_b: u64 = self.per_seat.keys().map(|k| k.capacity() as u64 + 256).sum();
        let bad_b: u64 = self.bad_lines.iter().map(|(_, s)| s.capacity() as u64 + 32).sum();
        128 + self.tail_bytes.capacity() as u64 + seats_b + bad_b
    }
}

#[derive(Default)]
struct MoodHistoryCache {
    tick: u64,
    entries: HashMap<PathBuf, (u64, Arc<MoodFileEntry>)>,
}

impl MoodHistoryCache {
    fn get(&self, path: &Path) -> Option<Arc<MoodFileEntry>> {
        self.entries.get(path).map(|(_, e)| Arc::clone(e))
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    fn put(&mut self, path: PathBuf, entry: Arc<MoodFileEntry>) {
        if !self.entries.contains_key(&path) && self.entries.len() >= MOOD_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(path, (self.tick, entry));
    }
}

static MOOD_HISTORY_CACHE: OnceLock<Mutex<MoodHistoryCache>> = OnceLock::new();

fn mood_history_cache() -> &'static Mutex<MoodHistoryCache> {
    MOOD_HISTORY_CACHE.get_or_init(Default::default)
}

/// Process-wide heap census reading for cached `seat-mood.jsonl*` folds.
pub(crate) fn census() -> Vec<Reading> {
    let Some(c) = MOOD_HISTORY_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "hooks.facts.mood_history",
        "facts/mood.rs:MOOD_HISTORY_CACHE",
        "seat-mood.jsonl* files",
    )
    .bound(MOOD_CACHE_CAP)
    .read(c, |r, held| {
        let bytes: u64 = held.entries.iter().map(|(p, (_, e))| p.as_os_str().len() as u64 + e.approx_bytes()).sum();
        r.entries(held.entries.len()).bytes(bytes).estimate()
    })]
}

fn meta_stamp_and_settled(meta: &fs::Metadata) -> (MoodStamp, bool) {
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let now_ns = fleetd_infra::time::unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(MOOD_RACY_NS));
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns), settled)
}

/// `mood._file`'s key: the seat lowercased when it is a seat token (`_SEAT`).
fn seat_key(seat: &str) -> Option<String> {
    let key = seat.to_lowercase();
    let b = key.as_bytes();
    let ok = !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c));
    ok.then_some(key)
}

fn mood_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("seat-mood")
}

/// `pk.read_json(path, None)`: `Ok(None)` for no file, no regular file or no JSON; `Err` past its bound, or for a text
/// that may be Python's JSON and is not this parser's (NaN, Infinity).
fn seat_file(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = match read_no_follow(path, SEAT_FILE_MAX_BYTES, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(()),
        Err(_) => return Ok(None),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(None) };
    match fleetd_infra::json::decode::<Value>(text.as_bytes()) {
        Ok(v) => Ok(Some(v)),
        Err(_) if text.contains("NaN") || text.contains("Infinity") => Err(()),
        Err(_) => Ok(None),
    }
}

/// Uncached full-file fallback for `last_rows` (used on symlink error paths or corrupt-line overflow).
fn last_rows_uncached(path: &Path, key: &str, last: &mut Option<(Value, Value)>) -> Result<(), &'static str> {
    let bytes = match read_no_follow(path, HISTORY_MAX_BYTES, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput) => {
            return Err("history")
        }
        Err(_) => return Ok(()),
    };
    let needle = format!("\"{key}\"");
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        if !raw.ends_with(b"\n") {
            continue;
        }
        let Ok(text) = std::str::from_utf8(raw) else { continue };
        let row = match fleetd_infra::json::decode::<Value>(text.trim_end().as_bytes()) {
            Ok(row) => row,
            Err(_) if text.to_ascii_lowercase().contains(&needle) => return Err("history"),
            Err(_) => continue,
        };
        let Some(map) = row.as_object() else { continue };
        if map.get("kind").is_some_and(truthy) {
            continue;
        }
        if map.get("seat").and_then(Value::as_str).map(str::to_lowercase).as_deref() != Some(key) {
            continue;
        }
        let at = match map.get("ts") {
            Some(Value::String(s)) => match UtcTimestamp::parse_utc_seconds(s) {
                Some(t) => json!(t.as_unix_f64() as i64),
                None => return Err("ts"),
            },
            _ => match map.get("at") {
                Some(at @ Value::Number(_)) => at.clone(),
                _ => continue,
            },
        };
        *last = Some((row.clone(), at));
    }
    Ok(())
}

/// `mood._last_rows(path)` folded into `last`: each whole line that is a check-in row of the key's, with its time.
/// Uses [`MOOD_HISTORY_CACHE`] for 0-byte steady-state hits and overlap-verified incremental append reads.
fn last_rows(path: &Path, key: &str, last: &mut Option<(Value, Value)>) -> Result<(), &'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut c) = mood_history_cache().lock() {
                c.remove(path);
            }
            return Ok(());
        }
        Err(_) => return last_rows_uncached(path, key, last),
    };
    if !meta.file_type().is_file() {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.remove(path);
        }
        return last_rows_uncached(path, key, last);
    }
    if meta.len() > HISTORY_MAX_BYTES {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.remove(path);
        }
        return Err("history");
    }
    let (stamp, settled) = meta_stamp_and_settled(&meta);
    let cached = mood_history_cache().lock().ok().and_then(|c| c.get(path));
    if let Some(ref entry) = cached {
        if entry.stamp == stamp && entry.settled && settled && !entry.bad_overflow {
            return entry.query(key, last);
        }
        if entry.stamp.0 == stamp.0
            && entry.stamp.1 == stamp.1
            && stamp.2 > entry.offset
            && !entry.bad_overflow
            && !entry.tail_bytes.is_empty()
        {
            let mut opts = OpenOptions::new();
            opts.read(true);
            // fail-open-allow: incremental append fast path only; any failure falls through to read_no_follow which enforces symlink/size refusal
            if let Ok(mut fh) = open_no_follow(path, &mut opts, false) {
                if let Ok(fm) = fh.metadata() {
                    if fm.is_file() && fm.dev() == stamp.0 && fm.ino() == stamp.1 && fm.len() <= HISTORY_MAX_BYTES && fm.len() > entry.offset {
                        let verify_len = entry.tail_bytes.len();
                        let verify_start = entry.offset.saturating_sub(verify_len as u64);
                        let mut verify_buf = vec![0u8; verify_len];
                        if fh.seek(SeekFrom::Start(verify_start)).is_ok() && fh.read_exact(&mut verify_buf).is_ok() && verify_buf == entry.tail_bytes {
                            let mut appended = Vec::new();
                            let to_read = fm.len() - entry.offset;
                            if fh.by_ref().take(to_read).read_to_end(&mut appended).is_ok() {
                                let (new_stamp, new_settled) = meta_stamp_and_settled(&fm);
                                let mut updated = (**entry).clone();
                                updated.fold_bytes(&appended);
                                updated.stamp = new_stamp;
                                updated.settled = new_settled;
                                if !updated.bad_overflow {
                                    let arc = Arc::new(updated);
                                    if let Ok(mut c) = mood_history_cache().lock() {
                                        c.put(path.to_path_buf(), Arc::clone(&arc));
                                    }
                                    return arc.query(key, last);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let (bytes, _) = match read_no_follow(path, HISTORY_MAX_BYTES, false) {
        Ok(pair) => pair,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut c) = mood_history_cache().lock() {
                c.remove(path);
            }
            return Ok(());
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput) => {
            return Err("history")
        }
        Err(_) => return Ok(()),
    };
    let post = fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| meta_stamp_and_settled(&m));
    let (post_stamp, post_settled) = post.unwrap_or((stamp, false));
    let mut entry = MoodFileEntry {
        stamp: post_stamp,
        settled: post_settled && post_stamp == stamp,
        offset: 0,
        tail_bytes: Vec::new(),
        line_count: 0,
        per_seat: HashMap::new(),
        bad_lines: Vec::new(),
        bad_overflow: false,
    };
    entry.fold_bytes(&bytes);
    if entry.bad_overflow {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.remove(path);
        }
        return last_rows_uncached(path, key, last);
    }
    let arc = Arc::new(entry);
    if post_stamp == stamp {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.put(path.to_path_buf(), Arc::clone(&arc));
        }
    }
    arc.query(key, last)
}

fn defer(why: &str) -> Value {
    json!({ "not_moved": format!("mood-ask.{why}") })
}

fn field(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

/// `mood.checkin`: `{now, state_dir, own, last}` for the seat, or a deferral.
pub fn read_checkin(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().ok_or("mood.checkin takes the seat, a string")?;
    let dir = ctx.global_dir.join(".state");
    let (mut own, mut last) = (Value::Null, Value::Null);
    if let Some(key) = seat_key(seat) {
        match seat_file(&mood_dir(&dir).join(format!("{key}.json"))) {
            Ok(Some(Value::Object(map))) => own = json!({ "word": field(&map, "word"), "at": field(&map, "at") }),
            Ok(_) => {}
            Err(()) => return Ok(defer("checkin")),
        }
        let mut found = None;
        for path in [dir.join("seat-mood.jsonl.1"), dir.join("seat-mood.jsonl")] {
            if let Err(why) = last_rows(&path, &key, &mut found) {
                return Ok(defer(why));
            }
        }
        if let Some((row, at)) = found {
            let map = row.as_object().cloned().unwrap_or_default();
            last = json!({ "word": field(&map, "word"), "lane": field(&map, "lane"), "at": at });
        }
    }
    Ok(json!({ "now": ctx.now_epoch, "state_dir": dir.to_str(), "own": own, "last": last }))
}

fn asked_path(state_dir: &Path, seat: &str) -> Option<PathBuf> {
    seat_key(seat).map(|key| mood_dir(state_dir).join(format!("{key}.asked")))
}

/// `mood.asked`: `{at}`, the ask mark's time or null.
pub fn read_asked(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().ok_or("mood.asked takes the seat, a string")?;
    let at = asked_path(&ctx.global_dir.join(".state"), seat)
        .and_then(|path| seat_file(&path).ok().flatten())
        .and_then(|doc| doc.get("at").filter(|v| v.is_number()).cloned());
    Ok(json!({ "at": at }))
}

/// `mood_ask.mark_asked(state_dir, seat, now)`: the seat's ask mark, its earlier asks kept (the last `KEEP_ASKS`) and
/// its `through` carried. Err names why nothing was written.
pub(crate) fn mark_asked(state_dir: &Path, seat: &str, now: &Value) -> Result<(), String> {
    let path = asked_path(state_dir, seat).ok_or_else(|| format!("mood_ask_mark: {seat:?} is no seat token"))?;
    if !now.is_number() {
        return Err("mood_ask_mark: now is no number".into());
    }
    let old = seat_file(&path).ok().flatten().filter(Value::is_object);
    let num = |v: &Value| v.is_number().then(|| PyJson::from(v));
    let mut asks: Vec<PyJson> = old
        .as_ref()
        .and_then(|d| d.get("asks"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(num).collect())
        .unwrap_or_default();
    asks.push(PyJson::from(now));
    let over = asks.len().saturating_sub(KEEP_ASKS);
    asks.drain(..over);
    let through = old.as_ref().and_then(|d| d.get("through")).and_then(num).unwrap_or(PyJson::Null);
    let doc = PyJson::obj([
        ("seat", PyJson::str(seat)),
        ("at", PyJson::from(now)),
        ("asks", PyJson::Array(asks)),
        ("through", through),
    ]);
    let text = pyjson::dumps_indented(&doc, 2) + "\n";
    std::fs::create_dir_all(mood_dir(state_dir)).map_err(|e| e.to_string())?;
    replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| e.to_string())
}

#[derive(Default)]
struct SeatMood {
    refusals: VecDeque<(f64, String)>,
    mood: Option<String>,
    seen: VecDeque<String>,
}

fn guard_of_refusal(text: &str) -> String {
    let mut rest = text;
    while let Some(i) = rest.find("[fleet ") {
        let after = &rest[i + 7..];
        let n = after.bytes().take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-').count();
        if n > 0 && after.as_bytes().get(n) == Some(&b']') { return after[..n].to_string(); }
        rest = after;
    }
    "unnamed".to_string()
}

fn mood_words(settings: &BTreeMap<String, Value>, key: &str) -> BTreeMap<String, i64> {
    let mut got = BTreeMap::new();
    let arr = settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_array);
    for w in arr.into_iter().flatten().filter_map(Value::as_str) {
        if let Some((k, v)) = w.split_once('=') {
            if let Ok(n) = v.trim().parse::<i64>() { got.insert(k.trim().to_string(), n); }
        }
    }
    got
}

fn mood_i64(settings: &BTreeMap<String, Value>, key: &str, default: i64) -> i64 {
    settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_i64).unwrap_or(default)
}

fn measure_mood(settings: &BTreeMap<String, Value>, refusals: &[(f64, String)], now: f64) -> (&'static str, i64, String, &'static str) {
    let pts_w = mood_words(settings, "mood.measured_points");
    let (each, repeat, cap) = (*pts_w.get("refusal").unwrap_or(&6), *pts_w.get("repeat").unwrap_or(&10), *pts_w.get("cap").unwrap_or(&50));
    let mut by: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (at, g) in refusals { by.entry(g.as_str()).or_default().push(*at); }
    let (score, why) = if by.is_empty() { (0, None) } else {
        let pts: i64 = by.values().map(|v| each + repeat * (v.len() as i64 - 1)).sum();
        let (top_g, top_ats) = by.iter().min_by_key(|(g, v)| (-(v.len() as isize), *g)).unwrap();
        let mins = |t: f64| ((now - t) / 60.0).ceil().max(1.0) as i64;
        let total = refusals.len();
        let w = if top_ats.len() == total {
            let earliest = top_ats.iter().copied().fold(f64::INFINITY, f64::min);
            format!("{total} refusal{} by {top_g} in {} min", if total == 1 { "" } else { "s" }, mins(earliest))
        } else {
            let earliest = refusals.iter().map(|(t, _)| *t).fold(f64::INFINITY, f64::min);
            format!("{total} refusals in {} min, {} by {top_g}", mins(earliest), top_ats.len())
        };
        (pts.min(cap), Some(w))
    };
    let lp = mood_words(settings, "mood.measured_loop");
    let (loop_at, gap) = (*lp.get("at").unwrap_or(&4), *lp.get("gap_s").unwrap_or(&120) as f64);
    let (mut run, mut guard, mut last): (i64, Option<&str>, Option<f64>) = (0, None, None);
    for (when, g) in refusals {
        if guard == Some(g.as_str()) && last.is_some_and(|l| when - l <= gap) { run += 1; } else { run = 1; guard = Some(g.as_str()); }
        last = Some(*when);
    }
    if run >= loop_at {
        return ("stuck", score, format!("{run} refusals in a row by {}", guard.unwrap_or("")), "loop:refusal");
    }
    let state = if score >= mood_i64(settings, "mood.measured_stuck_at", 60) { "stuck" }
        else if score >= mood_i64(settings, "mood.measured_grind_at", 25) { "grinding" } else { "flowing" };
    (state, score, why.clone().unwrap_or_else(|| "no refusal in the window".into()), if why.is_some() { "refusals" } else { "none" })
}

/// Maximum distinct `(global_dir, seat)` entries kept in `MOODS`.
const MOODS_MAX_SEATS: usize = 512;
/// Maximum refusals retained per seat inside the rolling window.
const MOODS_MAX_REFUSALS: usize = 512;

static MOODS: OnceLock<Mutex<HashMap<(PathBuf, String), SeatMood>>> = OnceLock::new();

fn mood_entry_bytes(key: &(PathBuf, String), rec: &SeatMood) -> usize {
    key.0.as_os_str().len()
        + key.1.capacity()
        + rec.refusals.capacity() * std::mem::size_of::<(f64, String)>()
        + rec.refusals.iter().map(|(_, g)| g.capacity()).sum::<usize>()
        + rec.mood.as_ref().map_or(0, String::capacity)
        + rec.seen.capacity() * std::mem::size_of::<String>()
        + rec.seen.iter().map(String::capacity).sum::<usize>()
}

fn cache_census_locked(map: &HashMap<(PathBuf, String), SeatMood>) -> Value {
    let bytes: usize = map.capacity() * std::mem::size_of::<((PathBuf, String), SeatMood)>()
        + map.iter().map(|(k, v)| mood_entry_bytes(k, v)).sum::<usize>();
    json!({
        "entries": map.len(),
        "bytes": bytes as u64,
        "bound": MOODS_MAX_SEATS,
        "bound_refusals": MOODS_MAX_REFUSALS,
        "skipped": false,
    })
}

fn cache_census_of(lock: &Mutex<HashMap<(PathBuf, String), SeatMood>>) -> Value {
    match lock.try_lock() {
        Ok(map) => cache_census_locked(&map),
        Err(std::sync::TryLockError::Poisoned(p)) => cache_census_locked(&p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => {
            json!({"entries": 0, "bytes": 0, "bound": MOODS_MAX_SEATS, "bound_refusals": MOODS_MAX_REFUSALS, "skipped": true})
        }
    }
}

/// Non-blocking heap census of `hooks.mood.seats`.
pub(crate) fn cache_census() -> Value {
    let Some(lock) = MOODS.get() else {
        return json!({"entries": 0, "bytes": 0, "bound": MOODS_MAX_SEATS, "bound_refusals": MOODS_MAX_REFUSALS, "skipped": false});
    };
    cache_census_of(lock)
}

/// Non-blocking `Reading` for `hooks.mood.seats` (`MOODS`), for `HooksDuty::census()`.
pub(crate) fn seats_census_reading() -> Reading {
    let base = Reading::new("hooks.mood.seats", "facts/mood.rs:MOODS", "MOODS_MAX_SEATS")
        .bound(MOODS_MAX_SEATS);
    let Some(lock) = MOODS.get() else {
        return base.entries(0).bytes(0);
    };
    base.read(lock, |r, map| {
        let bytes: usize = map.capacity() * std::mem::size_of::<((PathBuf, String), SeatMood)>()
            + map.iter().map(|(k, v)| mood_entry_bytes(k, v)).sum::<usize>();
        r.entries(map.len()).bytes(bytes as u64)
    })
}

/// `SeatLive.note`'s measured-mood half (gen3 `seatlive.py:_write_mood` / `settle_batch2_wired.rs:policy_seatlive_note`):
/// writes `<global>/.state/seat-mood/<seat>.measured` on `Stop` or state transitions, and forgets the seat on `SessionEnd`.
pub(crate) fn note_measured_mood(
    global_dir: &Path, settings: &BTreeMap<String, Value>, seat: &str, event: &str, refused: Option<&str>, call_id: &str, at: f64,
) {
    let Some(key) = seat_key(seat) else { return };
    let map_key = (global_dir.to_path_buf(), seat.to_string());
    let pending_write = {
        let mut moods = MOODS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner());
        if event == "SessionEnd" { moods.remove(&map_key); return; }
        if !moods.contains_key(&map_key) && moods.len() >= MOODS_MAX_SEATS {
            moods.retain(|_, v| !v.refusals.is_empty());
            if moods.len() >= MOODS_MAX_SEATS {
                moods.clear();
            }
        }
        let rec = moods.entry(map_key.clone()).or_default();
        if !rec.seen.iter().any(|k| k == call_id) {
            rec.seen.push_back(call_id.to_string());
            if rec.seen.len() > 256 { rec.seen.pop_front(); }
            if let Some(r) = refused.filter(|_| matches!(event, "PreToolUse" | "Stop")) {
                rec.refusals.push_back((at, guard_of_refusal(r)));
                while rec.refusals.len() > MOODS_MAX_REFUSALS {
                    rec.refusals.pop_front();
                }
            }
        }
        if event != "Stop" && refused.is_none() { return; }
        let window = mood_i64(settings, "mood.measured_window_s", 3600) as f64;
        while rec.refusals.front().is_some_and(|(t, _)| *t < at - window) { rec.refusals.pop_front(); }
        let refusals: Vec<(f64, String)> = rec.refusals.iter().cloned().collect();
        let (state, score, reason, cause) = measure_mood(settings, &refusals, at);
        if event == "Stop" || rec.mood.as_deref() != Some(state) {
            let doc = PyJson::obj([
                ("state", PyJson::str(state)), ("score", PyJson::int(score)), ("reason", PyJson::Str(reason)),
                ("cause", PyJson::str(cause)), ("seat", PyJson::str(seat)), ("at", PyJson::Float(at)), ("by", PyJson::str("fleetd")),
            ]);
            let path = mood_dir(&global_dir.join(".state")).join(format!("{key}.measured"));
            let text = pyjson::dumps_indented(&doc, 2) + "\n";
            Some((path, text, state))
        } else {
            None
        }
    };
    if let Some((path, text, state)) = pending_write {
        if crate::settle::atomic_write_no_sync(&path, text.as_bytes(), 0o644).is_ok() {
            let mut moods = MOODS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = moods.get_mut(&map_key) {
                rec.mood = Some(state.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-mood-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// gen3's oracle, fab job_d39d19e1663f69a3779d8f7a: mood_ask.mark_asked twice, the second over a planted mark.
    #[test]
    fn the_mark_is_gen3s_bytes() {
        let dir = tmp("mark");
        mark_asked(&dir, "Peer-Seat", &json!(1764800000.25)).unwrap();
        let path = dir.join("seat-mood/peer-seat.asked");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"seat\": \"Peer-Seat\",\n  \"at\": 1764800000.25,\n  \"asks\": [\n    1764800000.25\n  ],\n  \"through\": null\n}\n"
        );
        std::fs::write(&path, r#"{"seat": "Peer-Seat", "at": 5, "asks": [1, true, "x", 2.5, 10, 11, 12, 13, 14, 15, 16], "through": 7}"#)
            .unwrap();
        mark_asked(&dir, "Peer-Seat", &json!(1764800100)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"seat\": \"Peer-Seat\",\n  \"at\": 1764800100,\n  \"asks\": [\n    10,\n    11,\n    12,\n    13,\n    14,\n    15,\n    16,\n    1764800100\n  ],\n  \"through\": 7\n}\n"
        );
        assert!(mark_asked(&dir, "no/seat", &json!(1)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_history_row_is_the_seats_last_check_in_by_append_order() {
        let dir = tmp("rows");
        let state = dir.join(".state");
        std::fs::create_dir_all(state.join("seat-mood")).unwrap();
        std::fs::write(state.join("seat-mood/seat-a.json"), r#"{"seat":"seat-a","word":"steady","at":50}"#).unwrap();
        std::fs::write(state.join("seat-mood.jsonl.1"), "{\"seat\":\"Seat-A\",\"word\":\"old\",\"ts\":\"1970-01-01T00:00:10Z\"}\n").unwrap();
        std::fs::write(
            state.join("seat-mood.jsonl"),
            concat!(
                "{\"seat\":\"seat-a\",\"word\":\"busy\",\"lane\":\"lane/x\",\"ts\":\"1970-01-01T00:01:00Z\"}\n",
                "{\"seat\":\"seat-a\",\"kind\":\"kudos\",\"ts\":\"1970-01-01T00:02:00Z\"}\n",
                "{\"seat\":\"seat-b\",\"word\":\"other\",\"at\":90}\n",
            ),
        )
        .unwrap();
        let payload = serde_json::Map::new();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::UserPromptSubmit, &payload, None);
        let mut ctx = LiveFactContext::new(dir.clone(), dir.clone(), scalars, payload, Default::default(),
            std::collections::BTreeMap::new(), super::super::FactCaps::default(), None);
        ctx.now_epoch = 100.0;
        let got = read_checkin(&ctx, &json!("Seat-A")).unwrap();
        assert_eq!(got["own"], json!({"word": "steady", "at": 50}));
        assert_eq!(got["last"], json!({"word": "busy", "lane": "lane/x", "at": 60}));
        std::fs::write(state.join("seat-mood.jsonl"), "{\"seat\":\"seat-a\",\"word\":\"x\",\"ts\":\"1970-01-01 00:01:00\"}\n").unwrap();
        assert_eq!(read_checkin(&ctx, &json!("seat-a")).unwrap(), json!({"not_moved": "mood-ask.ts"}));
        assert_eq!(read_asked(&ctx, &json!("seat-a")).unwrap(), json!({"at": null}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moods_cache_enforces_seat_and_refusal_caps_and_reports_exact_bytes() {
        let dir = tmp("mood-caps");
        let settings = BTreeMap::new();
        for i in 0..(MOODS_MAX_SEATS + 40) {
            note_measured_mood(
                &dir,
                &settings,
                &format!("seat-cap-{i}"),
                "PreToolUse",
                Some("[fleet test-guard] refused"),
                &format!("call-{i}"),
                1_700_000_000.0 + i as f64,
            );
        }
        let census = cache_census_locked(&MOODS.get().unwrap().lock().unwrap_or_else(|e| e.into_inner()));
        assert_eq!(census["skipped"], json!(false), "{census}");
        let entries = census["entries"].as_u64().unwrap() as usize;
        assert!(entries > 0 && entries <= MOODS_MAX_SEATS, "{census}");
        assert!(census["bytes"].as_u64().unwrap() > 0, "{census}");
        assert_eq!(census["bound"].as_u64(), Some(MOODS_MAX_SEATS as u64));

        for j in 0..(MOODS_MAX_REFUSALS + 50) {
            note_measured_mood(
                &dir,
                &settings,
                "seat-refusal-flood",
                "PreToolUse",
                Some("[fleet flood-guard] refused"),
                &format!("flood-{j}"),
                1_700_000_000.0 + j as f64 * 0.1,
            );
        }
        let locked = MOODS.get().unwrap().lock().unwrap();
        let rec = locked.get(&(dir.clone(), "seat-refusal-flood".to_string())).unwrap();
        assert!(rec.refusals.len() <= MOODS_MAX_REFUSALS, "refusals={}", rec.refusals.len());
        drop(locked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moods_cache_census_reports_skipped_when_lock_is_held() {
        let mut map = HashMap::new();
        map.insert((PathBuf::from("/tmp/mood-lock"), "seat-a".to_string()), SeatMood::default());
        let local = Mutex::new(map);

        let unlocked = cache_census_of(&local);
        assert_eq!(unlocked["skipped"], json!(false), "{unlocked}");
        assert_eq!(unlocked["entries"], json!(1), "{unlocked}");
        assert!(unlocked["bytes"].as_u64().unwrap() > 0, "{unlocked}");

        let _guard = local.lock().unwrap();
        let skipped = cache_census_of(&local);
        assert_eq!(skipped["skipped"], json!(true), "{skipped}");
        assert_eq!(skipped["entries"], json!(0), "{skipped}");
        assert_eq!(skipped["bytes"], json!(0), "{skipped}");
        assert_eq!(skipped["bound"].as_u64(), Some(MOODS_MAX_SEATS as u64));
    }
}
