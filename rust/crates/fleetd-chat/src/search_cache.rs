//! Strictly bounded, purely in-memory, append-only per-room search cache for `chat.search`.
//!
//! Keyed by room path and validated on `(dev, ino, len, line_cap, head+tail 64B probe)` so
//! repeated `chat.search` calls read `O(delta)` bytes instead of re-scanning whole room JSONLs
//! from byte 0. Registered in `crate::heap_census()` under `chat.search.hold`.

use crate::readop::parse_ts_epoch;
use crate::render::{field, Row};
use fleetd_infra::heap::{over_budget, peek, Reading, Skip};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const PROBE_BYTES: u64 = 64;
const MAX_HELD_ROOMS: usize = 1024;
const MAX_HELD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ROOM_BYTES: u64 = 24 * 1024 * 1024;
const CHUNK_RAW_TARGET: usize = 64 * 1024;
const CHUNK_SYNC_SEAL_MIN: usize = 8 * 1024;
const TS_NONE: i64 = i64::MIN;

/// One match kept in [`NewestHits`]: either an already-decoded row (uncached fallback stream) or a lazy
/// byte span into the room file (cached scan), read from disk only if the row enters the rendered budget.
pub(crate) enum HitRow {
    Ready(Row),
    Span { at: u64, len: u32 },
}

/// The newest matches of one search, at most `cap` of them, over every room it reads. A match older than all of them
/// is counted and its row never read, so a common word costs no more than `cap` rows of a room walked newest first.
pub(crate) struct NewestHits {
    cap: usize,
    /// The room being read, by its place in the search.
    pub(crate) room: usize,
    /// Every match met, kept or not.
    pub(crate) total: usize,
    /// (time, room, place in the room) to row or lazy span, so its order is time order.
    pub(crate) kept: BTreeMap<(i64, usize, u64), HitRow>,
}

impl NewestHits {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), room: 0, total: 0, kept: BTreeMap::new() }
    }

    /// Count the match at `at`, and say whether its row belongs with the newest.
    fn wants(&mut self, ts: Option<i64>, at: u64) -> bool {
        self.total += 1;
        self.kept.len() < self.cap
            || self.kept.first_key_value().is_some_and(|(oldest, _)| *oldest < (encode_ts_epoch(ts), self.room, at))
    }

    fn keep(&mut self, ts: Option<i64>, at: u64, row: HitRow) {
        self.kept.insert((encode_ts_epoch(ts), self.room, at), row);
        if self.kept.len() > self.cap {
            self.kept.pop_first();
        }
    }

    pub(crate) fn offer(&mut self, ts: Option<i64>, at: u64, row: Row) {
        if self.wants(ts, at) {
            self.keep(ts, at, HitRow::Ready(row));
        }
    }

    pub(crate) fn offer_span(&mut self, ts: Option<i64>, at: u64, len: u32) -> bool {
        if self.wants(ts, at) {
            self.keep(ts, at, HitRow::Span { at, len });
            true
        } else {
            false
        }
    }
}

fn encode_ts_epoch(ep: Option<i64>) -> i64 {
    match ep {
        Some(v) if v != TS_NONE => v,
        _ => TS_NONE,
    }
}

/// Pure-Rust LZ4 raw block compressor for lowercased room search chunks.
/// Returns `None` when the block does not shrink by at least 64 bytes so incompressible
/// payloads are stored raw without expansion.
fn lz4_compress(src: &[u8]) -> Option<Box<[u8]>> {
    if src.len() < 16 || src.len() > u32::MAX as usize {
        return None;
    }
    const MFLIMIT: usize = 12;
    const LAST_LITERALS: usize = 5;
    let limit = src.len().saturating_sub(MFLIMIT);
    let match_limit = src.len().saturating_sub(LAST_LITERALS);
    let mut out = Vec::with_capacity(src.len() / 2);
    let mut table = [0u32; 1 << 12];
    let mut anchor = 0usize;
    let mut ip = 0usize;

    while ip < limit {
        let v = u32::from_le_bytes([src[ip], src[ip + 1], src[ip + 2], src[ip + 3]]);
        let h = (v.wrapping_mul(2_654_435_761) >> 20) as usize;
        let cand = table[h] as usize;
        table[h] = ip as u32;

        if ip > cand && ip - cand <= 65_535 && src[cand..cand + 4] == src[ip..ip + 4] {
            let mut mlen = 4usize;
            while ip + mlen < match_limit && src[cand + mlen] == src[ip + mlen] {
                mlen += 1;
            }
            let lit_len = ip - anchor;
            let match_extra = mlen - 4;
            out.push(((lit_len.min(15) as u8) << 4) | (match_extra.min(15) as u8));
            if lit_len >= 15 {
                let mut rem = lit_len - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }
            out.extend_from_slice(&src[anchor..ip]);
            out.extend_from_slice(&((ip - cand) as u16).to_le_bytes());
            if match_extra >= 15 {
                let mut rem = match_extra - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }
            ip += mlen;
            anchor = ip;
            if out.len().saturating_add(64) >= src.len() {
                return None;
            }
        } else {
            ip += 1;
        }
    }

    let lit_len = src.len() - anchor;
    out.push((lit_len.min(15) as u8) << 4);
    if lit_len >= 15 {
        let mut rem = lit_len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    out.extend_from_slice(&src[anchor..]);
    if out.len().saturating_add(64) >= src.len() {
        return None;
    }
    Some(out.into_boxed_slice())
}

fn lz4_decompress(src: &[u8], expected_len: usize, out: &mut Vec<u8>) -> bool {
    out.clear();
    if out.capacity() < expected_len {
        out.reserve(expected_len);
    }
    let mut ip = 0usize;
    while ip < src.len() {
        let token = src[ip];
        ip += 1;
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                let Some(&b) = src.get(ip) else {
                    return false;
                };
                ip += 1;
                let Some(next) = lit_len.checked_add(b as usize) else {
                    return false;
                };
                lit_len = next;
                if b != 255 {
                    break;
                }
            }
        }
        let Some(lit_end) = ip.checked_add(lit_len) else {
            return false;
        };
        if lit_end > src.len() || out.len().saturating_add(lit_len) > expected_len {
            return false;
        }
        out.extend_from_slice(&src[ip..lit_end]);
        ip = lit_end;
        if ip == src.len() {
            break;
        }
        if ip + 2 > src.len() {
            return false;
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return false;
        }
        let mut match_len = (token & 0x0F) as usize + 4;
        if (token & 0x0F) == 15 {
            loop {
                let Some(&b) = src.get(ip) else {
                    return false;
                };
                ip += 1;
                let Some(next) = match_len.checked_add(b as usize) else {
                    return false;
                };
                match_len = next;
                if b != 255 {
                    break;
                }
            }
        }
        if out.len().saturating_add(match_len) > expected_len {
            return false;
        }
        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            for i in 0..match_len {
                let b = out[start + i];
                out.push(b);
            }
        }
    }
    out.len() == expected_len
}

