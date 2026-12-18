
use crate::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceOptions};
use serde_json::{Map, Value};
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SCHEMA: i64 = 1;
const WINDOW_BYTES: u64 = 64;
const BUF_BYTES: usize = 1 << 20;
const PACE_CHUNK_BYTES: u64 = 256 << 10;
const SEEK_GRAIN: u64 = 64 << 10;
const SEEK_PROBE: usize = 64;
const MAX_CKPT_BYTES: u64 = 64 << 20;
const TRIM_RECEIPT: &str = ".trim.json";
const DAY_SECS: i64 = 86_400;

/// UTC day number (`days_from_civil`) of a Unix epoch timestamp in seconds.
pub fn utc_day(epoch_s: f64) -> i64 {
    (epoch_s.floor() as i64).div_euclid(DAY_SECS)
}

/// Format a UTC day number (`days_from_civil`) as `YYYY-MM-DD`.
pub fn format_utc_day(day: i64) -> String {
    let (y, m, d) = crate::time::civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn split_base_name(base: &Path) -> Option<(&Path, &str, &str)> {
    let dir = base.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = base.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some((dir, stem, ext))
}

/// Daily-rotated ledger path for UTC day `day`: `<dir>/<stem>-YYYY-MM-DD.<ext>`.
pub fn daily_path_for_day(base: &Path, day: i64) -> PathBuf {
    let Some((dir, stem, ext)) = split_base_name(base) else {
        return base.to_path_buf();
    };
    dir.join(format!("{stem}-{}.{ext}", format_utc_day(day)))
}

/// Parse `<stem>-YYYY-MM-DD.<ext>` against `base`, returning UTC days since 1970-01-01.
pub fn parse_daily_day(base: &Path, file_name: &str) -> Option<i64> {
    let (_, stem, ext) = split_base_name(base)?;
    let rest = file_name.strip_prefix(stem)?.strip_prefix('-')?;
    let date_str = rest.strip_suffix(ext)?.strip_suffix('.')?;
    let (y, m, d) = crate::time::parse_date(date_str)?;
    Some(crate::time::days_from_civil(y, m, d))
}

/// One chronological segment of a possibly daily-rotated ledger:
/// `day == None` is the legacy base file (e.g. `proxy-usage.jsonl`); `day == Some(d)` is `<stem>-YYYY-MM-DD.<ext>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub path: PathBuf,
    pub day: Option<i64>,
}

/// Discover all existing segments for `base` in chronological order:
/// legacy `base` (if present, even if non-regular so `open_no_follow` still rejects symlinks/FIFOs/dirs)
/// followed by daily files `<stem>-YYYY-MM-DD.<ext>` sorted ascending by UTC day.
pub fn segments(base: &Path) -> io::Result<Vec<Segment>> {
    let mut out = Vec::new();
    if let Ok(md) = std::fs::symlink_metadata(base) {
        out.push(Segment { path: base.to_path_buf(), day: None });
        if md.is_dir() {
            return Ok(out);
        }
    }
    if let Some((dir, _, _)) = split_base_name(base) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut daily: Vec<(i64, PathBuf)> = Vec::new();
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(day) = parse_daily_day(base, name) {
                        daily.push((day, entry.path()));
                    }
                }
            }
            daily.sort_by_key(|(d, _)| *d);
            for (day, path) in daily {
                out.push(Segment { path, day: Some(day) });
            }
        }
    }
    Ok(out)
}

/// True when `base` or at least one daily segment for `base` exists on disk.
pub fn has_ledger(base: &Path) -> bool {
    segments(base).is_ok_and(|s| !s.is_empty())
}

/// Return the newest UTC day number among existing daily segments for `base`, if any.
pub fn latest_daily_day(base: &Path) -> Option<i64> {
    segments(base).ok()?.into_iter().filter_map(|s| s.day).max()
}

/// Cold-start strategy for [`fold_kept_since`] / [`fold_resumed_since`].
/// Carrying `floor()` lets multi-day ledgers skip expired UTC day files in O(1) before seeking.
pub trait ColdStart {
    fn floor(&self) -> Option<f64> { None }
    fn start(&mut self, file: &mut File, size: u64) -> io::Result<u64>;
}

