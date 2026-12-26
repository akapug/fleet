
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::settings::products::Product;
use crate::store_obs;
use crate::store_cmd_argv::ParsedArgs;
use crate::time;

const FIRE_LOG_DIR: &str = "inject.fire_log_dir";
const WHISPERS_WINDOW_H: &str = "console.whispers_window_h";

/// `firelog.seat_key`: `[^A-Za-z0-9._-]` -> `_`, then `lstrip(".")`, `or "_unnamed"`.
fn seat_key(seat: &str) -> String {
    let cleaned: String = seat
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .to_string();
    if cleaned.is_empty() {
        "_unnamed".to_string()
    } else {
        cleaned
    }
}

/// `firelog.log_dir`: the setting with `{global}` -> the state root and a leading `~` expanded;
/// default `{global}/.state/whisper-fires`.
fn log_dir(state_root: &Path, settings: &Product, now: f64) -> PathBuf {
    let raw = settings
        .resolve(FIRE_LOG_DIR, None, now)
        .ok()
        .and_then(|r| r.value.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "{global}/.state/whisper-fires".to_string());
    PathBuf::from(store_obs::expanduser(&raw.replace(
        "{global}",
        &state_root.display().to_string(),
    )))
}

/// `firelog._logs(since, seat_key)`: [(seat key, [paths])] — each seat's `.jsonl.1` then `.jsonl`, files last written before `since` skipped unread.
fn log_files(dir: &Path, since: f64, seat_key_want: Option<&str>) -> Vec<(String, Vec<PathBuf>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".jsonl") { Some(n) } else { None }
        })
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let key = name[..name.len() - ".jsonl".len()].to_string();
        if seat_key_want.is_some_and(|want| key != want) {
            continue;
        }
        let mut paths = Vec::new();
        for suffix in [".1", ""] {
            let path = dir.join(format!("{name}{suffix}"));
            let fresh = std::fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.file_type().is_file())
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_secs_f64() >= since);
            if fresh {
                paths.push(path);
            } else {
                evict_path(&path);
            }
        }
        out.push((key, paths));
    }
    out
}

type Row = Map<String, Value>;

