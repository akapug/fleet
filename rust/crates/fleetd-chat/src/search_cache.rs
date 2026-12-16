//! Strictly bounded, purely in-memory, append-only per-room search cache for `chat.search`.
//!
//! Keyed by room path and validated on `(dev, ino, len, line_cap, head+tail 64B probe)` so
//! repeated `chat.search` calls read `O(delta)` bytes instead of re-scanning whole room JSONLs
//! from byte 0. Registered in `crate::heap_census()` under `chat.search.hold`.

use crate::readop::parse_ts_epoch;
use crate::render::{field, Row};
use fleetd_infra::heap::{over_budget, peek, Reading, Skip};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const PROBE_BYTES: u64 = 64;
const MAX_HELD_ROOMS: usize = 128;
const MAX_HELD_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ROOM_BYTES: u64 = 24 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct CachedRow {
    at: u64,
    len: u32,
    text_start: u32,
    text_end: u32,
    from_idx: u16,
    ts_epoch: Option<i64>,
}

struct TailRow {
    at: u64,
    len: u32,
    from: String,
    text_lower: String,
    ts_epoch: Option<i64>,
}

#[derive(Default)]
struct TailOverlay {
    row: Option<TailRow>,
    undecodable: usize,
    torn: usize,
}

struct HeldSearchRoom {
    dev: u64,
    ino: u64,
    len: u64,
    line_cap: u64,
    probe: Vec<u8>,
    rows: Vec<CachedRow>,
    text_blob: Vec<u8>,
    seats: Vec<String>,
    seat_map: HashMap<String, u16>,
    undecodable: usize,
    torn: usize,
    key_heap_bytes: u64,
    heap_bytes: u64,
}

impl HeldSearchRoom {
    fn new(dev: u64, ino: u64, line_cap: u64, key_heap_bytes: u64) -> Self {
        let mut s = Self {
            dev,
            ino,
            len: 0,
            line_cap,
            probe: Vec::new(),
            rows: Vec::new(),
            text_blob: Vec::new(),
            seats: Vec::new(),
            seat_map: HashMap::new(),
            undecodable: 0,
            torn: 0,
            key_heap_bytes,
            heap_bytes: 0,
        };
        s.recompute_heap();
        s
    }

    fn intern_seat(&mut self, from: &str) -> Option<u16> {
        if let Some(&idx) = self.seat_map.get(from) {
            return Some(idx);
        }
        let idx = u16::try_from(self.seats.len()).ok()?;
        let owned = from.to_owned();
        self.seats.push(owned.clone());
        self.seat_map.insert(owned, idx);
        Some(idx)
    }

    fn recompute_heap(&mut self) {
        let seat_strings: usize = self.seats.iter().map(String::capacity).sum();
        let map_bytes = self.seat_map.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<u16>() + 16)
            + seat_strings;
        let total = self.key_heap_bytes as usize
            + self.probe.capacity()
            + self.rows.capacity() * std::mem::size_of::<CachedRow>()
            + self.text_blob.capacity()
            + self.seats.capacity() * std::mem::size_of::<String>()
            + seat_strings
            + map_bytes;
        self.heap_bytes = total as u64;
    }
}

type SearchSlot = Arc<Mutex<Option<HeldSearchRoom>>>;

#[derive(Default)]
struct SearchHold {
    rooms: HashMap<PathBuf, (SearchSlot, u64, u64)>,
    total: u64,
    tick: u64,
}

impl SearchHold {
    fn drop_room(&mut self, path: &Path, only_if: Option<&SearchSlot>) {
        if let Some(expected) = only_if {
            let matches = self
                .rooms
                .get(path)
                .is_some_and(|(slot, _, _)| Arc::ptr_eq(slot, expected));
            if !matches {
                return;
            }
        }
        if let Some((_, bytes, _)) = self.rooms.remove(path) {
            self.total = self.total.saturating_sub(bytes);
        }
    }
}

static HOLD: OnceLock<Mutex<SearchHold>> = OnceLock::new();

fn hold() -> &'static Mutex<SearchHold> {
    HOLD.get_or_init(|| Mutex::new(SearchHold::default()))
}

pub(crate) fn evict(path: &Path) {
    hold()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drop_room(path, None);
}

fn file_probe(file: &File, len: u64) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if len <= PROBE_BYTES * 2 {
        let mut buf = vec![0u8; len as usize];
        file.read_exact_at(&mut buf, 0).ok()?;
        return Some(buf);
    }
    let mut buf = vec![0u8; (PROBE_BYTES * 2) as usize];
    file.read_exact_at(&mut buf[..PROBE_BYTES as usize], 0).ok()?;
    file.read_exact_at(&mut buf[PROBE_BYTES as usize..], len - PROBE_BYTES)
        .ok()?;
    Some(buf)
}

fn read_exact_span(file: &File, at: u64, len: u32) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    file.read_exact_at(&mut buf, at)?;
    Ok(buf)
}