impl<F> ColdStart for F
where
    F: FnMut(&mut File, u64) -> io::Result<u64>,
{
    fn start(&mut self, file: &mut File, size: u64) -> io::Result<u64> {
        self(file, size)
    }
}

/// Floor-aware cold-start seeker returned by [`window_start`] and [`window_start_with`].
pub struct WindowStart {
    since: Option<f64>,
    ts_of: fn(&[u8]) -> Option<f64>,
}

fn default_ts_of(raw: &[u8]) -> Option<f64> {
    crate::json::decode::<serde_json::Value>(raw).ok()?["ts"].as_f64().filter(|t| t.is_finite())
}

impl ColdStart for WindowStart {
    fn floor(&self) -> Option<f64> {
        self.since.filter(|t| t.is_finite())
    }

    fn start(&mut self, file: &mut File, size: u64) -> io::Result<u64> {
        match self.since {
            Some(since) => crate::tail::seek_since(file, size, since, SEEK_GRAIN, SEEK_PROBE, self.ts_of),
            None => Ok(0),
        }
    }
}

/// Where an append-only ledger was last folded to: optional UTC day segment (`None` for the base/legacy file),
/// device, inode, offset after last whole line, file size then, and 64-byte FNV-1a hashes of the file head
/// and the window ending at offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LedgerCursor { day: Option<i64>, dev: u64, ino: u64, offset: u64, size: u64, head: u64, tail: u64 }

thread_local! { static PACE_MB_S: Cell<f64> = const { Cell::new(0.0) }; }

/// Window seeks that failed on an I/O error in this process: each reset its fold's cursor and folded nothing.
static SEEK_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cap ledger fold throughput on this thread to `mb_s` MiB/s (`0` = unpaced), sleeping between 256 KiB chunks.
pub fn pace_this_thread(mb_s: f64) { PACE_MB_S.with(|p| p.set(if mb_s.is_finite() && mb_s > 0.0 { mb_s } else { 0.0 })); }

fn window_hash(file: &File, end: u64) -> Option<u64> {
    let n = end.min(WINDOW_BYTES) as usize;
    let mut buf = [0u8; WINDOW_BYTES as usize];
    file.read_exact_at(&mut buf[..n], end - n as u64).ok()?;
    Some(buf[..n].iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)))
}

fn ledger_fold<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl ColdStart,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    fold_lines(path, slot, cold_start, fresh, each, u64::MAX).map(|(bytes, _)| bytes)
}

#[allow(clippy::too_many_arguments)]
fn fold_open_file<S>(
    file: &mut File,
    meta: &std::fs::Metadata,
    day: Option<i64>,
    start_offset: u64,
    max_bytes: u64,
    state: &mut S,
    each: &mut impl FnMut(&mut S, u64, &str),
    pace: f64,
    started: Instant,
    folded_total: &mut u64,
    checked: &mut u64,
) -> io::Result<(LedgerCursor, Vec<u8>)> {
    let too_big = || io::Error::new(io::ErrorKind::InvalidData, format!("ledger exceeds {max_bytes} bytes"));
    let mut offset = start_offset;
    file.seek(SeekFrom::Start(offset))?;
    // Bound even a growing, unterminated line. One extra byte distinguishes overflow from EOF.
    let limit = (max_bytes - offset).saturating_add(1);
    let mut reader = BufReader::with_capacity(BUF_BYTES, std::io::Read::take(&*file, limit));
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n as u64 > max_bytes - offset {
            return Err(too_big());
        }
        if n == 0 || !raw.ends_with(b"\n") {
            break;
        }
        let line_at = offset;
        offset += n as u64;
        *folded_total += n as u64;
        let line = raw[..raw.len() - 1].strip_suffix(b"\r").unwrap_or(&raw[..raw.len() - 1]);
        if let Ok(text) = std::str::from_utf8(line) {
            each(state, line_at, text);
        }
        if pace > 0.0 && *folded_total - *checked >= PACE_CHUNK_BYTES {
            *checked = *folded_total;
            if let Ok(due) = Duration::try_from_secs_f64(*folded_total as f64 / (pace * 1_048_576.0)) {
                if let Some(wait) = due.checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
        }
    }
    let size = file.metadata()?.len();
    let head = window_hash(file, offset.min(WINDOW_BYTES)).unwrap_or(0);
    let tail = window_hash(file, offset).unwrap_or(0);
    Ok((LedgerCursor { day, dev: meta.dev(), ino: meta.ino(), offset, size, head, tail }, raw))
}

