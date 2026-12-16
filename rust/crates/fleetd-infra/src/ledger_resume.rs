//! Resumable, paced, trim-following folds of append-only JSONL ledgers (gen3 `ledger_resume.rs`, ca9f0e07 + d3028dd9).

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
/// A fresh fold's seek to its window (gen3 proxyusage.seek_offset_stream's grain, 64 KiB; at most 64 lines read per probe).
const SEEK_GRAIN: u64 = 64 << 10;
const SEEK_PROBE: usize = 64;
const MAX_CKPT_BYTES: u64 = 64 << 20;
const TRIM_RECEIPT: &str = ".trim.json";

/// Where an append-only ledger was last folded to: device, inode, offset after last whole line, file size then,
/// and 64-byte FNV-1a hashes of the file head and the window ending at offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LedgerCursor { dev: u64, ino: u64, offset: u64, size: u64, head: u64, tail: u64 }

thread_local! { static PACE_MB_S: Cell<f64> = const { Cell::new(0.0) }; }

/// Window seeks that failed on an I/O error in this process: each reset its fold's cursor and folded nothing (12-07).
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
    cold_start: impl FnOnce(&mut File, u64) -> io::Result<u64>,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    fold_lines(path, slot, cold_start, fresh, each, u64::MAX).map(|(bytes, _)| bytes)
}