pub(crate) fn read_bounded_line(
    reader: &mut BufReader<&File>,
    buf: &mut Vec<u8>,
    cap: u64,
    deadline: Instant,
) -> std::io::Result<(u8, u64)> {
    buf.clear();
    let got = reader.take(cap + 1).read_until(b'\n', buf)? as u64;
    if got == 0 {
        return Ok((0, 0));
    }
    if buf.len() as u64 <= cap || buf.ends_with(b"\n") {
        return Ok((1, got));
    }
    let mut consumed = got;
    while Instant::now() < deadline {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((2, consumed));
        }
        let (done, n) = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or((false, chunk.len()), |p| (true, p + 1));
        reader.consume(n);
        consumed += n as u64;
        if done {
            return Ok((2, consumed));
        }
    }
    Ok((3, consumed))
}

pub(crate) enum CacheSearchOutcome {
    Done { room_stopped: bool },
    FallbackStream,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_room_cached(
    file: &File,
    path: &Path,
    dev: u64,
    ino: u64,
    size: u64,
    name: &str,
    lowered: &str,
    seat: Option<&str>,
    cutoff: Option<i64>,
    line_cap: u64,
    deadline: Instant,
    mut on_match: impl FnMut(&Row) -> bool,
    faults: &mut Vec<String>,
) -> CacheSearchOutcome {
    let slot = {
        let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
        all.tick += 1;
        let tick = all.tick;
        let entry = all
            .rooms
            .entry(path.to_path_buf())
            .or_insert_with(|| (Arc::default(), 0, tick));
        entry.2 = tick;
        Arc::clone(&entry.0)
    };
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let key_bytes = path.as_os_str().len() as u64;
    let kept = guard.take().filter(|h| {
        (h.dev, h.ino) == (dev, ino)
            && h.line_cap == line_cap
            && h.len <= size
            && file_probe(file, h.len).as_ref() == Some(&h.probe)
    });
    let mut h = kept.unwrap_or_else(|| HeldSearchRoom::new(dev, ino, line_cap, key_bytes));
    let mut tail = TailOverlay::default();
    let mut synced_new = false;
    let mut overflowed = false;
    let mut sync_stopped = false;
    let mut sync_unreadable = false;

    if h.len < size {
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(h.len)).is_err() {
            sync_unreadable = true;
        } else {
            let mut pos = h.len;
            let mut buf = Vec::new();
            let mut line_no = 0usize;
            while pos < size {
                if line_no & 15 == 0 && Instant::now() >= deadline {
                    sync_stopped = true;
                    break;
                }
                line_no += 1;
                let line_at = pos;
                let (kind, consumed) = match read_bounded_line(&mut reader, &mut buf, line_cap, deadline) {
                    Ok(pair) => pair,
                    Err(_) => {
                        sync_unreadable = true;
                        break;
                    }
                };
                if kind == 0 || consumed == 0 {
                    break;
                }
                if kind == 3 {
                    sync_stopped = true;
                    break;
                }
                let terminated = kind == 2 || buf.ends_with(b"\n");
                let cap_exceeded = kind == 2;
                let next_pos = pos + consumed;
                if terminated && next_pos <= size {
                    pos = next_pos;
                    h.len = next_pos;
                    synced_new = true;
                    if cap_exceeded {
                        h.torn += 1;
                        continue;
                    }
                    if buf.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let Ok(text_line) = std::str::from_utf8(&buf) else {
                        h.undecodable += 1;
                        continue;
                    };
                    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text_line) else {
                        h.torn += 1;
                        continue;
                    };
                    let text_lower = field(&m, "text", "").to_lowercase();
                    let from_str = field(&m, "from", "");
                    let ts_epoch = parse_ts_epoch(&field(&m, "ts", ""));
                    let Ok(span_len) = u32::try_from(buf.len()) else {
                        overflowed = true;
                        break;
                    };
                    let Some(from_idx) = h.intern_seat(&from_str) else {
                        overflowed = true;
                        break;
                    };
                    let Ok(text_start) = u32::try_from(h.text_blob.len()) else {
                        overflowed = true;
                        break;
                    };
                    let Some(text_end) = text_start.checked_add(text_lower.len() as u32) else {
                        overflowed = true;
                        break;
                    };
                    h.text_blob.extend_from_slice(text_lower.as_bytes());
                    h.rows.push(CachedRow {
                        at: line_at,
                        len: span_len,
                        text_start,
                        text_end,
                        from_idx,
                        ts_epoch,
                    });
                    if (h.text_blob.len() as u64)
                        + (h.rows.len() as u64) * (std::mem::size_of::<CachedRow>() as u64)
                        > MAX_ROOM_BYTES
                    {
                        overflowed = true;
                        break;
                    }
                } else {
                    if cap_exceeded {
                        tail.torn += 1;
                    } else if !buf.iter().all(u8::is_ascii_whitespace) {
                        match std::str::from_utf8(&buf) {
                            Err(_) => tail.undecodable += 1,
                            Ok(text_line) => match serde_json::from_str::<Value>(text_line) {
                                Ok(Value::Object(m)) => {
                                    if let Ok(span_len) = u32::try_from(buf.len()) {
                                        tail.row = Some(TailRow {
                                            at: line_at,
                                            len: span_len,
                                            from: field(&m, "from", ""),
                                            text_lower: field(&m, "text", "").to_lowercase(),
                                            ts_epoch: parse_ts_epoch(&field(&m, "ts", "")),
                                        });
                                    } else {
                                        tail.torn += 1;
                                    }
                                }
                                _ => tail.torn += 1,
                            },
                        }
                    }
                    break;
                }
            }
        }
    }

    if overflowed {
        *guard = None;
        drop(guard);
        hold()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drop_room(path, Some(&slot));
        return CacheSearchOutcome::FallbackStream;
    }

    if synced_new {
        h.probe = file_probe(file, h.len).unwrap_or_default();
        h.recompute_heap();
    }

    let mut room_stopped = sync_stopped;
    let mut capped = false;
    if sync_unreadable {
        faults.push(format!("{name} (unreadable)"));
    } else if !sync_stopped {
        let seat_idx = seat.map(|s| h.seat_map.get(s).copied());
        if !matches!(seat_idx, Some(None)) {
            let want_seat = seat_idx.flatten();
            for (idx, row) in h.rows.iter().enumerate() {
                if idx & 255 == 0 && Instant::now() >= deadline {
                    room_stopped = true;
                    break;
                }
                if want_seat.is_some_and(|w| row.from_idx != w) {
                    continue;
                }
                if cutoff.is_some_and(|cut| row.ts_epoch.is_none_or(|ep| ep < cut)) {
                    continue;
                }
                let text = &h.text_blob[row.text_start as usize..row.text_end as usize];
                if !std::str::from_utf8(text).is_ok_and(|t| t.contains(lowered)) {
                    continue;
                }
                let Ok(raw) = read_exact_span(file, row.at, row.len) else {
                    faults.push(format!("{name} (unreadable)"));
                    break;
                };
                let Ok(text_line) = std::str::from_utf8(&raw) else {
                    continue;
                };
                let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text_line) else {
                    continue;
                };
                if on_match(&m) {
                    capped = true;
                    break;
                }
            }
        }
        if !capped && !room_stopped {
            if let Some(t) = &tail.row {
                let matches_seat = seat.is_none_or(|s| t.from == s);
                let matches_since = cutoff.is_none_or(|cut| t.ts_epoch.is_some_and(|ep| ep >= cut));
                if matches_seat && matches_since && t.text_lower.contains(lowered) {
                    if let Ok(raw) = read_exact_span(file, t.at, t.len) {
                        if let Ok(text_line) = std::str::from_utf8(&raw) {
                            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text_line) {
                                let _ = on_match(&m);
                            }
                        }
                    }
                }
            }
        }
    }

    let total_undecodable = h.undecodable + tail.undecodable;
    let total_torn = h.torn + tail.torn;
    if total_undecodable > 0 {
        faults.push(format!("{name} (undecodable)"));
    } else if total_torn > 0 {
        faults.push(format!("{name} (torn-rows)"));
    }

    let kept_bytes = h.heap_bytes;
    let fits = kept_bytes <= MAX_ROOM_BYTES;
    *guard = fits.then_some(h);
    drop(guard);

    let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
    if !fits {
        all.drop_room(path, Some(&slot));
    } else if let Some(entry) = all.rooms.get_mut(path).filter(|e| Arc::ptr_eq(&e.0, &slot)) {
        let old = std::mem::replace(&mut entry.1, kept_bytes);
        all.total = all.total.saturating_sub(old).saturating_add(kept_bytes);
    }
    while all.rooms.len() > MAX_HELD_ROOMS || all.total > MAX_HELD_BYTES {
        let Some(oldest) = all
            .rooms
            .iter()
            .filter(|(p, _)| p.as_path() != path)
            .min_by_key(|(_, e)| e.2)
            .map(|(p, _)| p.clone())
        else {
            break;
        };
        all.drop_room(&oldest, None);
    }

    CacheSearchOutcome::Done { room_stopped }
}

/// Heap census reading for the bounded incremental search cache (`chat.search.hold`).
pub(crate) fn census() -> Vec<Reading> {
    let reading = Reading::new(
        "chat.search.hold",
        "search_cache.rs:HOLD",
        "MAX_HELD_ROOMS / MAX_HELD_BYTES",
    )
    .bound(MAX_HELD_ROOMS)
    .bound_bytes(MAX_HELD_BYTES);
    let slots: Vec<SearchSlot> = match peek(hold()) {
        Ok(all) => all.rooms.values().map(|e| Arc::clone(&e.0)).collect(),
        Err(why) => return vec![reading.skipped(why)],
    };
    let (mut rows, mut bytes) = (0usize, 0u64);
    for slot in slots {
        if over_budget() {
            return vec![reading.entries(rows).skipped(Skip::OverBudget)];
        }
        if let Some((n, b)) = slot
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| (h.rows.len(), h.heap_bytes)))
        {
            rows += n;
            bytes += b;
        }
    }
    vec![reading.entries(rows).bytes(bytes)]
}