fn open_regular_bounded(path: &Path, max_bytes: u64) -> io::Result<(File, std::fs::Metadata)> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("ledger exceeds {max_bytes} bytes")));
    }
    Ok((file, meta))
}

fn fold_lines<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    mut cold_start: impl ColdStart,
    fresh: impl FnOnce() -> S,
    mut each: impl FnMut(&mut S, u64, &str),
    max_bytes: u64,
) -> io::Result<(u64, Vec<u8>)> {
    let result = (|| {
        let segs = segments(path)?;
        if segs.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} not found", path.display())));
        }
        let pace = PACE_MB_S.with(Cell::get);
        let (started, mut folded, mut checked) = (Instant::now(), 0u64, 0u64);

        // Warm resume: if the cursor's segment still exists and matches (dev, ino, size, offset, head, tail),
        // fold any appended bytes in that segment and then traverse any newer daily segments from byte 0.
        let resume_idx = slot.as_ref().and_then(|(c, _)| segs.iter().position(|s| s.day == c.day));
        if let Some(idx) = resume_idx {
            let (mut file, meta) = open_regular_bounded(&segs[idx].path, max_bytes)?;
            let resumes = slot.as_ref().is_some_and(|(c, _)| {
                c.dev == meta.dev()
                    && c.ino == meta.ino()
                    && meta.len() >= c.size
                    && meta.len() >= c.offset
                    && window_hash(&file, c.offset.min(WINDOW_BYTES)) == Some(c.head)
                    && window_hash(&file, c.offset) == Some(c.tail)
            });
            if resumes {
                let Some((cursor, state)) = slot.as_mut() else { return Ok((0, Vec::new())); };
                let (mut cur, mut last_raw) = fold_open_file(
                    &mut file, &meta, segs[idx].day, cursor.offset, max_bytes,
                    state, &mut each, pace, started, &mut folded, &mut checked,
                )?;
                for seg in &segs[idx + 1..] {
                    let (mut next_file, next_meta) = open_regular_bounded(&seg.path, max_bytes)?;
                    let (next_cur, next_raw) = fold_open_file(
                        &mut next_file, &next_meta, seg.day, 0, max_bytes,
                        state, &mut each, pace, started, &mut folded, &mut checked,
                    )?;
                    cur = next_cur;
                    last_raw = next_raw;
                }
                *cursor = cur;
                return Ok((folded, last_raw));
            }
        }

        // Cold start: skip daily segments strictly before floor's UTC day, seek into the first relevant segment
        // (and the floor's own UTC day if legacy preceded it), then fold subsequent day files from byte 0.
        let floor_day = cold_start.floor().map(utc_day);
        let mut candidates: Vec<&Segment> = match floor_day {
            Some(fday) => segs.iter().filter(|s| s.day.is_none_or(|d| d >= fday)).collect(),
            None => segs.iter().collect(),
        };
        if candidates.is_empty() {
            if let Some(last) = segs.last() {
                candidates.push(last);
            }
        }
        let mut state = fresh();
        let mut last_cursor: Option<LedgerCursor> = None;
        let mut last_raw = Vec::new();
        for (i, seg) in candidates.iter().enumerate() {
            let (mut file, meta) = open_regular_bounded(&seg.path, max_bytes)?;
            let needs_seek = i == 0 || seg.day.is_none() || (floor_day.is_some() && seg.day == floor_day);
            let start = if needs_seek {
                // A cold start that cannot read is never a fold from byte 0: the cursor is reset, the reason said on stderr and
                // counted, nothing is folded, and the next fold seeks its window again.
                match cold_start.start(&mut file, meta.len()) {
                    Ok(start) => start.min(meta.len()),
                    Err(e) => {
                        let n = SEEK_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        eprintln!(
                            "ledger_resume: {}: the window seek failed ({e}; {n} in this process); the cursor is reset and nothing is folded",
                            seg.path.display()
                        );
                        return Err(io::Error::new(e.kind(), format!("the window seek of {} failed: {e}", seg.path.display())));
                    }
                }
            } else {
                0
            };
            let (cur, raw) = fold_open_file(
                &mut file, &meta, seg.day, start, max_bytes,
                &mut state, &mut each, pace, started, &mut folded, &mut checked,
            )?;
            last_cursor = Some(cur);
            last_raw = raw;
        }
        *slot = last_cursor.map(|c| (c, state));
        Ok((folded, last_raw))
    })();
    if result.is_err() { *slot = None; }
    result
}