#[derive(Debug, Clone, Copy)]
struct CachedRow {
    at: u64,
    ts_epoch: i64,
    len: u32,
    text_end: u32,
}

/// Where one sealed chunk's bytes live: in the room's heap ([`ChunkData::Mem`]) or in the room's
/// spill file ([`ChunkData::Disk`]) once the room outgrows `MAX_ROOM_BYTES` of heap. A spilled room
/// keeps only its row/seat index and chunk table in memory, so `chat.search` still answers it whole
/// — reading back just the chunks a query's seat/since filters do not skip — instead of streaming
/// the entire room JSONL from byte 0 on every call.
enum ChunkData {
    Mem(Box<[u8]>),
    Disk { off: u64, len: u32 },
}

struct TextChunk {
    row_start: usize,
    row_end: usize,
    raw_len: usize,
    compressed: bool,
    data: ChunkData,
    min_ts: i64,
    max_ts: i64,
}

/// An append-only file holding one oversized room's sealed chunk bytes, alongside the room's
/// `state/` directory (tmpfs, so the bytes leave fleetd's heap without leaving memory).
struct SpillFile {
    path: PathBuf,
    file: File,
    next: u64,
}

/// The spill file for `room` under `spill_dir`: named by the room path's sha256 so two rooms can
/// never share one, and stable across cache rebuilds of the same room.
fn spill_file_path(spill_dir: &Path, room: &Path) -> PathBuf {
    spill_dir.join(format!(
        "{}.spill",
        fleetd_infra::crypto::sha256_hex(room.as_os_str().as_encoded_bytes())
    ))
}

/// Delete every `*.spill` in `dir` once per process per dir: spill files are pure derived cache, so
/// any left by a crashed run are always safe to remove, and `Drop` already removes live ones.
fn sweep_spill_dir(dir: &Path) {
    static SWEPT: std::sync::OnceLock<Mutex<HashSet<PathBuf>>> = std::sync::OnceLock::new();
    let mut swept = SWEPT
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !swept.insert(dir.to_path_buf()) {
        return;
    }
    drop(swept);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "spill") {
                let _ = std::fs::remove_file(path);
            }
        }
    }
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
    settled_stamp: Option<crate::statkey::Stamp>,
    line_cap: u64,
    probe: Vec<u8>,
    rows: Vec<CachedRow>,
    from_idxs: Vec<u16>,
    chunks: Vec<TextChunk>,
    sealed_chunk_bytes: usize,
    tail_row_start: usize,
    tail_text: Vec<u8>,
    tail_min_ts: i64,
    tail_max_ts: i64,
    seats: Vec<Box<str>>,
    undecodable: usize,
    torn: usize,
    key_heap_bytes: u64,
    heap_bytes: u64,
    spill_path: Option<PathBuf>,
    spill: Option<SpillFile>,
}

impl HeldSearchRoom {
    fn new(dev: u64, ino: u64, line_cap: u64, key_heap_bytes: u64, spill_path: Option<PathBuf>) -> Self {
        let mut s = Self {
            dev,
            ino,
            len: 0,
            settled_stamp: None,
            line_cap,
            probe: Vec::new(),
            rows: Vec::new(),
            from_idxs: Vec::new(),
            chunks: Vec::new(),
            sealed_chunk_bytes: 0,
            tail_row_start: 0,
            tail_text: Vec::new(),
            tail_min_ts: TS_NONE,
            tail_max_ts: TS_NONE,
            seats: Vec::new(),
            undecodable: 0,
            torn: 0,
            key_heap_bytes,
            heap_bytes: 0,
            spill_path,
            spill: None,
        };
        s.recompute_heap();
        s
    }

    /// The spill file goes away with the held room: evict, invalidation and a failed `fits` all drop
    /// it, and an unlink of a still-open file leaves in-flight readers untouched.
    fn drop_spill(&mut self) {
        if let Some(spill) = self.spill.take() {
            let _ = std::fs::remove_file(&spill.path);
        }
    }

    /// Append `data` to the spill file when the room spills; `None` keeps it in heap as before.
    fn spill_write(&mut self, data: &[u8]) -> Option<ChunkData> {
        let spill = self.spill.as_mut()?;
        let len = u32::try_from(data.len()).ok()?;
        spill.file.write_all_at(data, spill.next).ok()?;
        let disk = ChunkData::Disk { off: spill.next, len };
        spill.next += data.len() as u64;
        Some(disk)
    }

