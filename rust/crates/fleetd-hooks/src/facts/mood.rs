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

use fleetd_infra::checkpoint::{load_tail_proven, SaveCadence};
use fleetd_infra::filecache::{meta_stamp, FileStamp, StatCache};
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::LiveFactContext;
use fleetd_infra::json::truthy;

/// One seat's check-in or ask mark, read whole.
const SEAT_FILE_MAX_BYTES: u64 = 1 << 20;
/// `mood_ask.KEEP_ASKS`.
const KEEP_ASKS: usize = 8;
/// Bounded number of mood history files cached in memory (`seat-mood.jsonl` + `.1` per estate).
const MOOD_CACHE_CAP: usize = 64;
/// Tail overlap verified before trusting append-only growth on `seat-mood.jsonl`.
const MOOD_VERIFY_BYTES: usize = 4096;
/// Max unparseable lines retained per file before falling back to a full scan.
const MAX_BAD_LINES: usize = 64;

type SeatMoodFold = Result<(Value, Value), (usize, &'static str)>;

/// History bytes this process read from `seat-mood.jsonl*` files (the fold's whole-reads, append tails and overlap
/// proofs): the meter the post-swap read burst is counted against.
#[cfg(not(test))]
static HISTORY_BYTES_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// The fold is synchronous, so a test thread measures only its own reads.
#[cfg(test)]
thread_local! {
    static HISTORY_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_history_bytes(n: u64) {
    #[cfg(not(test))]
    HISTORY_BYTES_READ.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    HISTORY_BYTES_READ.set(HISTORY_BYTES_READ.get().wrapping_add(n));
}

#[derive(Clone)]
struct MoodFileEntry {
    stamp: FileStamp,
    settled: bool,
    offset: u64,
    tail_bytes: Vec<u8>,
    line_count: usize,
    per_seat: HashMap<String, SeatMoodFold>,
    bad_lines: Vec<(usize, String)>,
    bad_overflow: bool,
}

impl MoodFileEntry {
    fn fold_line(&mut self, raw: &[u8]) {
        self.line_count += 1;
        let line_no = self.line_count;
        self.offset = self.offset.saturating_add(raw.len() as u64);
        if raw.len() >= MOOD_VERIFY_BYTES {
            self.tail_bytes = raw[raw.len() - MOOD_VERIFY_BYTES..].to_vec();
        } else {
            self.tail_bytes.extend_from_slice(raw);
            if self.tail_bytes.len() > MOOD_VERIFY_BYTES {
                let drop_n = self.tail_bytes.len() - MOOD_VERIFY_BYTES;
                self.tail_bytes.drain(..drop_n);
            }
        }
        let Ok(text) = std::str::from_utf8(raw) else { return };
        let row = match fleetd_infra::json::decode::<Value>(text.trim_end().as_bytes()) {
            Ok(row) => row,
            Err(_) => {
                if self.bad_lines.len() < MAX_BAD_LINES {
                    self.bad_lines.push((line_no, text.to_ascii_lowercase()));
                } else {
                    self.bad_overflow = true;
                }
                return;
            }
        };
        let Some(map) = row.as_object() else { return };
        if map.get("kind").is_some_and(truthy) {
            return;
        }
        let Some(seat_lc) = map.get("seat").and_then(Value::as_str).map(str::to_lowercase) else {
            return;
        };
        if matches!(self.per_seat.get(&seat_lc), Some(Err(_))) {
            return;
        }
        let at = match map.get("ts") {
            Some(Value::String(s)) => match UtcTimestamp::parse_utc_seconds(s) {
                Some(t) => json!(t.as_unix_f64() as i64),
                None => {
                    self.per_seat.insert(seat_lc, Err((line_no, "ts")));
                    return;
                }
            },
            _ => match map.get("at") {
                Some(at @ Value::Number(_)) => at.clone(),
                _ => return,
            },
        };
        self.per_seat.insert(seat_lc, Ok((row, at)));
    }

    fn fold_stream(&mut self, file: &fs::File, from: u64) -> std::io::Result<u64> {
        let mut reader = file;
        reader.seek(SeekFrom::Start(from))?;
        let mut total = 0u64;
        let mut saw_over_long = false;
        fleetd_infra::lines::Lines::new(reader, from).for_each(|line| {
            total = total.saturating_add(line.len);
            if !line.terminated {
                return;
            }
            if line.over_long {
                self.line_count += 1;
                self.offset = line.at.saturating_add(line.len);
                saw_over_long = true;
                return;
            }
            self.fold_line(line.raw());
        })?;
        if saw_over_long && self.offset > 0 {
            let keep = self.offset.min(MOOD_VERIFY_BYTES as u64);
            if let Ok(tail) = fleetd_infra::lines::read_span(file, self.offset - keep, keep) {
                self.tail_bytes = tail;
            }
        }
        Ok(total)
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

static MOOD_HISTORY_CACHE: OnceLock<Mutex<StatCache<PathBuf, Arc<MoodFileEntry>>>> = OnceLock::new();

fn mood_history_cache() -> &'static Mutex<StatCache<PathBuf, Arc<MoodFileEntry>>> {
    MOOD_HISTORY_CACHE.get_or_init(|| Mutex::new(StatCache::new(MOOD_CACHE_CAP)))
}

// Process-memory cache drops on restart; sidecar `<file>.ckpt` persists the fold cursor and per-seat state via
// `fleetd_infra::checkpoint` (`SaveCadence` + `load_tail_proven`) so a cold start proves the prefix by re-reading
// only MOOD_VERIFY_BYTES and resumes without a full scan.
const CKPT_KIND: &str = "mood-history-fold";
/// A checkpoint bigger than this is no checkpoint (a fold state is a row a seat, never megabytes of them).
const CKPT_MAX_BYTES: u64 = 8 << 20;
/// Checkpoint writes per history file, gated at 300 s (matching the api fold's cadence).
const CKPT_WRITE_EVERY_S: f64 = 300.0;

#[derive(serde::Serialize, serde::Deserialize)]
enum MoodCkptSeat {
    Ok(Value, Value),
    TsErr(usize),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MoodCkptState {
    lines: usize,
    seats: HashMap<String, MoodCkptSeat>,
    bad: Vec<(usize, String)>,
    bad_overflow: bool,
}

static MOOD_CKPT_CADENCE: OnceLock<SaveCadence> = OnceLock::new();

fn maybe_write_mood_ckpt(path: &Path, entry: &MoodFileEntry) {
    let seats = entry
        .per_seat
        .iter()
        .map(|(seat, fold)| {
            let cell = match fold {
                Ok((row, at)) => MoodCkptSeat::Ok(row.clone(), at.clone()),
                Err((no, _)) => MoodCkptSeat::TsErr(*no),
            };
            (seat.clone(), cell)
        })
        .collect();
    let state = MoodCkptState {
        lines: entry.line_count,
        seats,
        bad: entry.bad_lines.clone(),
        bad_overflow: entry.bad_overflow,
    };
    MOOD_CKPT_CADENCE.get_or_init(Default::default).save_if_due(
        path,
        CKPT_KIND,
        entry.stamp.dev,
        entry.stamp.ino,
        entry.offset,
        &entry.tail_bytes,
        &state,
        CKPT_MAX_BYTES,
        CKPT_WRITE_EVERY_S,
    );
}

fn load_mood_ckpt(path: &Path, stamp: FileStamp, settled: bool) -> Option<MoodFileEntry> {
    let (offset, tail_bytes, state): (u64, Vec<u8>, MoodCkptState) = load_tail_proven(
        path,
        CKPT_KIND,
        None,
        stamp.dev,
        stamp.ino,
        stamp.len,
        CKPT_MAX_BYTES,
        note_history_bytes,
    )?;
    let mut per_seat = HashMap::with_capacity(state.seats.len());
    for (seat, cell) in state.seats {
        let fold = match cell {
            MoodCkptSeat::Ok(row, at) if row.is_object() && at.is_number() => Ok((row, at)),
            MoodCkptSeat::TsErr(no) => Err((no, "ts")),
            _ => return None,
        };
        per_seat.insert(seat, fold);
    }
    Some(MoodFileEntry {
        stamp,
        settled,
        offset,
        tail_bytes,
        line_count: state.lines,
        per_seat,
        bad_lines: state.bad,
        bad_overflow: state.bad_overflow,
    })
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

/// Uncached streaming fallback for `last_rows` (used on non-regular/symlink paths or corrupt-line overflow).
fn last_rows_uncached(path: &Path, key: &str, last: &mut Option<(Value, Value)>) -> Result<(), &'static str> {
    // fail-open-allow: mood.checkin skips absent/symlinked/transiently unreadable history (never following symlinks) and defers only on non-regular/invalid files
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || fleetd_infra::fs::is_symlink_error(&e) => {
            return Ok(())
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput) => {
            return Err("history")
        }
        Err(_) => return Ok(()),
    };
    let meta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err("history"),
        Err(_) => return Ok(()),
    };
    let needle = format!("\"{key}\"");
    let mut deferred: Option<&'static str> = None;
    let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
        if deferred.is_some() || !line.terminated || line.over_long {
            return;
        }
        let Ok(text) = std::str::from_utf8(line.raw()) else { return };
        let row = match fleetd_infra::json::decode::<Value>(text.trim_end().as_bytes()) {
            Ok(row) => row,
            Err(_) if text.to_ascii_lowercase().contains(&needle) => {
                deferred = Some("history");
                return;
            }
            Err(_) => return,
        };
        let Some(map) = row.as_object() else { return };
        if map.get("kind").is_some_and(truthy) {
            return;
        }
        if map.get("seat").and_then(Value::as_str).map(str::to_lowercase).as_deref() != Some(key) {
            return;
        }
        let at = match map.get("ts") {
            Some(Value::String(s)) => match UtcTimestamp::parse_utc_seconds(s) {
                Some(t) => json!(t.as_unix_f64() as i64),
                None => {
                    deferred = Some("ts");
                    return;
                }
            },
            _ => match map.get("at") {
                Some(at @ Value::Number(_)) => at.clone(),
                _ => return,
            },
        };
        *last = Some((row.clone(), at));
    });
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    if let Some(why) = deferred {
        return Err(why);
    }
    let _ = read;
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
    let (stamp, settled) = meta_stamp(&meta);
    // A cold start (the cache is process memory; a front swap drops it) seeds the fold from its checkpoint when the
    // cursor proves against the live file: a file the checkpoint already covers answers with no further read, a grown
    // file folds forward from the cursor through the append path below, and anything else falls to the streaming read.
    if mood_history_cache().lock().ok().is_some_and(|c| c.get_entry(path).is_none()) {
        if let Some(seed) = load_mood_ckpt(path, stamp, settled) {
            let arc = Arc::new(seed);
            if let Ok(mut c) = mood_history_cache().lock() {
                c.put(path.to_path_buf(), stamp, Arc::clone(&arc), arc.approx_bytes() as usize);
            }
            if meta.len() == arc.offset && !arc.bad_overflow {
                return arc.query(key, last);
            }
        }
    }
    let cached = mood_history_cache().lock().ok().and_then(|mut c| c.get_if(path, |_, _| true).cloned());
    if let Some(ref entry) = cached {
        if entry.stamp == stamp && entry.settled && settled && !entry.bad_overflow {
            return entry.query(key, last);
        }
        if entry.stamp.dev == stamp.dev
            && entry.stamp.ino == stamp.ino
            && stamp.len > entry.offset
            && !entry.bad_overflow
            && !entry.tail_bytes.is_empty()
        {
            let mut opts = OpenOptions::new();
            opts.read(true);
            // fail-open-allow: incremental append fast path only; any failure falls through to open_no_follow below which enforces symlink/file-type refusal
            if let Ok(mut fh) = open_no_follow(path, &mut opts, true) {
                if let Ok(fm) = fh.metadata() {
                    if fm.is_file() && fm.dev() == stamp.dev && fm.ino() == stamp.ino && fm.len() > entry.offset {
                        let verify_len = entry.tail_bytes.len();
                        let verify_start = entry.offset.saturating_sub(verify_len as u64);
                        let mut verify_buf = vec![0u8; verify_len];
                        if fh.seek(SeekFrom::Start(verify_start)).is_ok()
                            && fh.read_exact(&mut verify_buf).is_ok()
                            && verify_buf == entry.tail_bytes
                        {
                            note_history_bytes(verify_len as u64);
                            let mut updated = (**entry).clone();
                            if let Ok(appended_bytes) = updated.fold_stream(&fh, entry.offset) {
                                note_history_bytes(appended_bytes);
                                let (new_stamp, new_settled) = meta_stamp(&fm);
                                updated.stamp = new_stamp;
                                updated.settled = new_settled;
                                if !updated.bad_overflow {
                                    let arc = Arc::new(updated);
                                    if let Ok(mut c) = mood_history_cache().lock() {
                                        c.put(path.to_path_buf(), new_stamp, Arc::clone(&arc), arc.approx_bytes() as usize);
                                    }
                                    maybe_write_mood_ckpt(path, &arc);
                                    return arc.query(key, last);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // fail-open-allow: mood.checkin skips absent/symlinked/transiently unreadable history (never following symlinks) and defers only on non-regular/invalid files
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || fleetd_infra::fs::is_symlink_error(&e) => {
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
    let opened_meta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err("history"),
        Err(_) => return Ok(()),
    };
    let mut entry = MoodFileEntry {
        stamp,
        settled: false,
        offset: 0,
        tail_bytes: Vec::new(),
        line_count: 0,
        per_seat: HashMap::new(),
        bad_lines: Vec::new(),
        bad_overflow: false,
    };
    let read_res = entry.fold_stream(&file, 0);
    if opened_meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    let Ok(bytes_read) = read_res else { return Ok(()) };
    note_history_bytes(bytes_read);
    let post = fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| meta_stamp(&m));
    let (post_stamp, post_settled) = post.unwrap_or((stamp, false));
    entry.stamp = post_stamp;
    entry.settled = post_settled && post_stamp == stamp;
    if entry.bad_overflow {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.remove(path);
        }
        return last_rows_uncached(path, key, last);
    }
    let arc = Arc::new(entry);
    if post_stamp == stamp {
        if let Ok(mut c) = mood_history_cache().lock() {
            c.put(path.to_path_buf(), post_stamp, Arc::clone(&arc), arc.approx_bytes() as usize);
        }
        maybe_write_mood_ckpt(path, &arc);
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
    if is_test_seat(ctx, seat) {
        return Ok(json!({ "now": ctx.now_epoch, "state_dir": dir.to_str(), "own": { "word": "steady", "at": ctx.now_epoch }, "last": Value::Null }));
    }
    let (mut own, mut last) = (Value::Null, Value::Null);
    if let Some(key) = seat_key(seat) {
        let own_is_system = match seat_file(&mood_dir(&dir).join(format!("{key}.json"))) {
            Ok(Some(Value::Object(map))) if map.get("kind").is_some_and(truthy) => true,
            Ok(Some(Value::Object(map))) => {
                own = json!({ "word": field(&map, "word"), "at": field(&map, "at") });
                false
            }
            Ok(_) => false,
            Err(()) => return Ok(defer("checkin")),
        };
        let mut found = None;
        for path in [dir.join("seat-mood.jsonl.1"), dir.join("seat-mood.jsonl")] {
            if let Err(why) = last_rows(&path, &key, &mut found) {
                return Ok(defer(why));
            }
        }
        if let Some((row, at)) = found {
            let map = row.as_object().cloned().unwrap_or_default();
            if own_is_system && !map.get("lane").is_some_and(truthy) {
                own = json!({ "word": field(&map, "word"), "at": at });
            }
            last = json!({ "word": field(&map, "word"), "lane": field(&map, "lane"), "at": at });
        }
    }
    Ok(json!({ "now": ctx.now_epoch, "state_dir": dir.to_str(), "own": own, "last": last }))
}

fn is_test_seat(ctx: &LiveFactContext, seat: &str) -> bool {
    let front = ctx.global_dir.join(fleetd_chat::store::FRONT_STATE_DIR);
    let found = [front.as_path(), ctx.global_dir.as_path()]
        .into_iter()
        .filter(|root| root.is_dir())
        .any(|root| {
            fleetd_seats::record::record_read(root, seat)
                .ok()
                .flatten()
                .is_some_and(|rec| fleetd_seats::record::is_test_seat(&rec))
        });
    found
}

/// Minimum age of a project's `fleet projects say` sentence before its lead is nudged.
const LEAD_SENTENCE_OLD_S: f64 = 3.0 * 3600.0;
const LEAD_SENTENCE_REASK_S: f64 = 1800.0;
const LEAD_SENTENCE_REASK_MAX_UNANSWERED: usize = 2;
const LEAD_SENTENCE_COOLDOWN_S: f64 = 12.0 * 3600.0;

fn lead_sentence_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("lead-sentence")
}

fn lead_sentence_path(state_dir: &Path, seat: &str) -> Option<PathBuf> {
    seat_key(seat).map(|key| lead_sentence_dir(state_dir).join(format!("{key}.json")))
}

pub fn read_lead_sentence(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().ok_or("mood.lead_sentence takes the seat, a string")?;
    if ctx.sidechain_agent().is_some()
        || ctx.payload.get("fleet_helper_agent").is_some_and(truthy)
        || ctx
            .payload
            .get("transcript_path")
            .and_then(Value::as_str)
            .is_some_and(|p| p.contains("/subagents/"))
        || is_test_seat(ctx, seat)
    {
        return Ok(Value::Null);
    }
    let Ok(policy) = fleetd_seats::team::Policy::of(|k| ctx.settings.get(k).cloned()) else {
        return Ok(Value::Null);
    };
    let Ok(projects) = fleetd_seats::team::led_projects_said(&ctx.global_dir, seat, &policy) else {
        return Ok(Value::Null);
    };
    let now = ctx.now_epoch;
    let mut stale: Vec<(String, String, f64)> = projects
        .into_iter()
        .filter_map(|p| {
            let text = p.said_text?;
            let ts = p.said_ts?;
            (now - ts >= LEAD_SENTENCE_OLD_S).then_some((p.project, text, ts))
        })
        .collect();
    if stale.is_empty() {
        return Ok(Value::Null);
    }
    // Oldest sentence first, then project name for determinism.
    stale.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let dir = ctx.global_dir.join(".state");
    let marks = lead_sentence_path(&dir, seat)
        .and_then(|path| seat_file(&path).ok().flatten())
        .and_then(|doc| doc.get("projects").and_then(Value::as_object).cloned())
        .unwrap_or_default();

    let land_folder = ctx.global_dir.join(fleetd_land::lands::FOLDER);
    for (project, said_text, said_ts) in stale {
        if let Some(rec) = marks.get(&project).and_then(Value::as_object) {
            let same_ts = rec.get("said_ts").and_then(Value::as_f64).is_some_and(|t| t == said_ts);
            let same_text = rec.get("said_text").and_then(Value::as_str) == Some(said_text.as_str());
            if same_ts && same_text {
                let asks: Vec<f64> = rec
                    .get("asks")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_f64).filter(|t| t.is_finite()).collect())
                    .unwrap_or_default();
                let last_at = rec
                    .get("at")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite())
                    .or_else(|| asks.last().copied());
                if let Some(at) = last_at {
                    let unanswered = if asks.is_empty() { 1 } else { asks.len() };
                    let cooldown = if unanswered <= LEAD_SENTENCE_REASK_MAX_UNANSWERED {
                        LEAD_SENTENCE_REASK_S.min(LEAD_SENTENCE_COOLDOWN_S)
                    } else {
                        LEAD_SENTENCE_COOLDOWN_S
                    };
                    if now - at < cooldown {
                        continue;
                    }
                }
            }
        }
        let since_ms = (said_ts.max(0.0) * 1000.0) as u64;
        let shared = ctx.lands.get_or_init(|| fleetd_land::lands::SharedEvery::open(&land_folder));
        let landings = shared.landed_since(&land_folder, &project, since_ms);
        if landings == 0 {
            continue;
        }
        let hours = ((now - said_ts).max(0.0) / 3600.0).floor() as u64;
        return Ok(json!({
            "state_dir": dir.to_str(),
            "project": project,
            "hours": hours,
            "landings": landings,
            "said_ts": said_ts,
            "said_text": said_text,
            "now": now,
        }));
    }
    Ok(Value::Null)
}

pub(crate) fn mark_lead_sentence_asked(
    state_dir: &Path,
    seat: &str,
    project: &str,
    said_ts: &Value,
    said_text: &str,
    now: &Value,
) -> Result<(), String> {
    let path = lead_sentence_path(state_dir, seat)
        .ok_or_else(|| format!("lead_sentence_mark: {seat:?} is no seat token"))?;
    if !now.is_number() || !said_ts.is_number() {
        return Err("lead_sentence_mark: now and said_ts must be numbers".into());
    }
    let mut projects = seat_file(&path)
        .ok()
        .flatten()
        .and_then(|d| d.get("projects").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    let said_ts_f = said_ts.as_f64();
    let mut asks: Vec<Value> = projects
        .get(project)
        .and_then(Value::as_object)
        .filter(|prev| {
            prev.get("said_ts").and_then(Value::as_f64) == said_ts_f
                && prev.get("said_text").and_then(Value::as_str) == Some(said_text)
        })
        .map(|prev| {
            let mut list: Vec<Value> = prev
                .get("asks")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter(|v| v.is_number()).cloned().collect())
                .unwrap_or_default();
            if list.is_empty() {
                if let Some(at) = prev.get("at").filter(|v| v.is_number()) {
                    list.push(at.clone());
                }
            }
            list
        })
        .unwrap_or_default();
    asks.push(now.clone());
    let over = asks.len().saturating_sub(KEEP_ASKS);
    asks.drain(..over);
    projects.insert(
        project.to_owned(),
        json!({
            "at": now,
            "asks": asks,
            "said_ts": said_ts,
            "said_text": said_text,
        }),
    );
    let doc = json!({
        "seat": seat,
        "projects": Value::Object(projects),
    });
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    std::fs::create_dir_all(lead_sentence_dir(state_dir)).map_err(|e| e.to_string())?;
    replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| e.to_string())
}

fn asked_path(state_dir: &Path, seat: &str) -> Option<PathBuf> {
    seat_key(seat).map(|key| mood_dir(state_dir).join(format!("{key}.asked")))
}

/// `mood.asked`: `{at}` (or `{at, asks}` when the `.asked` file carries an ask history), the ask mark's time or null.
pub fn read_asked(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().ok_or("mood.asked takes the seat, a string")?;
    let doc = asked_path(&ctx.global_dir.join(".state"), seat)
        .and_then(|path| seat_file(&path).ok().flatten());
    let at = doc
        .as_ref()
        .and_then(|d| d.get("at").filter(|v| v.is_number()).cloned());
    let asks: Option<Vec<Value>> = doc
        .as_ref()
        .and_then(|d| d.get("asks").and_then(Value::as_array))
        .map(|arr| arr.iter().filter(|v| v.is_number()).cloned().collect());
    match asks {
        Some(list) if !list.is_empty() => Ok(json!({ "at": at, "asks": list })),
        _ => Ok(json!({ "at": at })),
    }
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

fn measure_mood(refusals: &[(f64, String)], now: f64) -> (&'static str, i64, String, &'static str) {
    let (each, repeat, cap) = (
        fleetd_infra::MOOD_MEASURED_REFUSAL_PTS,
        fleetd_infra::MOOD_MEASURED_REPEAT_PTS,
        fleetd_infra::MOOD_MEASURED_POINTS_CAP,
    );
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
    let (loop_at, gap) = (fleetd_infra::MOOD_MEASURED_LOOP_AT, fleetd_infra::MOOD_MEASURED_LOOP_GAP_S);
    let (mut run, mut guard, mut last): (i64, Option<&str>, Option<f64>) = (0, None, None);
    for (when, g) in refusals {
        if guard == Some(g.as_str()) && last.is_some_and(|l| when - l <= gap) { run += 1; } else { run = 1; guard = Some(g.as_str()); }
        last = Some(*when);
    }
    if run >= loop_at {
        return ("stuck", score, format!("{run} refusals in a row by {}", guard.unwrap_or("")), "loop:refusal");
    }
    let state = if score >= 60 { "stuck" }
        else if score >= 25 { "grinding" } else { "flowing" };
    (state, score, why.clone().unwrap_or_else(|| "no refusal in the window".into()), if why.is_some() { "refusals" } else { "none" })
}

/// Maximum distinct `(global_dir, seat)` entries kept in `MOODS`.
const MOODS_MAX_SEATS: usize = 512;
/// Maximum refusals retained per seat inside the rolling window.
const MOODS_MAX_REFUSALS: usize = 512;

static MOODS: OnceLock<Mutex<HashMap<(PathBuf, String), SeatMood>>> = OnceLock::new();

pub(crate) fn note_measured_mood(
    global_dir: &Path, seat: &str, event: &str, refused: Option<&str>, call_id: &str, at: f64,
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
        const MEASURED_WINDOW_S: f64 = 3600.0;
        let window = MEASURED_WINDOW_S;
        while rec.refusals.front().is_some_and(|(t, _)| *t < at - window) { rec.refusals.pop_front(); }
        let refusals: Vec<(f64, String)> = rec.refusals.iter().cloned().collect();
        let (state, score, reason, cause) = measure_mood(&refusals, at);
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

    #[test]
    fn the_mark_writes_canonical_bytes() {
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
    fn a_cold_restart_resumes_the_history_fold_from_its_checkpoint_never_rereading_the_whole_file() {
        let dir = tmp("resume");
        let state = dir.join(".state");
        std::fs::create_dir_all(state.join("seat-mood")).unwrap();
        let history = state.join("seat-mood.jsonl");
        let mut text = String::new();
        for i in 0..2000usize {
            text.push_str(&serde_json::json!({"seat":"seat-a","word":format!("w{i}"),"lane":"lane/x","ts":"2026-12-16T22:00:00Z"}).to_string());
            text.push('\n');
        }
        std::fs::write(&history, &text).unwrap();
        let payload = serde_json::Map::new();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::UserPromptSubmit, &payload, None);
        let mut ctx = LiveFactContext::new(dir.clone(), dir.clone(), scalars, payload, Default::default(),
            std::collections::BTreeMap::new(), super::super::FactCaps::default(), None);
        ctx.now_epoch = 100.0;
        let forget = || {
            mood_history_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&history);
            HISTORY_BYTES_READ.set(0);
        };

        // The first cold read folds the file whole and leaves its checkpoint under .state.
        HISTORY_BYTES_READ.set(0);
        let first = read_checkin(&ctx, &json!("seat-a")).unwrap();
        assert_eq!(first["last"], json!({"word": "w1999", "lane": "lane/x", "at": 1797458400}));
        let whole = HISTORY_BYTES_READ.get();
        assert!(whole >= text.len() as u64, "the first cold read folds the file whole: {whole} of {} B", text.len());
        assert!(state.join("seat-mood.jsonl.ckpt").is_file(), "a cold fold checkpoints its cursor for the next start");

        // A restart (the cache is process memory) resumes at the checkpoint: the answer is the full-read answer,
        // and the bytes read are the tail proof, never the file again.
        forget();
        let second = read_checkin(&ctx, &json!("seat-a")).unwrap();
        assert_eq!(second, first, "the resumed fold answers what the whole-read fold answered");
        let reread = HISTORY_BYTES_READ.get();
        assert!(reread * 10 < text.len() as u64, "a cold restart read {reread} of {} B: the whole file again", text.len());

        // Rows appended past the checkpoint fold forward from it: only the proof window and the new rows are read.
        let mut more = String::new();
        for i in 2000..2010usize {
            more.push_str(&serde_json::json!({"seat":"seat-a","word":format!("w{i}"),"lane":"lane/x","ts":"2026-12-16T22:00:00Z"}).to_string());
            more.push('\n');
        }
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(&history).unwrap().write_all(more.as_bytes()).unwrap();
        forget();
        let third = read_checkin(&ctx, &json!("seat-a")).unwrap();
        assert_eq!(third["last"], json!({"word": "w2009", "lane": "lane/x", "at": 1797458400}), "{third}");
        let tail_read = HISTORY_BYTES_READ.get();
        assert!(tail_read < more.len() as u64 + 2 * MOOD_VERIFY_BYTES as u64 + 1,
            "the append folded forward reads only its rows and the proofs (the seed's and the append path's): {tail_read} B");

        // A truncated history is no resume: the checkpoint is stale, the file is read whole again — never wrong data.
        let cut: String = text.lines().take(500).map(|l| format!("{l}\n")).collect();
        std::fs::write(&history, &cut).unwrap();
        forget();
        // Charge a sibling test's read inside this measurement window, independent of scheduling.
        std::thread::spawn(|| note_history_bytes(352)).join().unwrap();
        let fourth = read_checkin(&ctx, &json!("seat-a")).unwrap();
        assert_eq!(fourth["last"], json!({"word": "w499", "lane": "lane/x", "at": 1797458400}), "{fourth}");
        assert_eq!(HISTORY_BYTES_READ.get(), cut.len() as u64, "a truncated history falls back to the whole read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_checkin_streams_history_over_32_mib_cap() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = tmp("over32m");
        let state = dir.join(".state");
        std::fs::create_dir_all(state.join("seat-mood")).unwrap();
        let history = state.join("seat-mood.jsonl");
        let mut f = std::fs::File::create(&history).unwrap();
        f.set_len(32 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let row = json!({"seat": "seat-a", "word": "content", "lane": "lane/stream", "ts": "2026-12-17T00:00:00Z"});
        writeln!(f, "\n{row}").unwrap();
        drop(f);

        let payload = serde_json::Map::new();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::UserPromptSubmit, &payload, None);
        let mut ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            Default::default(),
            std::collections::BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        );
        ctx.now_epoch = 100.0;
        let got = read_checkin(&ctx, &json!("seat-a")).unwrap();
        mood_history_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&history);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.get("not_moved").is_none(), "history over 32 MiB must stream, not defer: {got}");
        assert_eq!(got["last"]["word"], json!("content"), "missing trailing check-in: {got}");
        assert_eq!(got["last"]["lane"], json!("lane/stream"), "missing trailing lane: {got}");
    }

    #[test]
    fn moods_cache_enforces_seat_and_refusal_caps() {
        let dir = tmp("mood-caps");
        for i in 0..(MOODS_MAX_SEATS + 40) {
            note_measured_mood(
                &dir,
                &format!("seat-cap-{i}"),
                "PreToolUse",
                Some("[fleet test-guard] refused"),
                &format!("call-{i}"),
                1_700_000_000.0 + i as f64,
            );
        }
        let entries = MOODS.get().unwrap().lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(entries > 0 && entries <= MOODS_MAX_SEATS, "{entries}");

        for j in 0..(MOODS_MAX_REFUSALS + 50) {
            note_measured_mood(
                &dir,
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
}
