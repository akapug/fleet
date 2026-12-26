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
/// `mood_ask.KEEP_ASKS`.
const KEEP_ASKS: usize = 8;
/// Bounded number of mood history files cached in memory (`seat-mood.jsonl` + `.1` per estate).
const MOOD_CACHE_CAP: usize = 64;
/// Tail overlap verified before trusting append-only growth on `seat-mood.jsonl`.
const MOOD_VERIFY_BYTES: usize = 4096;
/// Git racy-clean window (2 s).
const MOOD_RACY_NS: i64 = 2_000_000_000;
/// Max unparseable lines retained per file before falling back to a full scan.
const MAX_BAD_LINES: usize = 64;

type MoodStamp = (u64, u64, u64, i64, i64);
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

#[derive(Default)]
struct MoodHistoryCache {
    tick: std::sync::atomic::AtomicU64,
    entries: HashMap<PathBuf, (std::sync::atomic::AtomicU64, Arc<MoodFileEntry>)>,
}

impl MoodHistoryCache {
    fn get(&self, path: &Path) -> Option<Arc<MoodFileEntry>> {
        let tick = self.tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1);
        let (last_used, entry) = self.entries.get(path)?;
        last_used.store(tick, std::sync::atomic::Ordering::Relaxed);
        Some(Arc::clone(entry))
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    fn put(&mut self, path: PathBuf, entry: Arc<MoodFileEntry>) {
        if !self.entries.contains_key(&path) && self.entries.len() >= MOOD_CACHE_CAP {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (t, _))| t.load(std::sync::atomic::Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        let tick = self.tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1);
        self.entries.insert(path, (std::sync::atomic::AtomicU64::new(tick), entry));
    }
}

static MOOD_HISTORY_CACHE: OnceLock<Mutex<MoodHistoryCache>> = OnceLock::new();

fn mood_history_cache() -> &'static Mutex<MoodHistoryCache> {
    MOOD_HISTORY_CACHE.get_or_init(Default::default)
}

// The cache above is process memory, so a front swap dropped every seat's first read into a whole-file fold of up to
// HISTORY_MAX_BYTES — the largest single cold re-read behind the 4.4 MB/s post-swap burst. The cure is the shape of
// fleetd-seats' health_read.rs `ApiFold` over fleetd_infra::ledger_resume (a cursor of device, inode, offset and tail
// verification plus the small fold state needed to resume, checkpointed under `.state` on a bounded every-S cadence):
// here the tail verification is the fold's own overlap window (MOOD_VERIFY_BYTES, where ledger_resume hashes 64), the
// checkpoint sits beside its history file as `<file>.ckpt`, and a cold start whose stat matches the cursor's device and
// inode proves the prefix by re-reading only the window ending at the offset. A replaced, rotated, truncated or
// rewritten history fails the proof and falls back to today's whole read — never wrong data. (ledger_resume's own
// save/load is not reused because its cursor is private to its fold loop, and the mood fold state — per-seat rows —
// is more than a bare offset; the pattern, not the crate, is what ports.)
const CKPT_SCHEMA: i64 = 1;
const CKPT_KIND: &str = "mood-history-fold";
/// A checkpoint bigger than this is no checkpoint (a fold state is a row a seat, never megabytes of them).
const CKPT_MAX_BYTES: u64 = 8 << 20;
/// Checkpoint writes per history file, gated as `bones.seathealth.checkpoint_every_s` gates the api fold's (300 s).
const CKPT_WRITE_EVERY_S: f64 = 300.0;

fn fold_ckpt_path(history: &Path) -> PathBuf {
    let mut name = history.as_os_str().to_owned();
    name.push(".ckpt");
    PathBuf::from(name)
}

fn hexu(v: Option<&Value>) -> Option<u64> {
    u64::from_str_radix(v?.as_str()?, 16).ok()
}