    /// Move every memory-held sealed chunk into the room's spill file so the room's heap drops to its
    /// row/seat index; `false` when no spill dir was given or the file cannot be opened, in which
    /// case the room stays memory-held and the caller degrades exactly as before. Best-effort: a
    /// chunk that fails to write stays in heap, still counted, never lost.
    fn migrate_to_spill(&mut self) -> bool {
        if self.spill.is_none() {
            let Some(spill_path) = self.spill_path.clone() else {
                return false;
            };
            let Some(dir) = spill_path.parent().map(Path::to_path_buf) else {
                return false;
            };
            if std::fs::create_dir_all(&dir).is_err() {
                return false;
            }
            sweep_spill_dir(&dir);
            let opened = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&spill_path); // fail-open-allow: a spill file that cannot be opened only loses the cache saving — migrate_to_spill answers false and the room degrades to the whole-file stream as before
            let Ok(file) = opened else {
                return false;
            };
            self.spill = Some(SpillFile { path: spill_path, file, next: 0 });
        }
        let Some(spill) = self.spill.as_mut() else {
            return false;
        };
        for chunk in self.chunks.iter_mut() {
            let ChunkData::Mem(data) = &chunk.data else {
                continue;
            };
            let (Ok(len), dlen) = (u32::try_from(data.len()), data.len()) else {
                continue;
            };
            let off = spill.next;
            if spill.file.write_all_at(data, off).is_err() {
                break;
            }
            spill.next += dlen as u64;
            chunk.data = ChunkData::Disk { off, len };
            self.sealed_chunk_bytes = self.sealed_chunk_bytes.saturating_sub(dlen);
        }
        true
    }

    fn intern_seat(&mut self, from: &str) -> Option<u16> {
        if let Some(pos) = self.seats.iter().position(|s| s.as_ref() == from) {
            return u16::try_from(pos).ok();
        }
        let idx = u16::try_from(self.seats.len()).ok()?;
        self.seats.push(from.into());
        Some(idx)
    }

    fn find_seat(&self, from: &str) -> Option<u16> {
        self.seats
            .iter()
            .position(|s| s.as_ref() == from)
            .and_then(|pos| u16::try_from(pos).ok())
    }

    fn seal_tail_chunk(&mut self) {
        if self.tail_row_start >= self.rows.len() {
            return;
        }
        let raw_len = self.tail_text.len();
        let (data, compressed) = match lz4_compress(&self.tail_text) {
            Some(comp) => (comp, true),
            None => (self.tail_text.as_slice().into(), false),
        };
        let stored = match self.spill_write(&data) {
            Some(disk) => disk,
            None => {
                self.sealed_chunk_bytes = self.sealed_chunk_bytes.saturating_add(data.len());
                ChunkData::Mem(data)
            }
        };
        self.chunks.push(TextChunk {
            row_start: self.tail_row_start,
            row_end: self.rows.len(),
            raw_len,
            compressed,
            data: stored,
            min_ts: self.tail_min_ts,
            max_ts: self.tail_max_ts,
        });
        self.tail_row_start = self.rows.len();
        self.tail_min_ts = TS_NONE;
        self.tail_max_ts = TS_NONE;
        if self.tail_text.capacity() > CHUNK_RAW_TARGET.saturating_mul(2) {
            self.tail_text = Vec::new();
        } else {
            self.tail_text.clear();
        }
    }

    fn push_row(&mut self, at: u64, len: u32, from_idx: u16, ts_epoch: i64, text_lower: &str) -> bool {
        let add_bytes = text_lower.as_bytes();
        if self.tail_row_start < self.rows.len()
            && self.tail_text.len().saturating_add(add_bytes.len()) > CHUNK_RAW_TARGET
        {
            self.seal_tail_chunk();
        }
        let Some(new_end_usize) = self.tail_text.len().checked_add(add_bytes.len()) else {
            return false;
        };
        let Ok(text_end) = u32::try_from(new_end_usize) else {
            return false;
        };
        self.tail_text.extend_from_slice(add_bytes);
        if ts_epoch != TS_NONE {
            if self.tail_min_ts == TS_NONE || ts_epoch < self.tail_min_ts {
                self.tail_min_ts = ts_epoch;
            }
            if self.tail_max_ts == TS_NONE || ts_epoch > self.tail_max_ts {
                self.tail_max_ts = ts_epoch;
            }
        }
        self.rows.push(CachedRow {
            at,
            ts_epoch,
            len,
            text_end,
        });
        self.from_idxs.push(from_idx);
        if self.tail_text.len() >= CHUNK_RAW_TARGET {
            self.seal_tail_chunk();
        }
        true
    }

    fn trim_excess_capacity(&mut self) {
        if self.rows.capacity() > self.rows.len() + self.rows.len() / 4 + 64 {
            self.rows.shrink_to_fit();
            self.from_idxs.shrink_to_fit();
        }
        if self.chunks.capacity() > self.chunks.len() + self.chunks.len() / 4 + 8 {
            self.chunks.shrink_to_fit();
        }
        if self.tail_text.is_empty() && self.tail_text.capacity() > 0 {
            self.tail_text = Vec::new();
        } else if self.tail_text.capacity() > self.tail_text.len().max(4096).saturating_mul(2) {
            self.tail_text.shrink_to_fit();
        }
        if self.seats.capacity() > self.seats.len() + 8 {
            self.seats.shrink_to_fit();
        }
    }

    fn live_payload_bytes(&self) -> u64 {
        (self.sealed_chunk_bytes.saturating_add(self.tail_text.len()) as u64).saturating_add(
            (self.rows.len() as u64)
                .saturating_mul((std::mem::size_of::<CachedRow>() + std::mem::size_of::<u16>()) as u64),
        )
    }

    fn recompute_heap(&mut self) {
        let seat_strings: usize = self.seats.iter().map(|s| s.len()).sum();
        let total = (self.key_heap_bytes as usize)
            .saturating_add(self.probe.capacity())
            .saturating_add(self.rows.capacity() * std::mem::size_of::<CachedRow>())
            .saturating_add(self.from_idxs.capacity() * std::mem::size_of::<u16>())
            .saturating_add(self.chunks.capacity() * std::mem::size_of::<TextChunk>())
            .saturating_add(self.sealed_chunk_bytes)
            .saturating_add(self.tail_text.capacity())
            .saturating_add(self.seats.capacity() * std::mem::size_of::<Box<str>>())
            .saturating_add(seat_strings)
            .saturating_add(self.spill_path.as_ref().map_or(0, |p| p.as_os_str().len()));
        self.heap_bytes = total as u64;
    }
}