fn fold_lines<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl FnOnce(&mut File, u64) -> io::Result<u64>,
    fresh: impl FnOnce() -> S,
    mut each: impl FnMut(&mut S, u64, &str),
    max_bytes: u64,
) -> io::Result<(u64, Vec<u8>)> {
    let result = (|| {
        let mut file = open_no_follow(path, OpenOptions::new().read(true), true)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        let too_big = || io::Error::new(io::ErrorKind::InvalidData, format!("ledger exceeds {max_bytes} bytes"));
        if meta.len() > max_bytes { return Err(too_big()); }
        let resumes = slot.as_ref().is_some_and(|(c, _)| {
            c.dev == meta.dev()
                && c.ino == meta.ino()
                && meta.len() >= c.size
                && meta.len() >= c.offset
                && window_hash(&file, c.offset.min(WINDOW_BYTES)) == Some(c.head)
                && window_hash(&file, c.offset) == Some(c.tail)
        });
        if !resumes {
            // A cold start that cannot read is never a fold from byte 0 (12-07: the class that read the 2 GB proxy-usage
            // ledger whole on the bones clock): the cursor is reset, the reason said on stderr and counted, nothing is
            // folded, and the next fold seeks its window again.
            let start = match cold_start(&mut file, meta.len()) {
                Ok(start) => start.min(meta.len()),
                Err(e) => {
                    let n = SEEK_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    eprintln!("ledger_resume: {}: the window seek failed ({e}; {n} in this process); the cursor is reset and nothing is folded", path.display());
                    return Err(io::Error::new(e.kind(), format!("the window seek of {} failed: {e}", path.display())));
                }
            };
            *slot = Some((LedgerCursor { dev: meta.dev(), ino: meta.ino(), offset: start, size: 0, head: 0, tail: 0 }, fresh()));
        }
        let Some((cursor, state)) = slot.as_mut() else { return Ok((0, Vec::new())) };
        file.seek(SeekFrom::Start(cursor.offset))?;
        // Bound even a growing, unterminated line. One extra byte distinguishes overflow from EOF.
        let limit = (max_bytes - cursor.offset).saturating_add(1);
        let mut reader = BufReader::with_capacity(BUF_BYTES, std::io::Read::take(&file, limit));
        let mut raw = Vec::new();
        let pace = PACE_MB_S.with(Cell::get);
        let (started, mut folded, mut checked) = (Instant::now(), 0u64, 0u64);
        loop {
            raw.clear();
            let n = reader.read_until(b'\n', &mut raw)?;
            if n as u64 > max_bytes - cursor.offset { return Err(too_big()); }
            if n == 0 || !raw.ends_with(b"\n") { break; }
            let line_at = cursor.offset;
            cursor.offset += n as u64;
            folded += n as u64;
            let line = raw[..raw.len() - 1].strip_suffix(b"\r").unwrap_or(&raw[..raw.len() - 1]);
            if let Ok(text) = std::str::from_utf8(line) { each(state, line_at, text); }
            if pace > 0.0 && folded - checked >= PACE_CHUNK_BYTES {
                checked = folded;
                if let Ok(due) = Duration::try_from_secs_f64(folded as f64 / (pace * 1_048_576.0)) {
                    if let Some(wait) = due.checked_sub(started.elapsed()) { std::thread::sleep(wait); }
                }
            }
        }
        cursor.size = file.metadata()?.len();
        cursor.head = window_hash(&file, cursor.offset.min(WINDOW_BYTES)).unwrap_or(0);
        cursor.tail = window_hash(&file, cursor.offset).unwrap_or(0);
        Ok((folded, raw))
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
    fold_lines(path, slot, |_, _| Ok(0), fresh, each, max_bytes).map(|(_, tail)| tail)
}

/// Fold the bytes appended to `path` since `slot`'s cursor into its state, each whole line once, with no checkpoint on
/// disk: a reader's own held fold (gen3 ledgerfile.Fold). A replaced or rewritten file (its inode, size or the 64-byte
/// windows at its head and cursor moved) is folded again from byte 0 into a `fresh` state; an error leaves the slot empty.
/// Returns the number of bytes folded in this call.
pub fn fold<S>(
    path: &Path,
    slot: &mut Option<(LedgerCursor, S)>,
    fresh: impl FnOnce() -> S,
    each: impl FnMut(&mut S, u64, &str),
) -> io::Result<u64> {
    ledger_fold(path, slot, |_, _| Ok(0), fresh, each)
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
    for (k, v) in [("dev", c.dev), ("ino", c.ino), ("offset", c.offset), ("size", c.size), ("head", c.head), ("tail", c.tail)] {
        m.insert(k.into(), Value::String(format!("{v:x}")));
    }
    Value::Object(m)
}

fn cursor_of(v: &Value) -> Option<LedgerCursor> {
    let m = v.as_object()?;
    Some(LedgerCursor {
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
    *c = LedgerCursor { dev: meta.dev(), ino: meta.ino(), offset, size: offset, head, tail };
}

/// Follow any receipted trim, fold newly appended bytes (starting a cold fold at `cold_start(&mut file, size)`),
/// run `after_fold` on the state (e.g. window prune) BEFORE persisting the checkpoint when the cursor moved.
pub fn fold_kept_since<S: Checkpoint>(
    path: &Path, ckpt: &Path, slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl FnOnce(&mut File, u64) -> io::Result<u64>, fresh: impl FnOnce() -> S,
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
pub fn window_start(since: Option<f64>) -> impl FnOnce(&mut File, u64) -> io::Result<u64> {
    move |file, size| match since {
        Some(since) => {
            let ts = |raw: &[u8]| crate::json::decode::<serde_json::Value>(raw).ok()?["ts"].as_f64().filter(|t| t.is_finite());
            crate::tail::seek_since(file, size, since, SEEK_GRAIN, SEEK_PROBE, ts)
        }
        None => Ok(0),
    }
}

/// Follow any receipted trim and fold newly appended bytes into `slot` (starting a cold fold at `cold_start`),
/// saving nothing: a caller that saves on its own interval calls [`save`] itself. Returns the ledger bytes folded.
pub fn fold_resumed_since<S: Checkpoint>(
    path: &Path, slot: &mut Option<(LedgerCursor, S)>,
    cold_start: impl FnOnce(&mut File, u64) -> io::Result<u64>,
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

    /// 12-07: a seek that hits an I/O error must not fall back to a silent fold of the whole ledger from byte 0 (the class
    /// that read the 2 GB proxy-usage ledger whole on the bones clock): the fold resets its cursor, says why on stderr and
    /// in a counter, folds nothing, and the next fold seeks its window again.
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

    /// 12-06: gen5's first start on the hub estate folded the 2 GB proxy-usage ledger from byte 0 (usagefold.rs
    /// fold_minutes, proxywall.rs WallPass), paced at 8 MiB/s, where gen3 seeks a cold fold to its window first
    /// (fleetd/proxyusage.py Usage._seek_on_reset, seek_offset_stream). A cold fold with a floor reads only the rows at or
    /// past it, and far fewer bytes than the record holds.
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