/// Like `fold`, but reject a ledger larger than `max_bytes` (including its already folded prefix).
/// Return any unterminated final line separately: readers can judge a valid last record at EOF without
/// committing it to the cursor until the writer finishes the line.
pub fn fold_bounded<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    max_bytes: u64,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<Vec<u8>> {
    fold_lines(path, slot, window_start(None), fresh, each, max_bytes).map(|(_, tail)| tail)
}

pub fn fold<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    ledger_fold(path, slot, window_start(None), fresh, each)
}

/// Fold state that serializes to a checkpoint and rebases across a receipted head trim.
pub trait Checkpoint: Sized {
    const KIND: &'static str;
    fn save(&self) -> Value;
    fn load(doc: &Value) -> Option<Self>;
    fn rebase(&mut self, dropped: u64) -> bool;
}

pub fn checkpoint_path(ledger: &Path, name: &str) -> PathBuf {
    ledger.parent().unwrap_or(Path::new(".")).join(".state/capacity-board").join(format!("{name}.ckpt"))
}

pub fn bits_json(f: f64) -> Value { Value::String(format!("{:x}", f.to_bits())) }
pub fn bits_of(v: &Value) -> Option<f64> { u64::from_str_radix(v.as_str()?, 16).ok().map(f64::from_bits) }
fn hex_of(v: Option<&Value>) -> Option<u64> { u64::from_str_radix(v?.as_str()?, 16).ok() }

fn cursor_json(c: &LedgerCursor) -> Value {
    let mut m = Map::new();
    if let Some(day) = c.day {
        m.insert("day".into(), Value::from(day));
    }
    for (k, v) in [("dev", c.dev), ("ino", c.ino), ("offset", c.offset), ("size", c.size), ("head", c.head), ("tail", c.tail)] {
        m.insert(k.into(), Value::String(format!("{v:x}")));
    }
    Value::Object(m)
}

fn cursor_of(v: &Value) -> Option<LedgerCursor> {
    let m = v.as_object()?;
    Some(LedgerCursor {
        day: m.get("day").and_then(Value::as_i64),
        dev: hex_of(m.get("dev"))?, ino: hex_of(m.get("ino"))?, offset: hex_of(m.get("offset"))?,
        size: hex_of(m.get("size"))?, head: hex_of(m.get("head"))?, tail: hex_of(m.get("tail"))?,
    })
}

/// Load a checkpoint if readable, matching schema and kind; otherwise None (caller folds whole, never crashes).
pub fn load<S: Checkpoint>(path: &Path) -> Option<(LedgerCursor, S)> {
    let (bytes, _) = read_no_follow(path, MAX_CKPT_BYTES, false).ok()?;
    let doc: Value = crate::json::decode(&bytes).ok()?;
    let m = doc.as_object()?;
    if m.get("schema").and_then(Value::as_i64) != Some(SCHEMA) || m.get("kind").and_then(Value::as_str) != Some(S::KIND) { return None; }
    Some((cursor_of(m.get("cursor")?)?, S::load(m.get("state")?)?))
}