/// Serialize a fold entry as its checkpoint doc: the cursor and the state the fold needs to resume (never the whole
/// derived output: `tail_bytes` re-proves the prefix, the per-seat rows and bad lines carry the fold forward).
fn fold_ckpt_doc(entry: &MoodFileEntry) -> Value {
    let seats: Map<String, Value> = entry
        .per_seat
        .iter()
        .map(|(seat, fold)| {
            let cell = match fold {
                Ok((row, at)) => json!({ "row": row, "at": at }),
                Err((no, why)) => json!({ "err": [no, why] }),
            };
            (seat.clone(), cell)
        })
        .collect();
    json!({
        "schema": CKPT_SCHEMA,
        "kind": CKPT_KIND,
        "dev": format!("{:x}", entry.stamp.0),
        "ino": format!("{:x}", entry.stamp.1),
        "offset": format!("{:x}", entry.offset),
        "tail": fleetd_infra::crypto::hex_encode(&entry.tail_bytes),
        "lines": entry.line_count,
        "seats": seats,
        "bad": entry.bad_lines,
        "bad_overflow": entry.bad_overflow,
    })
}

static MOOD_CKPT_WRITES: OnceLock<Mutex<HashMap<PathBuf, (f64, u64)>>> = OnceLock::new();

/// Write the entry's checkpoint beside its history file, at most one write per CKPT_WRITE_EVERY_S a file (and none
/// when the cursor has not moved since the last): a cold fold writes its first checkpoint ungated.
fn maybe_write_fold_ckpt(path: &Path, entry: &MoodFileEntry) {
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    {
        let Ok(writes) = MOOD_CKPT_WRITES.get_or_init(Default::default).lock() else { return };
        if let Some((at, offset)) = writes.get(path) {
            if *offset == entry.offset || now - at < CKPT_WRITE_EVERY_S {
                return;
            }
        }
    }
    let Ok(bytes) = fleetd_infra::json::encode(&fold_ckpt_doc(entry)) else { return };
    if bytes.len() as u64 > CKPT_MAX_BYTES {
        return;
    }
    if replace_atomic(&fold_ckpt_path(path), &bytes, ReplaceOptions { mode: 0o644 }).is_ok() {
        if let Ok(mut writes) = MOOD_CKPT_WRITES.get_or_init(Default::default).lock() {
            writes.insert(path.to_path_buf(), (now, entry.offset));
        }
    }
}