fn row_f64(row: &Row, key: &str) -> f64 {
    row.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn row_str<'a>(row: &'a Row, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn val_u64(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn val_str<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn id_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

const HELD_MAX_FILES: usize = 256;
const HELD_MAX_BYTES: usize = 16 << 20;
const WHISPER_TAIL_HASH_BYTES: usize = 4096;
const WHISPER_SEEK_GRAIN: u64 = 64 << 10;
const WHISPER_SEEK_PROBE_CHUNK: usize = 16 << 10;
const WHISPER_SEEK_STRIDES: [u64; 6] = [0, 16 << 10, 64 << 10, 256 << 10, 1 << 20, 2 << 20];
const WHISPER_SEEK_MARGIN_S: f64 = 60.0;

type TimedRow = (f64, Row);

#[derive(Default)]
struct HeldCache {
    files: HashMap<PathBuf, HeldFile>,
    tick: u64,
    bytes: usize,
}

impl HeldCache {
    fn remove(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_to_limits(&mut self) {
        while self.files.len() > HELD_MAX_FILES || self.bytes > HELD_MAX_BYTES {
            let Some(oldest) = self
                .files
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

struct HeldFile {
    stamp: fleetd_infra::filecache::FileStamp,
    covered_from: f64,
    offset: u64,
    file_len: u64,
    offset_tail_sha256: [u8; 32],
    file_tail_sha256: [u8; 32],
    rows: Vec<TimedRow>,
    trailing: Option<TimedRow>,
    last_used: u64,
    approx_bytes: usize,
}

struct ParsedChunk {
    rows: Vec<TimedRow>,
    trailing: Option<TimedRow>,
    complete_bytes: u64,
}

static HELD: OnceLock<Mutex<HeldCache>> = OnceLock::new();

fn held_cache() -> &'static Mutex<HeldCache> {
    HELD.get_or_init(|| Mutex::new(HeldCache::default()))
}

fn evict_path(path: &Path) {
    if let Some(lock) = HELD.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    }
}

fn whisper_value_bytes(v: &Value) -> usize {
    match v {
        Value::String(s) => s.capacity(),
        Value::Array(arr) => arr
            .capacity()
            .saturating_mul(std::mem::size_of::<Value>())
            .saturating_add(arr.iter().map(whisper_value_bytes).sum::<usize>()),
        Value::Object(map) => whisper_row_bytes(map),
        _ => 0,
    }
}

fn whisper_row_bytes(row: &Row) -> usize {
    row.len()
        .saturating_mul(std::mem::size_of::<(String, Value)>())
        .saturating_add(
            row.iter()
                .map(|(k, v)| k.capacity().saturating_add(whisper_value_bytes(v)))
                .sum::<usize>(),
        )
}

fn held_entry_bytes(path: &Path, rows: &[TimedRow], rows_cap: usize, trailing: &Option<TimedRow>) -> usize {
    let mut n = std::mem::size_of::<(PathBuf, HeldFile)>()
        .saturating_add(path.as_os_str().len())
        .saturating_add(rows_cap.saturating_mul(std::mem::size_of::<TimedRow>()));
    for (_, r) in rows {
        n = n.saturating_add(whisper_row_bytes(r));
    }
    if let Some((_, r)) = trailing {
        n = n.saturating_add(whisper_row_bytes(r));
    }
    n
}

fn meta_stamp(meta: &std::fs::Metadata) -> (fleetd_infra::filecache::FileStamp, bool) {
    fleetd_infra::filecache::meta_stamp(meta)
}

fn read_tail_sha256(file: &mut std::fs::File, end_offset: u64) -> std::io::Result<[u8; 32]> {
    if end_offset == 0 {
        return Ok(fleetd_infra::crypto::sha256(&[&[]]));
    }
    let tail_len = usize::try_from(end_offset.min(WHISPER_TAIL_HASH_BYTES as u64))
        .unwrap_or(WHISPER_TAIL_HASH_BYTES);
    let start = end_offset.saturating_sub(tail_len as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0u8; WHISPER_TAIL_HASH_BYTES];
    file.read_exact(&mut buf[..tail_len])?;
    Ok(fleetd_infra::crypto::sha256(&[&buf[..tail_len]]))
}

/// Fast extractor for `"t": <unix_seconds>` on one JSONL fire-log line without full JSON parse.
fn find_whisper_t(buf: &[u8]) -> Option<f64> {
    const NEEDLE: &[u8] = b"\"t\":";
    let mut pos = 0usize;
    while pos + NEEDLE.len() <= buf.len() {
        let rel = buf[pos..].windows(NEEDLE.len()).position(|w| w == NEEDLE)?;
        let idx = pos + rel;
        pos = idx + NEEDLE.len();
        if idx > 0 && buf[idx - 1] == b'\\' {
            continue;
        }
        let mut i = pos;
        while i < buf.len() && matches!(buf[i], b' ' | b'\t') {
            i += 1;
        }
        let start = i;
        while i < buf.len()
            && matches!(buf[i], b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E')
        {
            i += 1;
        }
        if i > start {
            if let Ok(s) = std::str::from_utf8(&buf[start..i]) {
                if let Ok(v) = s.parse::<f64>() {
                    if v.is_finite() && v > 1_000_000_000.0 {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn probe_whisper_ts(file: &mut std::fs::File, offset: u64, limit: u64) -> Option<(f64, u64)> {
    let mut buf = [0u8; WHISPER_SEEK_PROBE_CHUNK];
    for &stride in &WHISPER_SEEK_STRIDES {
        let pos = offset.saturating_add(stride);
        if pos >= limit {
            break;
        }
        let Ok(n) = fleetd_infra::fs::read_bounded_at(file, pos, limit, &mut buf) else {
            return None;
        };
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        let (line_start, line_slice) = if pos > 0 {
            match slice.iter().position(|&b| b == b'\n') {
                Some(nl) if nl + 1 < slice.len() => (pos + nl as u64 + 1, &slice[nl + 1..]),
                _ => continue,
            }
        } else {
            (0, slice)
        };
        let end = line_slice.iter().position(|&b| b == b'\n').unwrap_or(line_slice.len());
        if let Some(ts) = find_whisper_t(&line_slice[..end]) {
            return Some((ts, line_start));
        }
    }
    None
}

/// Gallop backwards from `limit` in powers of `WHISPER_SEEK_GRAIN` and bisect with bounded 16 KiB
/// probes to find a line boundary at or before the first row with `t >= target`.
/// Returns 0 for small files or when timestamps cannot be located.
fn seek_whisper_since(file: &mut std::fs::File, limit: u64, target: f64) -> u64 {
    if limit <= WHISPER_SEEK_GRAIN || !target.is_finite() || target <= 0.0 {
        return 0;
    }
    let mut step = WHISPER_SEEK_GRAIN;
    let mut hi = limit;
    let lo;
    loop {
        let cand = limit.saturating_sub(step);
        if let Some((ts, found_at)) = probe_whisper_ts(file, cand, limit) {
            if ts < target {
                lo = found_at.min(hi);
                break;
            }
            if found_at < hi {
                hi = found_at;
            }
        }
        if cand == 0 {
            return 0;
        }
        step = step.saturating_mul(2);
    }
    let mut lo = lo;
    while hi.saturating_sub(lo) > WHISPER_SEEK_GRAIN {
        let mid = lo + (hi - lo) / 2;
        match probe_whisper_ts(file, mid, limit) {
            Some((ts, found_at)) if ts < target => {
                lo = if found_at < hi { mid.max(found_at) } else { mid };
            }
            _ => hi = mid,
        }
    }
    if lo == 0 {
        return 0;
    }
    let mut prev = [0u8; 1];
    if fleetd_infra::fs::read_bounded_at(file, lo - 1, lo, &mut prev).ok() == Some(1) && prev[0] == b'\n' {
        return lo.min(limit);
    }
    let mut scan = [0u8; 4096];
    let mut pos = lo;
    while pos < limit {
        let Ok(n) = fleetd_infra::fs::read_bounded_at(file, pos, limit, &mut scan) else {
            return 0;
        };
        if n == 0 {
            break;
        }
        if let Some(nl) = scan[..n].iter().position(|&b| b == b'\n') {
            return (pos + nl as u64 + 1).min(limit);
        }
        pos += n as u64;
    }
    0
}

/// Non-blocking heap census reading for the bounded incremental fire-log cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let base = fleetd_infra::heap::Reading::new(
        "store.whispers.files",
        "store_whispers.rs:HELD",
        "HELD_MAX_FILES",
    )
    .bound(HELD_MAX_FILES)
    .bound_bytes(HELD_MAX_BYTES as u64);
    let reading = match HELD.get() {
        Some(lock) => base.read(lock, |r, cache| {
            r.entries(cache.files.len()).bytes(cache.bytes as u64)
        }),
        None => base.entries(0).bytes(0),
    };
    vec![reading]
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct ReadMetrics {
    bytes_read: u64,
    lines_parsed: u64,
}

fn parse_chunk(chunk: &[u8], metrics: &mut ReadMetrics) -> ParsedChunk {
    let complete_end = chunk.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut rows = Vec::new();
    for raw in chunk[..complete_end].split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(raw);
        if line.trim().is_empty() {
            continue;
        }
        metrics.lines_parsed += 1;
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&line) {
            rows.push((row_f64(&map, "t"), map));
        }
    }
    let tail = &chunk[complete_end..];
    let trailing = if tail.is_empty() {
        None
    } else {
        let line = String::from_utf8_lossy(tail);
        if line.trim().is_empty() {
            None
        } else {
            metrics.lines_parsed += 1;
            serde_json::from_str::<Value>(&line).ok().and_then(|v| match v {
                Value::Object(map) => Some((row_f64(&map, "t"), map)),
                _ => None,
            })
        }
    };
    ParsedChunk {
        rows,
        trailing,
        complete_bytes: complete_end as u64,
    }
}

fn push_matching(entry: &HeldFile, since: f64, out: &mut Vec<Row>) {
    for (t, row) in &entry.rows {
        if *t >= since {
            out.push(row.clone());
        }
    }
    if let Some((t, row)) = &entry.trailing {
        if *t >= since {
            out.push(row.clone());
        }
    }
}

fn read_held_file(path: &Path, since: f64, out: &mut Vec<Row>, metrics: &mut ReadMetrics) {
    enum Plan {
        Cold,
        VerifyUnchanged {
            stamp: fleetd_infra::filecache::FileStamp,
            file_len: u64,
            file_tail_sha256: [u8; 32],
        },
        Append {
            dev: u64,
            ino: u64,
            offset: u64,
            offset_tail_sha256: [u8; 32],
        },
    }

    for attempt in 0..2 {
        let Ok(smeta) = std::fs::symlink_metadata(path) else {
            evict_path(path);
            return;
        };
        if !smeta.file_type().is_file() {
            evict_path(path);
            return;
        }
        let (sstamp, settled) = meta_stamp(&smeta);
        let slen = sstamp.len;
        if slen == 0 {
            evict_path(path);
            return;
        }

        let plan = {
            let mut guard = held_cache().lock().unwrap_or_else(|p| p.into_inner());
            let mut settled_hit = false;
            let mut next_plan = Plan::Cold;
            if let Some(entry) = guard.files.get(path) {
                let same_stamp = entry.stamp == sstamp
                    && entry.file_len == slen
                    && entry.covered_from <= since;
                if same_stamp && settled {
                    settled_hit = true;
                } else if same_stamp && attempt == 0 {
                    next_plan = Plan::VerifyUnchanged {
                        stamp: entry.stamp,
                        file_len: entry.file_len,
                        file_tail_sha256: entry.file_tail_sha256,
                    };
                } else if attempt == 0
                    && entry.stamp.dev == sstamp.dev
                    && entry.stamp.ino == sstamp.ino
                    && slen > entry.file_len
                    // A restore can grow the same inode without disturbing the old boundary.
                    && (sstamp.mtime, sstamp.mtime_nsec) >= (entry.stamp.mtime, entry.stamp.mtime_nsec)
                    && entry.covered_from <= since
                {
                    next_plan = Plan::Append {
                        dev: entry.stamp.dev,
                        ino: entry.stamp.ino,
                        offset: entry.offset,
                        offset_tail_sha256: entry.offset_tail_sha256,
                    };
                }
            }
            if settled_hit {
                guard.tick = guard.tick.saturating_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.files.get_mut(path) {
                    entry.last_used = tick;
                    push_matching(entry, since, out);
                    return;
                }
            }
            next_plan
        };

        let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true) else {
            evict_path(path);
            return;
        };
        let Ok(fmeta) = file.metadata() else {
            evict_path(path);
            return;
        };
        if !fmeta.is_file() {
            evict_path(path);
            return;
        }
        let (fstamp, _) = meta_stamp(&fmeta);
        let (fdev, fino, flen) = (fstamp.dev, fstamp.ino, fstamp.len);
        if flen == 0 {
            evict_path(path);
            return;
        }

        if let Plan::VerifyUnchanged {
            stamp,
            file_len,
            file_tail_sha256,
        } = plan
        {
            if fstamp == stamp
                && flen == file_len
                && read_tail_sha256(&mut file, flen).ok() == Some(file_tail_sha256)
            {
                let mut guard = held_cache().lock().unwrap_or_else(|p| p.into_inner());
                let same = guard.files.get(path).is_some_and(|e| {
                    e.stamp == stamp
                        && e.file_len == file_len
                        && e.file_tail_sha256 == file_tail_sha256
                        && e.covered_from <= since
                });
                if same {
                    guard.tick = guard.tick.saturating_add(1);
                    let tick = guard.tick;
                    if let Some(entry) = guard.files.get_mut(path) {
                        entry.last_used = tick;
                        push_matching(entry, since, out);
                        return;
                    }
                }
            }
            // File changed inside racy window (or entry evicted concurrently): fall through to cold seek.
        } else if let Plan::Append {
            dev: edev,
            ino: eino,
            offset: eoff,
            offset_tail_sha256: expected_tail,
        } = plan
        {
            if fdev == edev
                && fino == eino
                && fstamp == sstamp
                && read_tail_sha256(&mut file, eoff).ok() == Some(expected_tail)
            {
                if eoff > 0 && file.seek(SeekFrom::Start(eoff)).is_err() {
                    evict_path(path);
                    return;
                }
                let to_read = flen.saturating_sub(eoff);
                let mut buf = Vec::with_capacity(usize::try_from(to_read.min(4 << 20)).unwrap_or(0));
                if (&file).take(to_read).read_to_end(&mut buf).is_err() {
                    evict_path(path);
                    return;
                }
                metrics.bytes_read += buf.len() as u64;
                if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                    fleetd_infra::fs::fadvise_dontneed_range(&file, eoff, buf.len() as u64);
                }
                let ParsedChunk {
                    rows: new_rows,
                    trailing,
                    complete_bytes: complete_delta,
                } = parse_chunk(&buf, metrics);
                let new_offset = eoff + complete_delta;
                let new_file_len = eoff + buf.len() as u64;
                let new_offset_tail = if new_offset == eoff {
                    Some(expected_tail)
                } else {
                    read_tail_sha256(&mut file, new_offset).ok()
                };
                let new_file_tail = if new_file_len == new_offset {
                    new_offset_tail
                } else {
                    read_tail_sha256(&mut file, new_file_len).ok()
                };
                let still_same = std::fs::symlink_metadata(path).ok().is_some_and(|m| {
                    m.file_type().is_file() && {
                        let (s2, _) = meta_stamp(&m);
                        s2 == fstamp
                    }
                });

                let mut guard = held_cache().lock().unwrap_or_else(|p| p.into_inner());
                guard.tick = guard.tick.saturating_add(1);
                let tick = guard.tick;
                let mut updated_delta: Option<(usize, usize)> = None;
                let mut evict_after = false;
                let mut done = false;
                if let Some(entry) = guard.files.get_mut(path) {
                    if entry.stamp.dev == fdev
                        && entry.stamp.ino == fino
                        && entry.offset == eoff
                        && entry.offset_tail_sha256 == expected_tail
                        && entry.covered_from <= since
                    {
                        if let (Some(off_sha), Some(file_sha)) = (new_offset_tail, new_file_tail) {
                            let old_b = entry.approx_bytes;
                            entry.rows.extend(new_rows);
                            entry.trailing = trailing;
                            entry.offset = new_offset;
                            entry.file_len = new_file_len;
                            entry.stamp = fstamp;
                            entry.offset_tail_sha256 = off_sha;
                            entry.file_tail_sha256 = file_sha;
                            entry.last_used = tick;
                            let new_b = held_entry_bytes(
                                path,
                                &entry.rows,
                                entry.rows.capacity(),
                                &entry.trailing,
                            );
                            entry.approx_bytes = new_b;
                            updated_delta = Some((old_b, new_b));
                            push_matching(entry, since, out);
                            if !still_same || new_b > HELD_MAX_BYTES {
                                evict_after = true;
                            }
                            done = true;
                        }
                    } else if entry.stamp.dev == fdev
                        && entry.stamp.ino == fino
                        && entry.file_len >= new_file_len
                        && entry.covered_from <= since
                    {
                        entry.last_used = tick;
                        push_matching(entry, since, out);
                        done = true;
                    }
                }
                if let Some((old_b, new_b)) = updated_delta {
                    guard.bytes = guard.bytes.saturating_sub(old_b).saturating_add(new_b);
                }
                if evict_after {
                    guard.remove(path);
                }
                guard.evict_to_limits();
                if done {
                    return;
                }
                continue;
            }
            // Tail hash mismatch (in-place prefix rewrite) or inode/size change: fall through to cold seek.
        }

        // Cold / rotation / tamper / wider-window path: seek backwards to `since - WHISPER_SEEK_MARGIN_S`.
        let target = since - WHISPER_SEEK_MARGIN_S;
        let seek_off = seek_whisper_since(&mut file, flen, target);
        if file.seek(SeekFrom::Start(seek_off)).is_err() {
            evict_path(path);
            return;
        }
        let to_read = flen.saturating_sub(seek_off);
        let mut buf = Vec::with_capacity(usize::try_from(to_read.min(4 << 20)).unwrap_or(0));
        if (&file).take(to_read).read_to_end(&mut buf).is_err() {
            evict_path(path);
            return;
        }
        metrics.bytes_read += buf.len() as u64;
        if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed_range(&file, seek_off, buf.len() as u64);
        }
        let ParsedChunk {
            rows: mut new_rows,
            trailing,
            complete_bytes: complete_delta,
        } = parse_chunk(&buf, metrics);
        let new_offset = seek_off + complete_delta;
        let new_file_len = seek_off + buf.len() as u64;
        let covered_from = if seek_off == 0 {
            f64::NEG_INFINITY
        } else {
            new_rows.retain(|(t, _)| *t >= target);
            new_rows.shrink_to_fit();
            since
        };
        for (t, row) in &new_rows {
            if *t >= since {
                out.push(row.clone());
            }
        }
        if let Some((t, row)) = &trailing {
            if *t >= since {
                out.push(row.clone());
            }
        }
        let still_same = std::fs::symlink_metadata(path).ok().is_some_and(|m| {
            m.file_type().is_file() && {
                let (s2, _) = meta_stamp(&m);
                s2 == fstamp
            }
        });
        if !still_same {
            evict_path(path);
            return;
        }
        let Ok(offset_tail_sha256) = read_tail_sha256(&mut file, new_offset) else {
            evict_path(path);
            return;
        };
        let Ok(file_tail_sha256) = (if new_file_len == new_offset {
            Ok(offset_tail_sha256)
        } else {
            read_tail_sha256(&mut file, new_file_len)
        }) else {
            evict_path(path);
            return;
        };
        let approx_bytes = held_entry_bytes(path, &new_rows, new_rows.capacity(), &trailing);
        let mut guard = held_cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(path);
        if approx_bytes <= HELD_MAX_BYTES {
            guard.tick = guard.tick.saturating_add(1);
            let tick = guard.tick;
            let entry = HeldFile {
                stamp: fstamp,
                covered_from,
                offset: new_offset,
                file_len: new_file_len,
                offset_tail_sha256,
                file_tail_sha256,
                rows: new_rows,
                trailing,
                last_used: tick,
                approx_bytes,
            };
            guard.bytes = guard.bytes.saturating_add(approx_bytes);
            guard.files.insert(path.to_path_buf(), entry);
            guard.evict_to_limits();
        }
        return;
    }
}

/// `firelog.read(since, seat)`: `{seat: [line,...]}` for lines at/after `since`, oldest first, each seat's rotation before its live file.
fn read_log(dir: &Path, since: f64, seat: Option<&str>) -> BTreeMap<String, Vec<Row>> {
    read_log_measured(dir, since, seat).0
}

fn read_log_measured(
    dir: &Path,
    since: f64,
    seat: Option<&str>,
) -> (BTreeMap<String, Vec<Row>>, ReadMetrics) {
    let want = seat.map(seat_key);
    let mut out: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    let mut metrics = ReadMetrics::default();
    for (key, paths) in log_files(dir, since, want.as_deref()) {
        let mut rows = Vec::new();
        for path in paths {
            read_held_file(&path, since, &mut rows, &mut metrics);
        }
        if !rows.is_empty() {
            out.insert(key, rows);
        }
    }
    (out, metrics)
}

/// `_hours(raw)`: a positive number of hours, else `console.whispers_window_h` (default 24 on
/// any read failure); a non-positive or unparsable --hours answers None (the rc-2 refusal).
fn hours_of(raw: Option<&str>, settings: &Product, now: f64) -> Option<f64> {
    match raw {
        None => Some(
            settings
                .resolve(WHISPERS_WINDOW_H, None, now)
                .ok()
                .and_then(|r| r.value.as_f64())
                .unwrap_or(24.0),
        ),
        Some(s) => s.trim().parse::<f64>().ok().filter(|h| h.is_finite() && *h > 0.0),
    }
}

fn withheld_ids(row: &Row, why: &str) -> Vec<String> {
    row.get("withheld")
        .and_then(|w| w.get(why))
        .and_then(Value::as_array)
        .map(|ids| ids.iter().map(id_text).collect())
        .unwrap_or_default()
}

fn withheld_n(row: &Row, why: &str, ids_len: usize) -> usize {
    row.get("n")
        .and_then(|n| n.get(why))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_f64().map(|f| f as usize))
        })
        .unwrap_or(ids_len)
}

fn fired_text(row: &Row) -> String {
    let fired: Vec<String> = row
        .get("fired")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().map(id_text).collect())
        .unwrap_or_default();
    if fired.is_empty() {
        "(nothing fired)".to_string()
    } else {
        fired.join(", ")
    }
}

fn withheld_text(row: &Row) -> String {
    let mut parts: Vec<String> = Vec::new();
    for why in ["budget", "cap", "cooled", "static"] {
        let ids = withheld_ids(row, why);
        if ids.is_empty() {
            continue;
        }
        let n = withheld_n(row, why, ids.len());
        let mut shown = ids.join(", ");
        if n > ids.len() {
            let _ = write!(shown, " (+{} more)", n - ids.len());
        }
        parts.push(format!("{why} {n}: {shown}"));
    }
    if parts.is_empty() {
        "nothing withheld".to_string()
    } else {
        parts.join("; ")
    }
}

fn is_check(row: &Row) -> bool {
    row_str(row, "kind") == Some("check")
}

/// `_turn_rows`/`_check_rows`: (seat, t, row) sorted by (seat, t); only the wanted kind.
fn sorted_rows<'a>(
    by_seat: &'a BTreeMap<String, Vec<Row>>,
    seat: Option<&str>,
    want_check: bool,
) -> Vec<(&'a str, f64, &'a Row)> {
    let mut out = Vec::new();
    for (key, rows) in by_seat {
        if seat.is_some_and(|s| key != s) {
            continue;
        }
        for row in rows {
            if is_check(row) == want_check {
                out.push((key.as_str(), row_f64(row, "t"), row));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(b.0).then(a.1.total_cmp(&b.1)));
    out
}

fn row_turn(row: &Row) -> String {
    match row.get("turn") {
        None | Some(Value::Null) => "-".to_string(),
        Some(v) => id_text(v),
    }
}

/// `render_turns(by_seat, seat, limit)`.
fn render_turns(
    by_seat: &BTreeMap<String, Vec<Row>>,
    seat: Option<&str>,
    limit: Option<usize>,
) -> Vec<String> {
    let mut rows = sorted_rows(by_seat, seat, false);
    if let Some(n) = limit.filter(|&n| rows.len() > n) {
        rows = rows.split_off(rows.len() - n);
    }
    if rows.is_empty() {
        return vec![
            "fleet store whispers: no turns in the window (inject.fire_log writes one line a turn when on)"
                .to_string(),
        ];
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<&str> = None;
    for (key, _t, row) in &rows {
        if cur != Some(*key) {
            cur = Some(key);
            out.push(format!("{key}:"));
        }
        let arrival = row_str(row, "arrival").unwrap_or("-");
        let mut head = format!("  {arrival} turn {}", row_turn(row));
        if let Some(sess) = row_str(row, "session").filter(|s| !s.is_empty()) {
            let _ = write!(head, "  session {sess}");
        }
        if let Some(b) = row.get("bytes").and_then(Value::as_u64) {
            let _ = write!(head, "  {b}B");
        }
        out.push(head);
        out.push(format!("    fired: {}", fired_text(row)));
        out.push(format!("    withheld: {}", withheld_text(row)));
        let held = row.get("in_context").and_then(Value::as_u64).unwrap_or(0);
        if held > 0 {
            out.push(format!("    in context already: {held} pinned"));
        }
    }
    let checks = sorted_rows(by_seat, seat, true);
    if !checks.is_empty() {
        out.push("checks (did it help):".to_string());
        for (key, _t, row) in &checks[checks.len().saturating_sub(20)..] {
            let calls = row.get("calls");
            let calls_txt = calls.map(id_text).unwrap_or_else(|| "None".to_string());
            let plural = if calls.and_then(Value::as_i64) == Some(1) { "" } else { "s" };
            out.push(format!(
                "  {key} turn {}  {}: {} after {calls_txt} call{plural}",
                row_turn(row),
                row_str(row, "note").unwrap_or(""),
                row_str(row, "verdict").unwrap_or(""),
            ));
        }
    }
    out
}

fn p95(values: &[usize]) -> Option<usize> {
    if values.is_empty() {
        return None;
    }
    let mut s = values.to_vec();
    s.sort_unstable();
    let idx = (s.len() * 95).div_ceil(100).saturating_sub(1);
    Some(s[idx.min(s.len() - 1)])
}

fn mean(values: &[usize]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(store_obs::py_round(values.iter().sum::<usize>() as f64 / values.len() as f64, 2))
}

const UNMAPPED: [(&str, &str); 5] = [
    (
        "hits/turn before the budget",
        "the fire log records what fired and what was withheld, not the pool the caps cut from",
    ),
    (
        "set changes",
        "the fire log writes one line per turn's fired set, not a diff against the previous turn's",
    ),
    (
        "count-cap vs byte-budget turns",
        "withheld buckets are budget (the one per-turn entry budget), cap (lane caps, the arrival byte cap, jit drops) and cooled (fired recently or already said); the count/byte split is not recorded",
    ),
    (
        "per-cap withheld breakdown",
        "a withheld id names its bucket, never which cap withheld it, and a bucket lists at most inject.fire_log_names ids",
    ),
    (
        "later delivered / the act that followed",
        "the fire log's check lines answer the live version — matched or not matched per armed note — not the old proxy over later turns",
    ),
];

/// `stats(by_seat, hours)` -> the report as a serde Value (for --json and render_stats).
fn stats(by_seat: &BTreeMap<String, Vec<Row>>, hours: f64, dir: &Path) -> Value {
    let mut seats = Map::new();
    for (key, rows) in by_seat {
        let turns: Vec<&Row> = rows.iter().filter(|r| !is_check(r)).collect();
        let checks: Vec<&Row> = rows.iter().filter(|r| is_check(r)).collect();
        let fired: Vec<usize> = turns
            .iter()
            .map(|r| {
                r.get("fired")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0)
            })
            .collect();
        let bytes_vals: Vec<usize> = turns
            .iter()
            .filter_map(|r| r.get("bytes").and_then(Value::as_u64).and_then(|v| usize::try_from(v).ok()))
            .collect();
        let mut buckets: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let mut top: BTreeMap<String, usize> = BTreeMap::new();
        for r in &turns {
            if let Some(w) = r.get("withheld").and_then(Value::as_object) {
                for (why, ids) in w {
                    let n_ids = ids.as_array().map(|a| a.len()).unwrap_or(0);
                    let entry = buckets.entry(why.clone()).or_insert((0, 0));
                    entry.0 += 1;
                    entry.1 += withheld_n(r, why, n_ids);
                    if let Some(arr) = ids.as_array() {
                        for i in arr {
                            *top.entry(id_text(i)).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        let mut verdicts: BTreeMap<String, usize> = BTreeMap::new();
        for r in &checks {
            *verdicts
                .entry(row_str(r, "verdict").unwrap_or("").to_string())
                .or_insert(0) += 1;
        }
        let n = turns.len();
        let mut withheld_turns = Map::new();
        let mut withheld_pct = Map::new();
        let mut withheld_entries = Map::new();
        for (why, (turns_n, entries_n)) in &buckets {
            withheld_turns.insert(why.clone(), json!(*turns_n));
            withheld_pct.insert(
                why.clone(),
                if n > 0 {
                    json!(store_obs::py_round(100.0 * *turns_n as f64 / n as f64, 1))
                } else {
                    Value::Null
                },
            );
            withheld_entries.insert(why.clone(), json!(*entries_n));
        }
        let mut top_withheld: Vec<(String, usize)> = top.into_iter().collect();
        top_withheld.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        top_withheld.truncate(10);
        let checks_map: Map<String, Value> = verdicts
            .into_iter()
            .map(|(k, v)| (k, json!(v)))
            .collect();
        let mut seat_obj = json!({
            "turns": n,
            "fired_mean": mean(&fired),
            "fired_p95": p95(&fired),
            "withheld_turns": Value::Object(withheld_turns),
            "withheld_pct": Value::Object(withheld_pct),
            "withheld_entries": Value::Object(withheld_entries),
            "top_withheld": Value::Array(top_withheld.into_iter().map(|(k, v)| json!([k, v])).collect()),
            "checks": Value::Object(checks_map),
        });
        if !bytes_vals.is_empty() {
            let total: usize = bytes_vals.iter().sum();
            if let Some(m) = seat_obj.as_object_mut() {
                m.insert("bytes_turns".into(), json!(bytes_vals.len()));
                m.insert("bytes_total".into(), json!(total));
                m.insert("bytes_mean".into(), json!(mean(&bytes_vals)));
                m.insert("bytes_p95".into(), json!(p95(&bytes_vals)));
            }
        }
        seats.insert(key.clone(), seat_obj);
    }
    json!({
        "hours": hours,
        "dir": dir.display().to_string(),
        "seats": Value::Object(seats),
        "unanswered": UNMAPPED.iter().map(|(q, w)| json!({"question": q, "why": w})).collect::<Vec<_>>(),
    })
}

/// Python `%s` of a stats number: int digits, `None`, or a float's repr.
fn py_num(v: Option<&Value>) -> String {
    let Some(Value::Number(n)) = v else {
        return "None".to_string();
    };
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        n.as_f64().map_or_else(|| "None".into(), store_obs::float_repr)
    }
}

/// `render_stats(report)`.
fn render_stats(report: &Value) -> String {
    let hours = report.get("hours").and_then(Value::as_f64).unwrap_or(0.0);
    let dir = val_str(report, "dir");
    let mut out = vec![format!("fleet store whispers --stats: last {} h, log {dir}", store_obs::py_g(hours))];
    let seats = report.get("seats").and_then(Value::as_object);
    if seats.is_none_or(Map::is_empty) {
        out.push(
            "  no turns in the window (inject.fire_log writes one line a turn; inject.fire_log=false or the fast path writes none)"
                .to_string(),
        );
    }
    for (seat, s) in seats.into_iter().flatten() {
        out.push(format!("{seat}: {} turns", val_u64(s, "turns")));
        out.push(format!(
            "  fired/turn: mean {}, p95 {}",
            py_num(s.get("fired_mean")),
            py_num(s.get("fired_p95"))
        ));
        if s.get("bytes_mean").is_some_and(|v| !v.is_null()) {
            out.push(format!(
                "  bytes/turn: mean {}, p95 {}, total {}",
                py_num(s.get("bytes_mean")),
                py_num(s.get("bytes_p95")),
                py_num(s.get("bytes_total")),
            ));
        }
        let wturns = s.get("withheld_turns").and_then(Value::as_object);
        let wpct = s.get("withheld_pct").and_then(Value::as_object);
        let wentries = s.get("withheld_entries").and_then(Value::as_object);
        for why in ["budget", "cap", "cooled", "static"] {
            let Some(t) = wturns.and_then(|m| m.get(why)).and_then(Value::as_u64).filter(|&t| t > 0) else {
                continue;
            };
            let pct = wpct
                .and_then(|m| m.get(why))
                .and_then(Value::as_f64)
                .map_or_else(|| "None".to_string(), store_obs::float_repr);
            let entries = wentries.and_then(|m| m.get(why)).and_then(Value::as_u64).unwrap_or(0);
            out.push(format!("  withheld {why} on {t} turns ({pct}%), {entries} entries"));
        }
        if let Some(checks) = s.get("checks").and_then(Value::as_object).filter(|c| !c.is_empty()) {
            let mut parts: Vec<String> = checks
                .iter()
                .map(|(k, v)| format!("{k} {}", v.as_u64().unwrap_or(0)))
                .collect();
            parts.sort();
            out.push(format!("  checks: {}", parts.join(", ")));
        }
        for item in s.get("top_withheld").and_then(Value::as_array).into_iter().flatten().take(5) {
            if let Some(pair) = item.as_array() {
                let name = pair[0].as_str().unwrap_or("");
                let count = pair.get(1).and_then(Value::as_u64).unwrap_or(0);
                out.push(format!("    {name:<60} withheld {count}"));
            }
        }
    }
    out.push("refused by name (the fire log does not record it):".to_string());
    for item in report.get("unanswered").and_then(Value::as_array).into_iter().flatten() {
        out.push(format!("  {} — {}", val_str(item, "question"), val_str(item, "why")));
    }
    out.join("\n")
}

/// `whispers.command(ns, project, say)` -> (stdout, stderr, rc).
pub fn cmd_whispers(
    state_root: &Path,
    settings: &Product,
    ns: &ParsedArgs,
    now: f64,
) -> (String, String, u8) {
    let Some(hours) = hours_of(ns.get("--hours"), settings, now) else {
        return (
            String::new(),
            "fleet store whispers: --hours takes a positive number\n".to_string(),
            2,
        );
    };
    let seat = ns.get("--seat");
    let dir = log_dir(state_root, settings, now);
    let since = time::now() - hours * 3600.0;
    let by_seat = read_log(&dir, since, seat);
    let body = match (ns.has("--json"), ns.has("--stats")) {
        (true, true) => fleetd_infra::pyjson::dumps_value(&stats(&by_seat, hours, &dir), Some(1), true),
        (true, false) => {
            let seats: Map<String, Value> = by_seat
                .iter()
                .map(|(k, rows)| (k.clone(), Value::Array(rows.iter().map(|r| Value::Object(r.clone())).collect())))
                .collect();
            fleetd_infra::pyjson::dumps_value(&Value::Object(seats), Some(1), false)
        }
        (false, true) => render_stats(&stats(&by_seat, hours, &dir)),
        (false, false) => render_turns(&by_seat, seat.map(seat_key).as_deref(), None).join("\n"),
    };
    (format!("{body}\n"), String::new(), 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "fleet-store-whispers-{tag}-{}-{n}-{ns}",
                std::process::id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now_f64() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    #[test]
    fn held_cache_reads_zero_bytes_at_rest() {
        let dir = TempDir::new("rest");
        let now = now_f64();
        let line1 = format!("{}\n", json!({"t": now - 10.0, "seat": "s1", "turn": 1, "fired": ["a"]}));
        let line2 = format!("{}\n", json!({"t": now - 5.0, "seat": "s1", "turn": 2, "fired": ["b"]}));
        let content = format!("{line1}{line2}");
        std::fs::write(dir.0.join("s1.jsonl"), &content).unwrap();

        let (first, m1) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(first["s1"].len(), 2);
        assert_eq!(m1.bytes_read, content.len() as u64);
        assert_eq!(m1.lines_parsed, 2);

        let (second, m2) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(second["s1"].len(), 2);
        assert_eq!(m2.bytes_read, 0, "read at rest must read 0 bytes");
        assert_eq!(m2.lines_parsed, 0, "read at rest must parse 0 lines");
    }

    #[test]
    fn held_cache_reads_only_appended_bytes_and_handles_partial_line() {
        let dir = TempDir::new("append");
        let now = now_f64();
        let path = dir.0.join("s2.jsonl");
        let line1 = format!("{}\n", json!({"t": now - 20.0, "seat": "s2", "turn": 1, "fired": ["a"]}));
        let line2_head = r#"{"t":"#.to_string() + &format!("{},\"seat\":\"s2\",\"turn\":2,\"fired\":[\"b\"", now - 10.0);
        std::fs::write(&path, format!("{line1}{line2_head}")).unwrap();

        let (r1, m1) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r1["s2"].len(), 1, "incomplete trailing line must not emit");
        assert_eq!(m1.bytes_read, (line1.len() + line2_head.len()) as u64);

        // Complete line2 and append line3.
        let line2_tail = "]}\n";
        let line3 = format!("{}\n", json!({"t": now - 5.0, "seat": "s2", "turn": 3, "fired": ["c"]}));
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(line2_tail.as_bytes()).unwrap();
            f.write_all(line3.as_bytes()).unwrap();
        }

        let (r2, m2) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r2["s2"].len(), 3, "all 3 turns present without duplicates");
        let expected_delta = (line2_head.len() + line2_tail.len() + line3.len()) as u64;
        assert_eq!(
            m2.bytes_read, expected_delta,
            "append must seek to last newline and read only new bytes"
        );
        assert_eq!(m2.lines_parsed, 2, "must parse only line2 and line3");

        // Another append of a complete line reads only that line.
        let line4 = format!("{}\n", json!({"t": now - 1.0, "seat": "s2", "turn": 4, "fired": ["d"]}));
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(line4.as_bytes()).unwrap();
        }
        let (r3, m3) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r3["s2"].len(), 4);
        assert_eq!(m3.bytes_read, line4.len() as u64);
        assert_eq!(m3.lines_parsed, 1);
    }

    #[test]
    fn held_cache_rereads_on_truncate_and_inode_replace() {
        let dir = TempDir::new("rotate");
        let now = now_f64();
        let path = dir.0.join("s3.jsonl");
        let l1 = format!("{}\n", json!({"t": now - 30.0, "seat": "s3", "turn": 1, "fired": ["old1"]}));
        let l2 = format!("{}\n", json!({"t": now - 20.0, "seat": "s3", "turn": 2, "fired": ["old2"]}));
        std::fs::write(&path, format!("{l1}{l2}")).unwrap();

        let (r1, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r1["s3"].len(), 2);

        // Truncate in place to shorter single line.
        let short = format!("{}\n", json!({"t": now - 10.0, "seat": "s3", "turn": 9, "fired": ["tr"]}));
        std::fs::write(&path, &short).unwrap();
        let (r2, m2) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r2["s3"].len(), 1);
        assert_eq!(r2["s3"][0]["turn"], json!(9));
        assert_eq!(m2.bytes_read, short.len() as u64);

        // Atomic replace with new inode of the EXACT same length.
        let repl = format!("{}\n", json!({"t": now - 10.0, "seat": "s3", "turn": 8, "fired": ["rp"]}));
        assert_eq!(repl.len(), short.len());
        let tmp = dir.0.join("s3.tmp");
        std::fs::write(&tmp, &repl).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let (r3, m3) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r3["s3"].len(), 1);
        assert_eq!(r3["s3"][0]["turn"], json!(8));
        assert_eq!(m3.bytes_read, repl.len() as u64);
    }

    #[test]
    fn held_cache_rereads_growth_with_an_older_mtime_and_unchanged_boundary() {
        let dir = TempDir::new("backdated");
        let path = dir.0.join("s3.jsonl");
        let now = now_f64();
        let line = |turn| format!("{}\n", json!({"t": now, "seat": "s3", "turn": turn, "fired": ["note"]}));
        let boundary = format!("{}\n", json!({"t": now, "seat": "s3", "turn": 2, "fired": ["x".repeat(WHISPER_TAIL_HASH_BYTES)]}));
        std::fs::write(&path, format!("{}{boundary}", line(1))).unwrap();
        let (before, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(before["s3"][0]["turn"], json!(1));

        // An in-place restore can preserve the entire boundary hash while replacing the prefix.
        let prior = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, format!("{}{boundary}{}", line(9), line(3))).unwrap();
        std::fs::File::open(&path).unwrap().set_modified(prior - std::time::Duration::from_secs(10)).unwrap();
        let (after, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(after["s3"].len(), 3);
        assert_eq!(after["s3"][0]["turn"], json!(9));
    }

    #[test]
    fn held_cache_rereads_growth_with_an_older_mtime_inside_the_same_second() {
        let dir = TempDir::new("backdated-ns");
        let path = dir.0.join("s3.jsonl");
        let now = now_f64();
        let line = |turn| format!("{}\n", json!({"t": now, "seat": "s3", "turn": turn, "fired": ["note"]}));
        let boundary = format!("{}\n", json!({"t": now, "seat": "s3", "turn": 2, "fired": ["x".repeat(WHISPER_TAIL_HASH_BYTES)]}));
        std::fs::write(&path, format!("{}{boundary}", line(1))).unwrap();
        let second = UNIX_EPOCH + std::time::Duration::from_secs(now as u64 - 100);
        let set_mtime = |ms| {
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(second + std::time::Duration::from_millis(ms)).unwrap();
        };
        set_mtime(900);
        let (before, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(before["s3"][0]["turn"], json!(1));

        std::fs::write(&path, format!("{}{boundary}{}", line(9), line(3))).unwrap();
        set_mtime(100);
        let (after, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(after["s3"][0]["turn"], json!(9));
    }

    #[test]
    fn held_cache_evicts_on_symlink_and_delete() {
        let dir = TempDir::new("symlink");
        let now = now_f64();
        let path = dir.0.join("s4.jsonl");
        let target = dir.0.join("other.txt");
        let row = format!("{}\n", json!({"t": now - 5.0, "seat": "s4", "turn": 1, "fired": ["x"]}));
        std::fs::write(&path, &row).unwrap();
        std::fs::write(&target, &row).unwrap();

        let (r1, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert_eq!(r1["s4"].len(), 1);

        // Replace regular file with symlink -> must evict cache and fail closed.
        std::fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        let (r2, m2) = read_log_measured(&dir.0, now - 3600.0, None);
        assert!(!r2.contains_key("s4"), "symlink must not serve cached or target rows");
        assert_eq!(m2.bytes_read, 0);

        // Delete file -> stays empty.
        std::fs::remove_file(&path).unwrap();
        let (r3, _) = read_log_measured(&dir.0, now - 3600.0, None);
        assert!(!r3.contains_key("s4"));
    }
}