/// Write `state` and the `cursor` it was folded to as `path`'s checkpoint (atomically; a failed write leaves the last one).
pub fn save<S: Checkpoint>(path: &Path, cursor: &LedgerCursor, state: &S) {
    let mut m = Map::new();
    m.insert("schema".into(), Value::from(SCHEMA));
    m.insert("kind".into(), Value::from(S::KIND));
    m.insert("cursor".into(), cursor_json(cursor));
    m.insert("state".into(), state.save());
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) { let _ = std::fs::create_dir_all(parent); }
    if let Ok(bytes) = crate::json::encode(&Value::Object(m)) { let _ = replace_atomic(path, &bytes, ReplaceOptions { mode: 0o644 }); }
}

fn id_pair(v: Option<&Value>) -> Option<(u64, u64)> {
    let arr = v?.as_array()?;
    if arr.len() != 2 { return None; }
    Some((arr[0].as_u64()?, arr[1].as_u64()?))
}

fn follow_trim<S: Checkpoint>(path: &Path, slot: &mut Option<(LedgerCursor, S)>) {
    let Some((c, state)) = slot.as_mut() else { return };
    if c.day.is_some() { return; }
    let Ok(file) = open_no_follow(path, OpenOptions::new().read(true), true) else { return };
    let Ok(meta) = file.metadata() else { return };
    if !meta.is_file() || (c.dev, c.ino) == (meta.dev(), meta.ino()) { return; }
    let mut receipt = path.as_os_str().to_owned();
    receipt.push(TRIM_RECEIPT);
    let Ok((bytes, _)) = read_no_follow(Path::new(&receipt), 1 << 20, false) else { return };
    let Ok(doc) = crate::json::decode::<Value>(&bytes) else { return };
    let Some(dropped) = doc.get("bytes_dropped").and_then(Value::as_u64) else { return };
    if id_pair(doc.get("old")) != Some((c.dev, c.ino)) || id_pair(doc.get("new")) != Some((meta.dev(), meta.ino())) || dropped == 0 || dropped > c.offset { return; }
    let offset = c.offset - dropped;
    if offset > meta.len() { return; }
    if offset > 0 {
        let mut last = [0u8; 1];
        if file.read_exact_at(&mut last, offset - 1).is_err() || last[0] != b'\n' { return; }
    }
    if offset >= WINDOW_BYTES && c.offset >= WINDOW_BYTES && window_hash(&file, offset) != Some(c.tail) { return; }
    let (Some(head), Some(tail)) = (window_hash(&file, offset.min(WINDOW_BYTES)), window_hash(&file, offset)) else { return };
    if !state.rebase(dropped) { *slot = None; return; }
    *c = LedgerCursor { day: None, dev: meta.dev(), ino: meta.ino(), offset, size: offset, head, tail };
}

/// Follow any receipted trim, fold newly appended bytes (starting a cold fold at `cold_start`),
/// run `after_fold` on the state (e.g. window prune) BEFORE persisting the checkpoint when the cursor moved.
pub fn fold_kept_since<S: Checkpoint>(
    path: &Path, ckpt: &Path, slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl ColdStart, fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str), after_fold: impl FnOnce(&mut S),
) -> io::Result<u64> {
    follow_trim(path, slot);
    let before = slot.as_ref().map(|(c, _)| *c);
    let folded = ledger_fold(path, slot, cold_start, fresh, each)?;
    if let Some((c, s)) = slot.as_mut() {
        after_fold(s);
        if before != Some(*c) { save(ckpt, c, s); }
    }
    Ok(folded)
}

/// Follow any receipted trim, fold newly appended bytes (or whole file on replace/rewrite), and persist checkpoint on move.
/// Returns the number of ledger bytes folded in this call.
/// `since`: the window's floor (a row `ts`), where a fold with no cursor to resume starts; None starts it at byte 0.
pub fn fold_kept<S: Checkpoint>(
    path: &Path,
    ckpt: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    since: Option<f64>,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    fold_kept_since(path, ckpt, slot, window_start(since), fresh, each, |_| {})
}