/// Seed a fold entry from the history file's checkpoint when its cursor proves against the live file: same device and
/// inode, the file at least as long as the offset, and the bytes ending at the offset exactly the checkpointed tail
/// window. Anything less — no checkpoint, a rotated or replaced file, a truncated or rewritten history, a corrupted
/// doc — is None, and the caller falls back to the whole read. The proof re-reads at most MOOD_VERIFY_BYTES.
fn fold_ckpt_seed(path: &Path, stamp: MoodStamp, settled: bool) -> Option<MoodFileEntry> {
    let (bytes, _) = read_no_follow(&fold_ckpt_path(path), CKPT_MAX_BYTES, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let m = doc.as_object()?;
    if m.get("schema").and_then(Value::as_i64) != Some(CKPT_SCHEMA) || m.get("kind").and_then(Value::as_str) != Some(CKPT_KIND) {
        return None;
    }
    if hexu(m.get("dev"))? != stamp.0 || hexu(m.get("ino"))? != stamp.1 {
        return None;
    }
    let offset = hexu(m.get("offset"))?;
    if offset > stamp.2 {
        return None;
    }
    let tail = fleetd_infra::crypto::hex_decode_lower(m.get("tail")?.as_str()?)?;
    if tail.len() as u64 > offset {
        return None;
    }
    if !tail.is_empty() {
        let mut opts = OpenOptions::new();
        opts.read(true);
        // fail-open-allow: the resume proof only; a failure is no seed, and the whole read enforces symlink/size refusal
        let mut fh = open_no_follow(path, &mut opts, false).ok()?;
        let fm = fh.metadata().ok()?;
        if !fm.is_file() || fm.dev() != stamp.0 || fm.ino() != stamp.1 {
            return None;
        }
        let mut proof = vec![0u8; tail.len()];
        if fh.seek(SeekFrom::Start(offset - tail.len() as u64)).is_err() || fh.read_exact(&mut proof).is_err() {
            return None;
        }
        note_history_bytes(tail.len() as u64);
        if proof != tail {
            return None;
        }
    }
    let line_count = m.get("lines")?.as_u64()? as usize;
    let mut per_seat = HashMap::new();
    for (seat, cell) in m.get("seats")?.as_object()? {
        let fold = if let Some(err) = cell.get("err").and_then(Value::as_array) {
            let no = err.first()?.as_u64()? as usize;
            let why = match err.get(1)?.as_str()? {
                "ts" => "ts",
                _ => return None,
            };
            Err((no, why))
        } else {
            let row = cell.get("row")?.clone();
            if !row.is_object() {
                return None;
            }
            let at = cell.get("at")?.clone();
            if !at.is_number() {
                return None;
            }
            Ok((row, at))
        };
        per_seat.insert(seat.clone(), fold);
    }
    let mut bad_lines = Vec::new();
    for pair in m.get("bad")?.as_array()? {
        let pair = pair.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        bad_lines.push((pair[0].as_u64()? as usize, pair[1].as_str()?.to_string()));
    }
    let bad_overflow = m.get("bad_overflow")?.as_bool()?;
    Some(MoodFileEntry { stamp, settled, offset, tail_bytes: tail, line_count, per_seat, bad_lines, bad_overflow })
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
    let (stamp, settled) = meta_stamp_and_settled(&meta);
    // A cold start (the cache is process memory; a front swap drops it) seeds the fold from its checkpoint when the
    // cursor proves against the live file: a file the checkpoint already covers answers with no further read, a grown
    // file folds forward from the cursor through the append path below, and anything else falls to the streaming read.
    if mood_history_cache().lock().ok().is_some_and(|c| c.get(path).is_none()) {
        if let Some(seed) = fold_ckpt_seed(path, stamp, settled) {
            let arc = Arc::new(seed);
            if let Ok(mut c) = mood_history_cache().lock() {
                c.put(path.to_path_buf(), Arc::clone(&arc));
            }
            if meta.len() == arc.offset && !arc.bad_overflow {
                return arc.query(key, last);
            }
        }
    }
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
            // fail-open-allow: incremental append fast path only; any failure falls through to open_no_follow below which enforces symlink/file-type refusal
            if let Ok(mut fh) = open_no_follow(path, &mut opts, true) {
                if let Ok(fm) = fh.metadata() {
                    if fm.is_file() && fm.dev() == stamp.0 && fm.ino() == stamp.1 && fm.len() > entry.offset {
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
                                let (new_stamp, new_settled) = meta_stamp_and_settled(&fm);
                                updated.stamp = new_stamp;
                                updated.settled = new_settled;
                                if !updated.bad_overflow {
                                    let arc = Arc::new(updated);
                                    if let Ok(mut c) = mood_history_cache().lock() {
                                        c.put(path.to_path_buf(), Arc::clone(&arc));
                                    }
                                    maybe_write_fold_ckpt(path, &arc);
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
        .map(|m| meta_stamp_and_settled(&m));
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
            c.put(path.to_path_buf(), Arc::clone(&arc));
        }
        maybe_write_fold_ckpt(path, &arc);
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
    let front = ctx.global_dir.join(fleetd_chat::store::FRONT_STATE_DIR);
    let is_test = [front.as_path(), ctx.global_dir.as_path()]
        .into_iter()
        .filter(|root| root.is_dir())
        .any(|root| {
            fleetd_seats::record::record_read(root, seat)
                .ok()
                .flatten()
                .is_some_and(|rec| fleetd_seats::record::is_test_seat(&rec))
        });
    if is_test {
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