impl Drop for HeldSearchRoom {
    fn drop(&mut self) {
        self.drop_spill();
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

    /// Enforce both the room-count cap and the byte cap without scan-thrashing large rooms:
    /// when room count overflows (many small rooms scanned alphabetically), evict the smallest
    /// cold rooms first; when total bytes overflow, evict oldest (LRU) rooms.
    fn evict_to_caps(&mut self, protect: &Path, max_rooms: usize, max_bytes: u64) {
        while self.rooms.len() > max_rooms {
            let Some(victim) = self
                .rooms
                .iter()
                .filter(|(p, _)| p.as_path() != protect)
                .min_by_key(|(_, e)| (e.1, e.2))
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            self.drop_room(&victim, None);
        }
        while self.total > max_bytes {
            let Some(oldest) = self
                .rooms
                .iter()
                .filter(|(p, _)| p.as_path() != protect)
                .min_by_key(|(_, e)| e.2)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            self.drop_room(&oldest, None);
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

pub(crate) fn file_probe(file: &File, len: u64) -> Option<Vec<u8>> {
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

pub(crate) fn read_row_span(file: &File, at: u64, len: u32) -> Result<Option<Row>, ()> {
    let mut buf = vec![0u8; len as usize];
    file.read_exact_at(&mut buf, at).map_err(|_| ())?;
    let Ok(text_line) = std::str::from_utf8(&buf) else {
        return Ok(None);
    };
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text_line) else {
        return Ok(None);
    };
    Ok(Some(m))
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

/// Destination for matches scanned out of [`HeldSearchRoom`]: newest bounded spans or full seat/day counts.
pub(crate) enum CachedSink<'a> {
    Hits(&'a mut NewestHits),
    Count(&'a mut crate::search::SeatDay, &'a crate::ownerclock::OwnerClock),
}

#[allow(clippy::too_many_arguments)]
fn scan_row_range(
    rows: &[CachedRow],
    from_idxs: &[u16],
    seats: &[Box<str>],
    row_start: usize,
    row_end: usize,
    raw_buf: &[u8],
    lowered: &str,
    want_seat: Option<u16>,
    cutoff: Option<i64>,
    stop: Option<i64>,
    deadline: Instant,
    sink: &mut CachedSink<'_>,
    room_stopped: &mut bool,
) {
    for idx in (row_start..row_end).rev() {
        if idx & 255 == 0 && Instant::now() >= deadline {
            *room_stopped = true;
            break;
        }
        if want_seat.is_some_and(|w| from_idxs[idx] != w) {
            continue;
        }
        let row = &rows[idx];
        if cutoff.is_some_and(|cut| row.ts_epoch == TS_NONE || row.ts_epoch < cut) {
            continue;
        }
        // A row at or after `stop` is out, the same law the uncached stream keeps.
        if stop.is_some_and(|up| row.ts_epoch == TS_NONE || row.ts_epoch >= up) {
            continue;
        }
        let text_start = if idx == row_start {
            0
        } else {
            rows[idx - 1].text_end as usize
        };
        let text_end = row.text_end as usize;
        let Some(text) = raw_buf.get(text_start..text_end) else {
            continue;
        };
        if !std::str::from_utf8(text).is_ok_and(|t| t.contains(lowered)) {
            continue;
        }
        match sink {
            CachedSink::Hits(hits) => {
                hits.offer_span(Some(row.ts_epoch), row.at, row.len);
            }
            CachedSink::Count(counts, clock) => {
                if row.ts_epoch != TS_NONE {
                    let who = seats.get(from_idxs[idx] as usize).map(Box::as_ref).unwrap_or("");
                    counts.offer_parts(who, row.ts_epoch, clock);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_room_cached(
    file: &File,
    path: &Path,
    meta: &std::fs::Metadata,
    name: &str,
    lowered: &str,
    seat: Option<&str>,
    cutoff: Option<i64>,
    stop: Option<i64>,
    line_cap: u64,
    spill_dir: Option<&Path>,
    deadline: Instant,
    sink: &mut CachedSink<'_>,
    faults: &mut Vec<String>,
) -> CacheSearchOutcome {
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let settled_stamp = crate::statkey::checked_stamp_of(meta).filter(|&s| crate::statkey::is_settled(s));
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
        h.line_cap == line_cap
            && ((settled_stamp.is_some() && h.settled_stamp == settled_stamp && h.len == size)
                || ((h.dev, h.ino) == (dev, ino)
                    && h.len <= size
                    && file_probe(file, h.len).as_ref() == Some(&h.probe)))
    });
    let spill_path = spill_dir.map(|dir| spill_file_path(dir, path));
    let mut h = kept.unwrap_or_else(|| {
        HeldSearchRoom::new(dev, ino, line_cap, key_bytes, spill_path)
    });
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
                    let ts_epoch = encode_ts_epoch(parse_ts_epoch(&field(&m, "ts", "")));
                    let Ok(span_len) = u32::try_from(buf.len()) else {
                        overflowed = true;
                        break;
                    };
                    let Some(from_idx) = h.intern_seat(&from_str) else {
                        overflowed = true;
                        break;
                    };
                    if !h.push_row(line_at, span_len, from_idx, ts_epoch, &text_lower) {
                        overflowed = true;
                        break;
                    }
                    if h.live_payload_bytes() > MAX_ROOM_BYTES {
                        // Too big for the heap cap: move the sealed chunks to the room's spill file
                        // and keep only the row index here, so the room still answers whole searches
                        // instead of streaming its whole JSONL on every call. When spilling is
                        // unavailable or the index alone still exceeds the cap, degrade as before.
                        if !h.migrate_to_spill() || h.live_payload_bytes() > MAX_ROOM_BYTES {
                            overflowed = true;
                            break;
                        }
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
        if h.tail_text.len() >= CHUNK_SYNC_SEAL_MIN {
            h.seal_tail_chunk();
        }
        h.probe = file_probe(file, h.len).unwrap_or_default();
        h.trim_excess_capacity();
        h.recompute_heap();
    }

    let mut room_stopped = sync_stopped;
    if sync_unreadable {
        faults.push(format!("{name} (unreadable)"));
    } else if !sync_stopped {
        // Newest first: the unterminated last line, the unsealed rows, then the sealed chunks from the last.
        if let Some(t) = &tail.row {
            let matches_seat = seat.is_none_or(|s| t.from == s);
            let matches_since = cutoff.is_none_or(|cut| t.ts_epoch.is_some_and(|ep| ep >= cut));
            // A row with no timestamp is out under `stop`, as the uncached stream keeps it out.
            let matches_stop = stop.is_none_or(|up| t.ts_epoch.is_some_and(|ep| ep < up));
            if matches_seat && matches_since && matches_stop && t.text_lower.contains(lowered) {
                match sink {
                    CachedSink::Hits(hits) => {
                        hits.offer_span(t.ts_epoch, t.at, t.len);
                    }
                    CachedSink::Count(counts, clock) => {
                        if let Some(ep) = t.ts_epoch {
                            counts.offer_parts(&t.from, ep, clock);
                        }
                    }
                }
            }
        }
        let seat_idx = seat.map(|s| h.find_seat(s));
        if !matches!(seat_idx, Some(None)) {
            let want_seat = seat_idx.flatten();
            let mut scratch = Vec::new();
            let mut cbuf: Vec<u8> = Vec::new();
            if h.tail_row_start < h.rows.len() {
                let tail_skip_cutoff =
                    cutoff.is_some_and(|cut| h.tail_max_ts == TS_NONE || h.tail_max_ts < cut);
                let tail_skip_stop =
                    stop.is_some_and(|up| h.tail_min_ts == TS_NONE || h.tail_min_ts >= up);
                let tail_skip_seat =
                    want_seat.is_some_and(|w| !h.from_idxs[h.tail_row_start..].contains(&w));
                if !tail_skip_cutoff && !tail_skip_stop && !tail_skip_seat {
                    scan_row_range(
                        &h.rows,
                        &h.from_idxs,
                        &h.seats,
                        h.tail_row_start,
                        h.rows.len(),
                        &h.tail_text,
                        lowered,
                        want_seat,
                        cutoff,
                        stop,
                        deadline,
                        sink,
                        &mut room_stopped,
                    );
                }
            }
            for chunk in h.chunks.iter().rev() {
                if room_stopped {
                    break;
                }
                if Instant::now() >= deadline {
                    room_stopped = true;
                    break;
                }
                if cutoff.is_some_and(|cut| chunk.max_ts == TS_NONE || chunk.max_ts < cut) {
                    continue;
                }
                if stop.is_some_and(|up| chunk.min_ts == TS_NONE || chunk.min_ts >= up) {
                    continue;
                }
                if let Some(w) = want_seat {
                    if !h.from_idxs[chunk.row_start..chunk.row_end].contains(&w) {
                        continue;
                    }
                }
                let src: &[u8] = match &chunk.data {
                    ChunkData::Mem(d) => d,
                    ChunkData::Disk { off, len } => {
                        cbuf.clear();
                        cbuf.resize(*len as usize, 0);
                        let read = h
                            .spill
                            .as_ref()
                            .is_some_and(|s| s.file.read_exact_at(&mut cbuf, *off).is_ok());
                        if !read {
                            faults.push(format!("{name} (unreadable)"));
                            break;
                        }
                        &cbuf
                    }
                };
                let raw_buf: &[u8] = if chunk.compressed {
                    if !lz4_decompress(src, chunk.raw_len, &mut scratch) {
                        faults.push(format!("{name} (unreadable)"));
                        break;
                    }
                    &scratch
                } else {
                    src
                };
                scan_row_range(
                    &h.rows,
                    &h.from_idxs,
                    &h.seats,
                    chunk.row_start,
                    chunk.row_end,
                    raw_buf,
                    lowered,
                    want_seat,
                    cutoff,
                    stop,
                    deadline,
                    sink,
                    &mut room_stopped,
                );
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

    h.settled_stamp = if h.len == size { settled_stamp } else { None };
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
    all.evict_to_caps(path, MAX_HELD_ROOMS, MAX_HELD_BYTES);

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn lz4_roundtrip_handles_repetitive_prose_utf8_and_incompressible() {
        assert!(lz4_compress(b"").is_none());
        assert!(lz4_compress(b"short text").is_none());

        // Overlapping RLE match (offset = 1).
        let rle = vec![b'a'; 8192];
        let comp_rle = lz4_compress(&rle).expect("rle compresses");
        assert!(comp_rle.len() < 128, "expected tiny RLE block, got {}", comp_rle.len());
        let mut out = Vec::new();
        assert!(lz4_decompress(&comp_rle, rle.len(), &mut out));
        assert_eq!(out, rle);

        // Realistic lowercased chat prose with multi-byte UTF-8.
        let mut prose = Vec::new();
        for i in 0..320 {
            let line = format!(
                "land perf(chat): seat=worker-{:02} sha=7c9c5840a90e status=green row={i} résumé café — verified\n",
                i % 7
            );
            prose.extend_from_slice(line.as_bytes());
        }
        let comp_prose = lz4_compress(&prose).expect("prose compresses");
        assert!(
            comp_prose.len() * 3 < prose.len(),
            "expected >3x compression on chat prose: raw={} comp={}",
            prose.len(),
            comp_prose.len()
        );
        assert!(lz4_decompress(&comp_prose, prose.len(), &mut out));
        assert_eq!(out, prose);

        // Pseudo-random incompressible payload returns None (stored raw, never expanded).
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut noise = vec![0u8; 4096];
        for b in &mut noise {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            *b = (rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8;
        }
        assert!(lz4_compress(&noise).is_none());

        // Corrupt compressed payload fails closed.
        assert!(!lz4_decompress(&[0xFF, 0xFF], 128, &mut out));
        assert!(!lz4_decompress(&[0x10, b'a', 0x00, 0x00], 10, &mut out));
    }

    #[test]
    fn compact_chunked_search_cuts_ram_and_preserves_exact_lookup_and_invalidation() {
        assert_eq!(std::mem::size_of::<CachedRow>(), 24);

        let dir = std::env::temp_dir().join(format!(
            "g5-search-cache-compact-unit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("room.jsonl");

        // Write ~320 KiB of realistic chat prose across multiple sealed 64 KiB chunks + 1 oversized >64 KiB row.
        let mut raw_text_bytes = 0usize;
        {
            let mut fh = std::fs::File::create(&path).unwrap();
            for i in 0..1000usize {
                let seat = if i % 4 == 0 { "seat-alpha" } else { "seat-beta" };
                let ts = if i < 500 {
                    "2026-01-01T00:00:00Z"
                } else {
                    "2026-12-18T10:00:00Z"
                };
                let text = if i == 42 {
                    "early-sealed-needle status=green path=rust/crates/fleetd-chat/src/search_cache.rs".to_string()
                } else if i == 600 {
                    let big = "oversized-chunk-marker ".repeat(3200);
                    format!("Oversized-Needle-Row {big}")
                } else if i == 995 {
                    "recent-tail-needle status=ok path=rust/crates/fleetd-chat/src/search_cache.rs".to_string()
                } else {
                    format!(
                        "ordinary status report row={i:04} seat={seat} path=rust/crates/fleetd-chat/src/search_cache.rs check=clean verify=ok summary=bounded-lru-cache-audit"
                    )
                };
                raw_text_bytes += text.len();
                let line = serde_json::to_string(&json!({
                    "id": format!("r{i:06x}"),
                    "ts": ts,
                    "from": seat,
                    "room": "room",
                    "text": text,
                }))
                .unwrap();
                writeln!(fh, "{line}").unwrap();
            }
            fh.flush().unwrap();
        }

        let spill_dir = dir.join("spill");
        let run_search = |pat: &str, seat: Option<&str>, cutoff: Option<i64>| -> Vec<String> {
            let file = File::open(&path).unwrap();
            let meta = file.metadata().unwrap();
            let mut hits = NewestHits::new(100);
            let mut faults = Vec::new();
            let mut sink = CachedSink::Hits(&mut hits);
            let outcome = search_room_cached(
                &file,
                &path,
                &meta,
                "room",
                &pat.to_lowercase(),
                seat,
                cutoff,
                None,
                1 << 20,
                Some(&spill_dir),
                Instant::now() + Duration::from_secs(60),
                &mut sink,
                &mut faults,
            );
            assert!(matches!(outcome, CacheSearchOutcome::Done { room_stopped: false }));
            assert!(faults.is_empty(), "unexpected faults: {faults:?}");
            hits.kept
                .values()
                .filter_map(|hit| match hit {
                    HitRow::Ready(row) => Some(field(row, "id", "")),
                    HitRow::Span { at, len } => read_row_span(&file, *at, *len).ok().flatten().map(|row| field(&row, "id", "")),
                })
                .collect()
        };

        // Sealed early chunk hit, oversized chunk hit, recent tail hit, and cutoff/seat filters.
        assert_eq!(run_search("early-sealed-needle", None, None), vec!["r00002a"]);
        assert_eq!(run_search("oversized-needle-row", Some("seat-alpha"), None), vec!["r000258"]);
        assert_eq!(run_search("oversized-needle-row", Some("seat-beta"), None), Vec::<String>::new());
        let dec_cutoff = parse_ts_epoch("2026-12-01T00:00:00Z");
        assert_eq!(run_search("early-sealed-needle", None, dec_cutoff), Vec::<String>::new());
        assert_eq!(run_search("recent-tail-needle", None, dec_cutoff), vec!["r0003e3"]);

        // Inspect actual held RAM: must be drastically smaller than raw_text_bytes alone!
        let (held_bytes, chunks_count, rows_count) = {
            let all = hold().lock().unwrap();
            let slot = Arc::clone(&all.rooms.get(&path).expect("room cached").0);
            drop(all);
            let g = slot.lock().unwrap();
            let h = g.as_ref().expect("held room");
            (h.heap_bytes, h.chunks.len(), h.rows.len())
        };
        assert_eq!(rows_count, 1000);
        assert!(chunks_count >= 2, "expected multiple sealed chunks, got {chunks_count}");
        assert!(
            (held_bytes as usize) * 3 < raw_text_bytes,
            "expected >3x RAM reduction vs raw text: held={held_bytes} B raw_text={raw_text_bytes} B"
        );

        // Incremental append after sealing stays visible and accurate.
        {
            let mut fh = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                fh,
                "{}",
                json!({
                    "id": "r_append",
                    "ts": "2026-12-18T11:00:00Z",
                    "from": "seat-gamma",
                    "room": "room",
                    "text": "appended-post-seal-needle"
                })
            )
            .unwrap();
        }
        assert_eq!(
            run_search("appended-post-seal-needle", Some("seat-gamma"), dec_cutoff),
            vec!["r_append"]
        );

        // Rewrite invalidation drops old chunks cleanly.
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "id": "r_fresh",
                    "ts": "2026-12-18T12:00:00Z",
                    "from": "seat-alpha",
                    "room": "room",
                    "text": "fresh-rewrite-only"
                })
            ),
        )
        .unwrap();
        assert_eq!(run_search("early-sealed-needle", None, None), Vec::<String>::new());
        assert_eq!(run_search("fresh-rewrite-only", None, None), vec!["r_fresh"]);

        evict(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_cap_eviction_keeps_large_rooms_and_evicts_smallest_first() {
        let mut h = SearchHold::default();
        let big_a = PathBuf::from("/tmp/aaa-big.jsonl");
        let big_b = PathBuf::from("/tmp/aab-big.jsonl");
        h.rooms.insert(big_a.clone(), (Arc::default(), 4_000_000, 1));
        h.rooms.insert(big_b.clone(), (Arc::default(), 2_000_000, 2));
        h.total = 6_000_000;
        for i in 0..10u64 {
            let small = PathBuf::from(format!("/tmp/z-small-{i:02}.jsonl"));
            h.rooms.insert(small.clone(), (Arc::default(), 1_000, 10 + i));
            h.total += 1_000;
            h.evict_to_caps(&small, 4, 32_000_000);
        }
        assert_eq!(h.rooms.len(), 4);
        assert!(h.rooms.contains_key(&big_a), "room-cap eviction must preserve large room A");
        assert!(h.rooms.contains_key(&big_b), "room-cap eviction must preserve large room B");

        // Under byte-cap pressure, oldest room is evicted to enforce strict byte ceiling.
        let newer = PathBuf::from("/tmp/z-small-09.jsonl");
        h.evict_to_caps(&newer, 4, 3_000_000);
        assert!(h.total <= 3_000_000, "byte cap must hold: total={}", h.total);
        assert!(!h.rooms.contains_key(&big_a), "oldest large room evicted under byte cap");
    }

    fn thread_rchar() -> u64 {
        let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
        io.lines()
            .find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse().ok()))
            .unwrap()
    }

    // A room whose held payload would pass MAX_ROOM_BYTES keeps only its row index in heap and
    // spills its sealed text chunks to a per-room file: every row stays searchable, heap stays
    // bounded, and warm searches read the spill file — never the whole JSONL again.
    #[test]
    fn oversized_room_spills_and_stays_correct_and_bounded() {
        let dir = std::env::temp_dir().join(format!(
            "g5-search-cache-spill-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge-room.jsonl");
        let spill_dir = dir.join("spill");
        let spill_file = spill_file_path(&spill_dir, &path);

        // ~70 rows x ~520KB of mostly-random text: lz4 seals it to ~0.8x, so the held payload
        // lands well past MAX_ROOM_BYTES while the JSONL on disk is only modestly larger.
        const ROWS: usize = 70;
        const ROW_TEXT: usize = 520_000;
        {
            // One random pool; each row takes a fresh slice so chunks stay incompressible.
            let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut next = move || {
                rng ^= rng >> 12;
                rng ^= rng << 25;
                rng ^= rng >> 27;
                rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56
            };
            let alpha = b"abcdefghijklmnopqrstuvwxyz0123456789 ";
            let rand_len = ROW_TEXT * 3 / 4;
            let pool_len = ROWS * rand_len + 16;
            let pool: Vec<u8> = (0..pool_len).map(|_| alpha[(next() % 37) as usize]).collect();
            let prose = "the quick brown fox jumps over the lazy dog. ".repeat(2600);
            let mut fh = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            for i in 0..ROWS {
                let mut text = String::with_capacity(ROW_TEXT + 64);
                text.push_str(std::str::from_utf8(&pool[i * rand_len..i * rand_len + rand_len]).unwrap());
                text.push_str(&prose);
                let needle = if i == 3 {
                    Some("needle-early")
                } else if i == ROWS / 2 {
                    Some("needle-mid")
                } else if i == ROWS - 1 {
                    Some("needle-late")
                } else {
                    None
                };
                if let Some(n) = needle {
                    text.insert_str(0, n);
                    text.push(' ');
                }
                let seat = if i == ROWS - 1 { "seat-beta" } else { "seat-alpha" };
                let ts = if i + 5 >= ROWS {
                    "2026-12-20T00:00:00Z"
                } else {
                    "2026-01-01T00:00:00Z"
                };
                let line = serde_json::to_string(&json!({
                    "id": format!("h{i:05x}"),
                    "ts": ts,
                    "from": seat,
                    "room": "huge-room",
                    "text": text,
                }))
                .unwrap();
                writeln!(fh, "{line}").unwrap();
            }
            fh.flush().unwrap();
        }
        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(file_len > 30 * 1024 * 1024, "test room must be large, got {file_len}");

        let run_search = |pat: &str, seat: Option<&str>, cutoff: Option<i64>| -> (CacheSearchOutcome, Vec<String>) {
            let file = File::open(&path).unwrap();
            let meta = file.metadata().unwrap();
            let mut hits = NewestHits::new(100);
            let mut faults = Vec::new();
            let mut sink = CachedSink::Hits(&mut hits);
            let outcome = search_room_cached(
                &file,
                &path,
                &meta,
                "huge-room",
                &pat.to_lowercase(),
                seat,
                cutoff,
                None,
                1 << 20,
                Some(&spill_dir),
                Instant::now() + Duration::from_secs(120),
                &mut sink,
                &mut faults,
            );
            assert!(faults.is_empty(), "unexpected faults: {faults:?}");
            let ids = hits
                .kept
                .values()
                .filter_map(|hit| match hit {
                    HitRow::Ready(row) => Some(field(row, "id", "")),
                    HitRow::Span { at, len } => read_row_span(&file, *at, *len)
                        .ok()
                        .flatten()
                        .map(|row| field(&row, "id", "")),
                })
                .collect();
            (outcome, ids)
        };

        // Cold search: syncs the room, exceeds MAX_ROOM_BYTES, spills, and still answers.
        let (outcome, ids) = run_search("needle-early", None, None);
        assert!(
            matches!(outcome, CacheSearchOutcome::Done { room_stopped: false }),
            "cold search must complete from the spilled cache, not fall back"
        );
        assert_eq!(ids, vec!["h00003".to_string()]);

        // The room must be held — not dropped to the stream fallback — with heap bounded and
        // every sealed chunk on disk.
        {
            let held = hold().lock().unwrap();
            let entry = held
                .rooms
                .get(&path)
                .unwrap_or_else(|| panic!("oversized room must stay cached after spill"));
            let slot = Arc::clone(&entry.0);
            drop(held);
            let guard = slot.lock().unwrap();
            let h = guard.as_ref().expect("held slot must be populated");
            assert!(
                h.heap_bytes < MAX_ROOM_BYTES,
                "spilled room heap {} must stay under MAX_ROOM_BYTES {}",
                h.heap_bytes,
                MAX_ROOM_BYTES
            );
            assert!(
                h.chunks.iter().all(|c| matches!(c.data, ChunkData::Disk { .. })),
                "every sealed chunk must be spilled"
            );
            assert!(!h.chunks.is_empty(), "spilled room must retain its chunk index");
        }
        assert!(spill_file.exists(), "spill file must exist at {}", spill_file.display());
        let spill_len = std::fs::metadata(&spill_file).unwrap().len();
        assert!(spill_len > 20 * 1024 * 1024, "spill file must hold the sealed text, got {spill_len}");

        // Warm searches stay correct across seat and cutoff filters, and each one reads at
        // most the spill bytes its chunks need — never the whole JSONL again.
        let before = thread_rchar();
        let (_, ids) = run_search("needle-mid", None, None);
        assert_eq!(ids, vec!["h00023".to_string()]);
        let unfiltered_read = thread_rchar() - before;
        assert!(
            unfiltered_read < file_len,
            "unfiltered warm search read {unfiltered_read} bytes, must stay under room size {file_len}"
        );

        let (_, ids) = run_search("needle-late", Some("seat-alpha"), None);
        assert!(ids.is_empty(), "seat filter must exclude seat-beta row: {ids:?}");
        let (_, ids) = run_search("needle-late", Some("seat-beta"), None);
        assert_eq!(ids, vec!["h00045".to_string()]);
        let cutoff = parse_ts_epoch("2026-12-01T00:00:00Z");
        let (_, ids) = run_search("needle-early", None, cutoff);
        assert!(ids.is_empty(), "cutoff must exclude old rows: {ids:?}");

        // A seat-filtered hit reads only the chunks that can hold the seat — a small slice
        // of the spill, nowhere near the whole room file.
        let before = thread_rchar();
        let (_, ids) = run_search("needle-late", Some("seat-beta"), None);
        assert_eq!(ids, vec!["h00045".to_string()]);
        let filtered_read = thread_rchar() - before;
        assert!(
            filtered_read * 8 < file_len,
            "seat-filtered search read {filtered_read} bytes, must stay under 1/8 of room size {file_len}"
        );

        // Appends keep working through the spill: a new row is found on the next search.
        {
            let mut fh = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            let line = serde_json::to_string(&json!({
                "id": "hfffff",
                "ts": "2026-12-21T00:00:00Z",
                "from": "seat-gamma",
                "room": "huge-room",
                "text": "needle-appended row",
            }))
            .unwrap();
            writeln!(fh, "{line}").unwrap();
        }
        let (_, ids) = run_search("needle-appended", None, None);
        assert_eq!(ids, vec!["hfffff".to_string()]);

        // Eviction removes the spill file with the room.
        evict(&path);
        assert!(!spill_file.exists(), "spill file must be removed on eviction");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