/// A cold fold's start: the first row at or past `since` by bisection on the append-ordered record (`ts`), or byte 0
/// with no floor. A seek that cannot read is the fold's error, never byte 0.
pub fn window_start(since: Option<f64>) -> WindowStart {
    WindowStart { since, ts_of: default_ts_of }
}

/// Like [`window_start`], with a custom timestamp extractor for bisection while still skipping expired daily files.
pub fn window_start_with(since: f64, ts_of: fn(&[u8]) -> Option<f64>) -> WindowStart {
    WindowStart { since: Some(since), ts_of }
}

/// Follow any receipted trim and fold newly appended bytes into `slot` (starting a cold fold at `cold_start`),
/// saving nothing: a caller that saves on its own interval calls [`save`] itself. Returns the ledger bytes folded.
pub fn fold_resumed_since<S: Checkpoint>(
    path: &Path, slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl ColdStart,
    fresh: impl FnOnce() -> S, each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    follow_trim(path, slot);
    ledger_fold(path, slot, cold_start, fresh, each)
}

/// Follow any receipted trim and fold the newly appended bytes into `slot` (a cold fold starts at `since`'s window),
/// saving nothing: a caller that saves on its own interval calls [`save`] itself. Returns the ledger bytes folded.
pub fn fold_resumed<S: Checkpoint>(
    path: &Path, slot: &mut Option<(LedgerCursor, S)>, since: Option<f64>,
    fresh: impl FnOnce() -> S, each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    fold_resumed_since(path, slot, window_start(since), fresh, each)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};

    /// The lines a fold saw.
    struct Seen(Vec<String>);

    impl Checkpoint for Seen {
        const KIND: &'static str = "seen";
        fn save(&self) -> Value {
            Value::Null
        }
        fn load(_doc: &Value) -> Option<Self> {
            None
        }
        fn rebase(&mut self, _dropped: u64) -> bool {
            true
        }
    }

    #[test]
    fn a_seek_that_fails_resets_the_cursor_and_folds_nothing_never_the_whole_ledger() {
        let dir = std::env::temp_dir().join(format!("fleet-infra-ledger-seekfail-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir(&dir).unwrap();
        let ledger = dir.join("proxy-usage.jsonl");
        let mut text = String::new();
        for i in 0..50_000u64 {
            text.push_str(&format!("{{\"ts\": {}, \"kind\": \"request\", \"pad\": \"{}\"}}\n", 1_000_000 + i, "x".repeat(40)));
        }
        std::fs::write(&ledger, &text).unwrap();
        let floor = 1_000_000.0 + 49_900.0;
        let mut slot: Option<(LedgerCursor, Seen)> = None;
        let before = SEEK_FAILURES.load(std::sync::atomic::Ordering::Relaxed);
        let broken = |_: &mut File, _: u64| -> io::Result<u64> { Err(io::Error::other("injected EIO")) };
        let got = ledger_fold(&ledger, &mut slot, broken, || Seen(Vec::new()), |s, _, l| s.0.push(l.to_owned()));
        let folded = got.as_ref().map_or(0, |n| *n);
        assert!(folded == 0, "a failed seek folded {folded} of {} bytes: it read the ledger from byte 0", text.len());
        assert!(got.is_err(), "a failed seek is the fold's error, never a whole read: {got:?}");
        assert!(slot.is_none(), "a failed seek leaves no cursor to resume");
        assert!(SEEK_FAILURES.load(std::sync::atomic::Ordering::Relaxed) > before, "a failed seek is counted");
        // The next fold seeks its window again and reads only it.
        let again = ledger_fold(&ledger, &mut slot, window_start(Some(floor)), || Seen(Vec::new()), |s, _, l| s.0.push(l.to_owned())).unwrap();
        assert!(again * 50 < text.len() as u64, "the next fold reads its window: {again} of {} B", text.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cold_fold_with_a_floor_starts_at_its_window_never_at_byte_zero() {
        let dir = std::env::temp_dir().join(format!("fleet-infra-ledger-resume-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir(&dir).unwrap();
        let ledger = dir.join("proxy-usage.jsonl");
        let mut text = String::new();
        for i in 0..200_000u64 {
            text.push_str(&format!("{{\"ts\": {}, \"kind\": \"request\", \"pad\": \"{}\"}}\n", 1_000_000 + i, "x".repeat(40)));
        }
        std::fs::write(&ledger, &text).unwrap();
        let ckpt = dir.join("seen.ckpt");
        let mut slot: Option<(LedgerCursor, Seen)> = None;
        let floor = 1_000_000.0 + 199_000.0;
        let folded = fold_kept(&ledger, &ckpt, &mut slot, Some(floor), || Seen(Vec::new()), |s, _, l| s.0.push(l.to_owned())).unwrap();
        let (_, seen) = slot.as_ref().unwrap();
        let first: Value = crate::json::decode(seen.0[0].as_bytes()).unwrap();
        assert!(first["ts"].as_f64().unwrap() <= floor, "the seek lands at or before the floor's row");
        assert!(seen.0.len() < 2_000, "a cold fold read {} rows of a window of 1000", seen.0.len());
        assert!(folded * 50 < text.len() as u64, "a cold fold read {folded} of {} bytes", text.len());
        assert!(seen.0.iter().any(|l| l.contains(&format!("\"ts\": {}", 1_000_000 + 199_000))), "the floor's own row is folded");
        // No floor is the old start: every byte.
        let mut whole: Option<(LedgerCursor, Seen)> = None;
        let all = fold_kept(&ledger, &dir.join("whole.ckpt"), &mut whole, None, || Seen(Vec::new()), |s, _, l| s.0.push(l.to_owned())).unwrap();
        assert_eq!(all, text.len() as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_rotated_segments_traverse_legacy_and_day_files_and_survive_unlink() {
        let dir = std::env::temp_dir().join(format!("fleet-infra-ledger-daily-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("proxy-usage.jsonl");
        let day15 = dir.join("proxy-usage-2026-12-15.jsonl");
        let day16 = dir.join("proxy-usage-2026-12-16.jsonl");
        let day17 = dir.join("proxy-usage-2026-12-17.jsonl");
        let t = |iso: &str| crate::time::UtcTimestamp::parse_rfc3339(iso).unwrap().as_unix_f64();

        let r1 = format!("{{\"ts\": {}, \"id\": \"legacy-1\"}}\n", t("2026-12-15T08:00:00Z"));
        let r2 = format!("{{\"ts\": {}, \"id\": \"d15-1\"}}\n", t("2026-12-15T23:50:00Z"));
        let r3 = format!("{{\"ts\": {}, \"id\": \"d16-1\"}}\n", t("2026-12-16T00:05:00Z"));
        std::fs::write(&ledger, &r1).unwrap();
        std::fs::write(&day15, &r2).unwrap();
        std::fs::write(&day16, &r3).unwrap();

        #[derive(Default)]
        struct Ids(Vec<String>);
        impl Checkpoint for Ids {
            const KIND: &'static str = "daily-ids";
            fn save(&self) -> Value { Value::Array(self.0.iter().map(|s| Value::String(s.clone())).collect()) }
            fn load(doc: &Value) -> Option<Self> {
                Some(Self(doc.as_array()?.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?))
            }
            fn rebase(&mut self, _dropped: u64) -> bool { true }
        }

        let ckpt = dir.join("daily-ids.ckpt");
        let mut slot: Option<(LedgerCursor, Ids)> = None;
        let folded1 = fold_kept(
            &ledger,
            &ckpt,
            &mut slot,
            Some(t("2026-12-15T00:00:00Z")),
            Ids::default,
            |s, _, line| {
                if let Ok(v) = crate::json::decode::<Value>(line.as_bytes()) {
                    if let Some(id) = v["id"].as_str() { s.0.push(id.to_owned()); }
                }
            },
        )
        .unwrap();
        assert_eq!(folded1, (r1.len() + r2.len() + r3.len()) as u64, "must fold legacy + day15 + day16");
        assert_eq!(slot.as_ref().unwrap().1.0, vec!["legacy-1", "d15-1", "d16-1"]);

        // Simulate retention unlinking legacy + expired day15, while new rows append to day16 and roll into day17.
        std::fs::remove_file(&ledger).unwrap();
        std::fs::remove_file(&day15).unwrap();
        let r4 = format!("{{\"ts\": {}, \"id\": \"d16-2\"}}\n", t("2026-12-16T23:59:00Z"));
        let r5 = format!("{{\"ts\": {}, \"id\": \"d17-1\"}}\n", t("2026-12-17T00:01:00Z"));
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&day16).unwrap().write_all(r4.as_bytes()).unwrap();
        std::fs::write(&day17, &r5).unwrap();

        // Reload checkpoint from disk (simulating resident restart) and resume without re-reading old rows.
        let mut resumed: Option<(LedgerCursor, Ids)> = load(&ckpt);
        assert!(resumed.is_some(), "checkpoint must reload");
        let folded2 = fold_kept(
            &ledger,
            &ckpt,
            &mut resumed,
            Some(t("2026-12-15T00:00:00Z")),
            Ids::default,
            |s, _, line| {
                if let Ok(v) = crate::json::decode::<Value>(line.as_bytes()) {
                    if let Some(id) = v["id"].as_str() { s.0.push(id.to_owned()); }
                }
            },
        )
        .unwrap();
        assert_eq!(folded2, (r4.len() + r5.len()) as u64, "resume across unlink + midnight must fold ONLY new bytes");
        assert_eq!(resumed.as_ref().unwrap().1.0, vec!["legacy-1", "d15-1", "d16-1", "d16-2", "d17-1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cold_start_with_floor_skips_older_daily_files() {
        let dir = std::env::temp_dir().join(format!("fleet-infra-ledger-skipday-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("proxy-usage.jsonl");
        let t = |iso: &str| crate::time::UtcTimestamp::parse_rfc3339(iso).unwrap().as_unix_f64();

        let pad = "x".repeat(200);
        let mut old_text = String::new();
        for i in 0..2_000u64 {
            old_text.push_str(&format!("{{\"ts\": {}, \"id\": \"old-{i}\", \"pad\": \"{pad}\"}}\n", t("2026-12-10T00:00:00Z") + i as f64));
        }
        std::fs::write(dir.join("proxy-usage-2026-12-10.jsonl"), &old_text).unwrap();
        let d16_row = format!("{{\"ts\": {}, \"id\": \"today-1\"}}\n", t("2026-12-16T12:00:00Z"));
        std::fs::write(dir.join("proxy-usage-2026-12-16.jsonl"), &d16_row).unwrap();

        let ckpt = dir.join("skip.ckpt");
        let mut slot: Option<(LedgerCursor, Seen)> = None;
        let folded = fold_kept(
            &ledger,
            &ckpt,
            &mut slot,
            Some(t("2026-12-16T11:00:00Z")),
            || Seen(Vec::new()),
            |s, _, line| s.0.push(line.to_owned()),
        )
        .unwrap();
        assert_eq!(folded, d16_row.len() as u64, "must skip 2026-12-10 completely and only read 2026-12-16");
        assert_eq!(slot.as_ref().unwrap().1.0.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    struct Guard(PathBuf);

    impl Guard {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("g5resume-hard-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            pace_this_thread(0.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ledger_fold_rejects_non_regular_files_and_tiny_pace_does_not_panic() {
        let dir = Guard::new();
        let mut slot: Option<(LedgerCursor, usize)> = None;
        let err = fold(&dir.0, &mut slot, || 0usize, |n, _, _| *n += 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let path = dir.0.join("paced.jsonl");
        let payload = "a\n".repeat(150_000);
        std::fs::write(&path, &payload).unwrap();
        pace_this_thread(1e-30);
        let folded = fold(&path, &mut slot, || 0usize, |n, _, _| *n += 1).unwrap();
        assert_eq!(folded, payload.len() as u64);
        assert_eq!(slot.as_ref().map(|(_, n)| *n), Some(150_000));
    }
}
