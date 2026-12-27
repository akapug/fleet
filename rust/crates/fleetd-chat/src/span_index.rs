//! Bounded, purely in-memory, incremental per-room byte-span index for `fleetd-chat`.
//!
//! Eliminates repeated full-file `read_room_all` / oversized `rows::read_checked` scans on
//! hot write/lookup/poll paths (`post::commit_row`, `post::reply`, `ackop::tell_asker`,
//! `delivery::consume`, `duty_ops::op_rows`,
//! `read::list_rooms`, and `postop::Poster::{commit, echo}`).
//!
//! - Zero disk writes: all state lives in a strictly bounded LRU (`MAX_HELD_ROOMS` rooms and
//!   `MAX_HELD_BYTES` total heap bytes), registered in `crate::heap_census()`.
//! - Append-only incremental sync: tracks `(dev, ino, len, mtime, head+tail probe)` per room
//!   path and reads only bytes appended after `len`. Truncation, atomic rename/rotation,
//!   in-place overwrite, or unlink immediately invalidates and rebuilds cleanly from byte 0.
//! - Unterminated trailing lines are evaluated per-call via a lightweight `TailOverlay` without
//!   advancing the cached `len`, matching `crate::rows::read_checked`.

use crate::error::{ChatError, Result};
use crate::store::ChatStore;
use crate::types::ChatRow;
use fleetd_infra::heap::{over_budget, peek, Reading, Skip};
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Head/tail bytes sampled to detect same-inode in-place rewrites (matching `rows.rs`).
const PROBE_BYTES: u64 = 64;

/// Maximum number of room span indexes held simultaneously in memory.
pub(crate) const MAX_HELD_ROOMS: usize = 2048;

/// Maximum total heap bytes across all held room span indexes (32 MiB).
pub(crate) const MAX_HELD_BYTES: u64 = 32 * 1024 * 1024;

/// Byte range `[at, at + len)` of one JSONL line inside a room file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowSpan {
    at: u64,
    len: u64,
}

/// First ordinal, last ordinal, and occurrence count of a `ChatRow.id` in valid `ChatRow` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdPos {
    first: u32,
    last: u32,
    count: u32,
}

/// First and last byte spans for a non-`ChatRow` JSON object carrying a string `"id"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawIdSpans {
    first: RowSpan,
    last: RowSpan,
}

/// One legacy in-room ack row indexed by byte span (carrying `"ack"`).
#[derive(Debug, Clone)]
struct AckEntry {
    span: RowSpan,
    from: String,
    ids: Vec<String>,
    withdrawn: bool,
}

/// Sentinel stored in `ts_epochs` when a row's `ts` parses as neither a Fleet stamp nor ISO UTC.
const TS_NONE: i64 = i64::MIN;

/// Encode a row timestamp into a single `i64` slot:
/// - `ep * 2` (even): parsed by `crate::readop::parse_ts_epoch` (eligible for `--recent` filtering)
/// - `(ep * 2) | 1` (odd): parsed only by `UtcTimestamp::parse_iso_utc` (e.g. fractional seconds / offset),
///   still indexed via `ts_epochs` + bounded `pread` instead of bloating `by_ts_noniso`
/// - `TS_NONE`: non-ISO timestamp stored in `by_ts_noniso`
fn encode_ts_slot(ts: &str) -> i64 {
    if let Some(shifted) = crate::readop::parse_ts_epoch(ts)
        .and_then(|ep| ep.checked_mul(2))
        .filter(|&v| v != TS_NONE)
    {
        return shifted;
    }
    if let Some(shifted) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts)
        .and_then(|utc| utc.unix_parts().0.checked_mul(2))
        .filter(|&v| v != TS_NONE)
    {
        return shifted | 1;
    }
    TS_NONE
}

/// Decode an even `ts_epochs` slot (tagged by `encode_ts_slot` for Fleet stamps) for `--recent` filtering.
fn decode_recent_epoch(slot: i64) -> Option<i64> {
    (slot != TS_NONE && (slot & 1) == 0).then_some(slot >> 1)
}

fn hash_table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    let cap = map.capacity();
    if cap == 0 {
        return 0;
    }
    let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
    let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
    buckets.saturating_mul(std::mem::size_of::<(K, V)>().saturating_add(1))
}

/// Compact incremental index of one room file up to byte offset `len` (always a `\n` boundary).
struct HeldIndex {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    stamp: Option<crate::statkey::Stamp>,
    probe: Vec<u8>,
    spans: Vec<RowSpan>,
    by_id: HashMap<Box<str>, IdPos>,
    /// Rare fallback for rows whose `ts` does not parse as an ISO epoch (`ts_epoch == i64::MIN`).
    /// Parseable ISO timestamps resolve via `ts_epochs` + bounded `pread`, saving ~95 B/row.
    by_ts_noniso: HashMap<Box<str>, u32>,
    by_idem: HashMap<Box<str>, u32>,
    raw_obj_by_id: HashMap<Box<str>, RawIdSpans>,
    raw_obj_count: usize,
    acks: Vec<AckEntry>,
    non_empty_lines: usize,
    undecodable: bool,
    has_duplicate_ids: bool,
    has_legacy_rts_reply: bool,
    react_ords: Vec<u32>,
    ts_epochs: Vec<i64>,
    reply_counts: HashMap<Box<str>, u32>,
    last_meta: Option<(Box<str>, Box<str>)>,
    key_heap_bytes: u64,
    heap_bytes: u64,
}

impl HeldIndex {
    fn new(dev: u64, ino: u64, mtime_sec: i64, mtime_nsec: i64) -> Self {
        Self {
            dev,
            ino,
            len: 0,
            mtime_sec,
            mtime_nsec,
            stamp: None,
            probe: Vec::new(),
            spans: Vec::new(),
            by_id: HashMap::new(),
            by_ts_noniso: HashMap::new(),
            by_idem: HashMap::new(),
            raw_obj_by_id: HashMap::new(),
            raw_obj_count: 0,
            acks: Vec::new(),
            non_empty_lines: 0,
            undecodable: false,
            has_duplicate_ids: false,
            has_legacy_rts_reply: false,
            react_ords: Vec::new(),
            ts_epochs: Vec::new(),
            reply_counts: HashMap::new(),
            last_meta: None,
            key_heap_bytes: 0,
            heap_bytes: 0,
        }
    }

    fn record_ack(&mut self, span: RowSpan, from: String, ids: Vec<String>, withdrawn: bool) {
        let extra = from.capacity()
            + ids.capacity() * std::mem::size_of::<String>()
            + ids.iter().map(String::capacity).sum::<usize>();
        self.key_heap_bytes = self.key_heap_bytes.saturating_add(extra as u64);
        self.acks.push(AckEntry { span, from, ids, withdrawn });
    }

    #[allow(clippy::too_many_arguments)]
    fn record_chat_row(
        &mut self,
        span: RowSpan,
        id: Option<String>,
        ts: String,
        from: String,
        idem_key: Option<String>,
        ack: Option<(String, Vec<String>, bool)>,
        is_react: bool,
        reply_to: Option<String>,
        has_legacy_rts: bool,
        ts_epoch: i64,
    ) {
        let ord = self.spans.len();
        let ord_u32 = u32::try_from(ord).unwrap_or(u32::MAX);
        self.spans.push(span);
        self.ts_epochs.push(ts_epoch);
        if is_react {
            self.react_ords.push(ord_u32);
        } else {
            if let Some(rt) = reply_to {
                if let Some(cnt) = self.reply_counts.get_mut(rt.as_str()) {
                    *cnt = cnt.saturating_add(1);
                } else {
                    let key: Box<str> = rt.into_boxed_str();
                    self.key_heap_bytes = self.key_heap_bytes.saturating_add(key.len() as u64);
                    self.reply_counts.insert(key, 1);
                }
            }
            if has_legacy_rts {
                self.has_legacy_rts_reply = true;
            }
        }
        if let Some(id) = id {
            if self.raw_obj_by_id.contains_key(id.as_str()) {
                self.has_duplicate_ids = true;
            }
            if let Some(pos) = self.by_id.get_mut(id.as_str()) {
                pos.last = ord_u32;
                pos.count = pos.count.saturating_add(1);
                self.has_duplicate_ids = true;
            } else {
                let key: Box<str> = id.into_boxed_str();
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(key.len() as u64);
                self.by_id.insert(key, IdPos { first: ord_u32, last: ord_u32, count: 1 });
            }
        }
        if let Some(idem) = idem_key {
            if let Some(slot) = self.by_idem.get_mut(idem.as_str()) {
                *slot = ord_u32;
            } else {
                let key: Box<str> = idem.into_boxed_str();
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(key.len() as u64);
                self.by_idem.insert(key, ord_u32);
            }
        }
        if ts_epoch == TS_NONE {
            if let Some(slot) = self.by_ts_noniso.get_mut(ts.as_str()) {
                *slot = ord_u32;
            } else {
                let ts_key: Box<str> = ts.as_str().into();
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(ts_key.len() as u64);
                self.by_ts_noniso.insert(ts_key, ord_u32);
            }
        }
        if let Some((ack_from, ack_ids, withdrawn)) = ack {
            self.record_ack(span, ack_from, ack_ids, withdrawn);
        }
        self.last_meta = Some((ts.into_boxed_str(), from.into_boxed_str()));
    }

    fn record_raw_obj(
        &mut self,
        id: Option<String>,
        span: RowSpan,
        ack: Option<(String, Vec<String>, bool)>,
    ) {
        self.raw_obj_count = self.raw_obj_count.saturating_add(1);
        if let Some(id) = id {
            if self.by_id.contains_key(id.as_str()) {
                self.has_duplicate_ids = true;
            }
            if let Some(slot) = self.raw_obj_by_id.get_mut(id.as_str()) {
                slot.last = span;
                self.has_duplicate_ids = true;
            } else {
                let key: Box<str> = id.into_boxed_str();
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(key.len() as u64);
                self.raw_obj_by_id.insert(key, RawIdSpans { first: span, last: span });
            }
        }
        if let Some((ack_from, ack_ids, withdrawn)) = ack {
            self.record_ack(span, ack_from, ack_ids, withdrawn);
        }
    }

    fn shrink_initial(&mut self) {
        self.spans.shrink_to_fit();
        self.ts_epochs.shrink_to_fit();
        self.react_ords.shrink_to_fit();
        self.acks.shrink_to_fit();
        self.by_id.shrink_to_fit();
        self.by_ts_noniso.shrink_to_fit();
        self.by_idem.shrink_to_fit();
        self.raw_obj_by_id.shrink_to_fit();
        self.reply_counts.shrink_to_fit();
    }

    fn refresh_heap_bytes(&mut self) {
        let spans = self.spans.capacity() * std::mem::size_of::<RowSpan>();
        let acks = self.acks.capacity() * std::mem::size_of::<AckEntry>();
        let react_ords = self.react_ords.capacity() * std::mem::size_of::<u32>();
        let ts_epochs = self.ts_epochs.capacity() * std::mem::size_of::<i64>();
        let tables = hash_table_bytes(&self.by_id)
            + hash_table_bytes(&self.by_ts_noniso)
            + hash_table_bytes(&self.by_idem)
            + hash_table_bytes(&self.raw_obj_by_id)
            + hash_table_bytes(&self.reply_counts);
        let last = self
            .last_meta
            .as_ref()
            .map_or(0, |(ts, from)| ts.len() + from.len());
        self.heap_bytes =
            (spans + acks + react_ords + ts_epochs + tables + self.probe.capacity() + last) as u64
                + self.key_heap_bytes;
    }
}

/// Parsed fields of at most one unterminated trailing line at EOF (evaluated per-call, never cached).
#[derive(Default)]
struct TailOverlay {
    chat_row: Option<TailChatRow>,
    raw_obj: Option<(String, RowSpan)>,
    has_raw_obj: bool,
    ack: Option<AckEntry>,
    non_empty_line: bool,
    undecodable: bool,
}

struct TailChatRow {
    span: RowSpan,
    id: Option<String>,
    ts: String,
    from: String,
    idem_key: Option<String>,
    is_react: bool,
    reply_to: Option<String>,
    has_legacy_rts: bool,
    ts_epoch: i64,
}

type IndexSlot = Arc<Mutex<Option<HeldIndex>>>;

#[derive(Default)]
struct IndexHold {
    rooms: HashMap<PathBuf, (IndexSlot, u64, u64)>,
    total: u64,
    tick: u64,
}

impl IndexHold {
    fn drop_room(&mut self, path: &Path, slot: Option<&IndexSlot>) -> Option<IndexSlot> {
        if slot.is_none_or(|s| self.rooms.get(path).is_some_and(|e| Arc::ptr_eq(&e.0, s))) {
            if let Some(gone) = self.rooms.remove(path) {
                self.total = self.total.saturating_sub(gone.1);
                return Some(gone.0);
            }
        }
        None
    }
}

fn hold() -> &'static Mutex<IndexHold> {
    static HOLD: OnceLock<Mutex<IndexHold>> = OnceLock::new();
    HOLD.get_or_init(Default::default)
}

fn probe(file: &File, len: u64) -> Option<Vec<u8>> {
    let take = PROBE_BYTES.min(len) as usize;
    let mut head = vec![0u8; take];
    file.read_exact_at(&mut head, 0).ok()?;
    let mut tail = vec![0u8; take];
    file.read_exact_at(&mut tail, len - take as u64).ok()?;
    head.push(0);
    head.extend(tail);
    Some(head)
}

fn open_room_regular(path: &Path) -> Result<Option<(File, std::fs::Metadata)>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    Ok(Some((file, meta)))
}

enum ClassifiedLine {
    Blank,
    ChatRow {
        id: Option<String>,
        ts: String,
        from: String,
        idem_key: Option<String>,
        ack: Option<(String, Vec<String>, bool)>,
        is_react: bool,
        reply_to: Option<String>,
        has_legacy_rts: bool,
        ts_epoch: i64,
    },
    RawObj {
        id: Option<String>,
        ack: Option<(String, Vec<String>, bool)>,
    },
    Other,
}

fn extract_ack_ids(
    ack: Option<&serde_json::Value>,
    acks: Option<&serde_json::Value>,
    ackstate: Option<&serde_json::Value>,
) -> Option<(Vec<String>, bool)> {
    let Some(serde_json::Value::String(one)) = ack else { return None };
    if one.is_empty() {
        return None;
    }
    let withdrawn = ackstate.and_then(serde_json::Value::as_str) == Some("withdrawn");
    if let Some(serde_json::Value::Array(many)) = acks {
        let ids: Option<Vec<String>> = many
            .iter()
            .map(|a| a.as_str().filter(|s| !s.is_empty()).map(str::to_string))
            .collect();
        if let Some(ids) = ids.filter(|ids| ids.first() == Some(one)) {
            return Some((ids, withdrawn));
        }
    }
    Some((vec![one.clone()], withdrawn))
}

fn classify_line(raw: &[u8]) -> ClassifiedLine {
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return ClassifiedLine::Blank;
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        if let Ok(row) = serde_json::from_str::<ChatRow>(text) {
            let ack = extract_ack_ids(
                row.extra.get("ack"),
                row.extra.get("acks"),
                row.extra.get("ackstate"),
            )
            .map(|(ids, withdrawn)| (row.from.clone(), ids, withdrawn));
            let is_react = row.react.as_deref().is_some_and(|s| !s.is_empty());
            let reply_to = row.reply_to.filter(|s| !s.is_empty());
            let has_legacy_rts =
                !is_react && reply_to.is_none() && row.rts.as_deref().is_some_and(|s| !s.is_empty());
            let ts_epoch = encode_ts_slot(&row.ts);
            return ClassifiedLine::ChatRow {
                id: row.id,
                ts: row.ts,
                from: row.from,
                idem_key: row.idem_key,
                ack,
                is_react,
                reply_to,
                has_legacy_rts,
                ts_epoch,
            };
        }
    }
    let lossy = String::from_utf8_lossy(raw);
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&lossy) {
        let id = map.get("id").and_then(serde_json::Value::as_str).map(str::to_owned);
        let ack = extract_ack_ids(map.get("ack"), map.get("acks"), map.get("ackstate")).map(
            |(ids, withdrawn)| {
                let from =
                    crate::render::py_str(map.get("from").unwrap_or(&serde_json::Value::Null));
                (from, ids, withdrawn)
            },
        );
        return ClassifiedLine::RawObj { id, ack };
    }
    ClassifiedLine::Other
}

fn sync_from_offset(file: &File, h: &mut HeldIndex, size: u64) -> Result<TailOverlay> {
    let mut tail = TailOverlay::default();
    if h.len >= size {
        return Ok(tail);
    }
    let was_empty = h.len == 0;
    let mut reader = file;
    reader.seek(SeekFrom::Start(h.len))?;
    let want = size - h.len;
    let mut lines = fleetd_infra::lines::Lines::new(reader.take(want), h.len);
    let mut advanced = false;
    while let Some(line) = lines.next_line().map_err(ChatError::Io)? {
        let span = RowSpan { at: line.at, len: line.len };
        let long = if line.over_long {
            fleetd_infra::lines::read_span(file, line.at, line.len).ok()
        } else {
            None
        };
        let raw_opt: Option<&[u8]> = if line.over_long {
            long.as_deref().map(|b| b.strip_suffix(b"\n").unwrap_or(b))
        } else {
            Some(line.bytes())
        };
        if let Some(raw) = raw_opt {
            if !raw.is_empty() {
                if line.terminated {
                    h.non_empty_lines = h.non_empty_lines.saturating_add(1);
                } else {
                    tail.non_empty_line = true;
                }
            }
            if std::str::from_utf8(raw).is_err() {
                if line.terminated {
                    h.undecodable = true;
                } else {
                    tail.undecodable = true;
                }
            }
            match classify_line(raw) {
                ClassifiedLine::Blank | ClassifiedLine::Other => {}
                ClassifiedLine::ChatRow {
                    id,
                    ts,
                    from,
                    idem_key,
                    ack,
                    is_react,
                    reply_to,
                    has_legacy_rts,
                    ts_epoch,
                } => {
                    if line.terminated {
                        h.record_chat_row(
                            span,
                            id,
                            ts,
                            from,
                            idem_key,
                            ack,
                            is_react,
                            reply_to,
                            has_legacy_rts,
                            ts_epoch,
                        );
                    } else {
                        if let Some((ack_from, ack_ids, withdrawn)) = ack {
                            tail.ack = Some(AckEntry {
                                span,
                                from: ack_from,
                                ids: ack_ids,
                                withdrawn,
                            });
                        }
                        tail.chat_row = Some(TailChatRow {
                            span,
                            id,
                            ts,
                            from,
                            idem_key,
                            is_react,
                            reply_to,
                            has_legacy_rts,
                            ts_epoch,
                        });
                    }
                }
                ClassifiedLine::RawObj { id, ack } => {
                    if line.terminated {
                        h.record_raw_obj(id, span, ack);
                    } else {
                        tail.has_raw_obj = true;
                        if let Some((ack_from, ack_ids, withdrawn)) = ack {
                            tail.ack = Some(AckEntry {
                                span,
                                from: ack_from,
                                ids: ack_ids,
                                withdrawn,
                            });
                        }
                        if let Some(id) = id {
                            tail.raw_obj = Some((id, span));
                        }
                    }
                }
            }
        }
        if line.terminated {
            h.len = line.at + line.len;
            advanced = true;
        }
    }
    if advanced && h.len > 0 {
        h.probe = probe(file, h.len).unwrap_or_default();
        if was_empty {
            h.shrink_initial();
        }
    }
    h.refresh_heap_bytes();
    Ok(tail)
}

/// Sync the room span index for `path` (reading only bytes appended since the cached offset)
/// and invoke `f` with the open file descriptor, synced index, and any unterminated trailing line.
fn with_synced<T>(
    path: &Path,
    f: impl FnOnce(&File, &HeldIndex, &TailOverlay) -> Result<T>,
) -> Result<Option<T>> {
    let Some((file, meta)) = open_room_regular(path)? else {
        let evicted = hold().lock().unwrap_or_else(|e| e.into_inner()).drop_room(path, None);
        drop(evicted);
        return Ok(None);
    };
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let (mtime_sec, mtime_nsec) = (meta.mtime(), meta.mtime_nsec());
    let path_buf = path.to_path_buf();

    let slot = {
        let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
        all.tick = all.tick.wrapping_add(1);
        let tick = all.tick;
        let entry = all.rooms.entry(path_buf.clone()).or_insert_with(|| (Arc::default(), 0, tick));
        entry.2 = tick;
        Arc::clone(&entry.0)
    };

    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let kept = guard.take().filter(|h| {
        (h.dev, h.ino) == (dev, ino)
            && h.len <= size
            && !(size == h.len && (h.mtime_sec, h.mtime_nsec) != (mtime_sec, mtime_nsec))
            && (h.len == 0 || probe(&file, h.len).as_ref() == Some(&h.probe))
    });
    let mut h = kept.unwrap_or_else(|| HeldIndex::new(dev, ino, mtime_sec, mtime_nsec));
    let tail = sync_from_offset(&file, &mut h, size)?;
    h.mtime_sec = mtime_sec;
    h.mtime_nsec = mtime_nsec;
    h.stamp = if h.len == size && tail.chat_row.is_none() && !tail.non_empty_line {
        crate::statkey::checked_stamp_of(&meta)
    } else {
        None
    };

    let out = f(&file, &h, &tail)?;

    let kept_bytes = h.heap_bytes;
    let fits = kept_bytes <= MAX_HELD_BYTES;
    *guard = fits.then_some(h);
    drop(guard);

    let mut evicted = Vec::new();
    {
        let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
        if !fits {
            if let Some(gone) = all.drop_room(&path_buf, Some(&slot)) {
                evicted.push(gone);
            }
        } else if let Some(old) = all
            .rooms
            .get_mut(&path_buf)
            .filter(|e| Arc::ptr_eq(&e.0, &slot))
            .map(|e| std::mem::replace(&mut e.1, kept_bytes))
        {
            all.total = all.total.saturating_sub(old).saturating_add(kept_bytes);
        }
        while all.total > MAX_HELD_BYTES || all.rooms.len() > MAX_HELD_ROOMS {
            let Some(oldest) = all
                .rooms
                .iter()
                .filter(|(p, _)| **p != path_buf)
                .min_by_key(|(_, e)| e.2)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            if let Some(gone) = all.drop_room(&oldest, None) {
                evicted.push(gone);
            }
        }
    }
    drop(evicted);
    Ok(Some(out))
}

fn read_chat_row_at(file: &File, span: RowSpan) -> Result<ChatRow> {
    let bytes = fleetd_infra::lines::read_span(file, span.at, span.len).map_err(ChatError::Io)?;
    let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let text = std::str::from_utf8(raw)
        .map_err(|e| ChatError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
    serde_json::from_str::<ChatRow>(text).map_err(ChatError::Json)
}

fn read_json_obj_at(file: &File, span: RowSpan) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let bytes = fleetd_infra::lines::read_span(file, span.at, span.len).map_err(ChatError::Io)?;
    let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let text = String::from_utf8_lossy(raw);
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(map)) => Ok(Some(map)),
        _ => Ok(None),
    }
}

fn last_span_by_id(h: &HeldIndex, tail: &TailOverlay, id: &str) -> Option<RowSpan> {
    if let Some(t) = &tail.chat_row {
        if t.id.as_deref() == Some(id) {
            return Some(t.span);
        }
    }
    h.by_id.get(id).map(|p| h.spans[p.last as usize])
}

fn last_span_by_idem(h: &HeldIndex, tail: &TailOverlay, key: &str) -> Option<RowSpan> {
    if let Some(t) = &tail.chat_row {
        if t.idem_key.as_deref() == Some(key) {
            return Some(t.span);
        }
    }
    h.by_idem.get(key).map(|&ord| h.spans[ord as usize])
}

/// Match result for `post::commit_row` checking both `row_key` and `idem_key` in one incremental pass.
pub(crate) enum CommitPrior {
    None,
    ByRowKey(Box<ChatRow>),
    ByIdemKey(Box<ChatRow>),
}

/// Rows in `room` strictly newer than `after_epoch_s`, newest first, bounded by `max_rows`.
/// Uses the incremental span index's `ts_epochs` so rows at or before `after_epoch_s` are never read.
pub(crate) fn recent_objs_after(
    store: &ChatStore,
    room: &str,
    after_epoch_s: i64,
    max_rows: usize,
) -> Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    let path = store.room_path(room);
    let Some(rows) = with_synced(&path, |file, h, tail| {
        let mut out = Vec::new();
        let decode = |slot: i64| (slot != TS_NONE).then_some(slot >> 1);
        if let Some(t) = &tail.chat_row {
            if decode(t.ts_epoch).is_some_and(|ep| ep > after_epoch_s) && out.len() < max_rows {
                if let Some(obj) = read_json_obj_at(file, t.span)? {
                    out.push(obj);
                }
            }
        }
        for ord in (0..h.spans.len()).rev() {
            if out.len() >= max_rows {
                break;
            }
            let Some(ep) = decode(h.ts_epochs[ord]) else { continue };
            if ep <= after_epoch_s {
                break;
            }
            if let Some(obj) = read_json_obj_at(file, h.spans[ord])? {
                out.push(obj);
            }
        }
        Ok(out)
    })?
    else {
        return Ok(Vec::new());
    };
    Ok(rows)
}

/// Look up any prior `ChatRow` matching `wanted_id` (for `row_key`) or `idem_key` in one pass.
pub(crate) fn find_prior_for_commit_path(
    path: &Path,
    wanted_id: Option<&str>,
    idem_key: Option<&str>,
) -> Result<CommitPrior> {
    let Some(res) = with_synced(path, |file, h, tail| {
        if let Some(id) = wanted_id {
            if let Some(span) = last_span_by_id(h, tail, id) {
                return Ok(CommitPrior::ByRowKey(Box::new(read_chat_row_at(file, span)?)));
            }
        }
        if let Some(key) = idem_key {
            if let Some(span) = last_span_by_idem(h, tail, key) {
                return Ok(CommitPrior::ByIdemKey(Box::new(read_chat_row_at(file, span)?)));
            }
        }
        Ok(CommitPrior::None)
    })?
    else {
        return Ok(CommitPrior::None);
    };
    Ok(res)
}

/// Find the last valid `ChatRow` matching exact/prefix `id` or exact `ts` (for `post::reply`).
pub(crate) fn find_reply_target_path(path: &Path, reply_to_id: &str) -> Result<Option<ChatRow>> {
    let Some(res) = with_synced(path, |file, h, tail| {
        let mut best_ord: Option<usize> = None;
        let target_slot = encode_ts_slot(reply_to_id);
        if target_slot != TS_NONE {
            for ord in (0..h.ts_epochs.len()).rev() {
                if h.ts_epochs[ord] == target_slot
                    && read_chat_row_at(file, h.spans[ord])?.ts == reply_to_id
                {
                    best_ord = Some(ord);
                    break;
                }
            }
        } else if let Some(&ord) = h.by_ts_noniso.get(reply_to_id) {
            best_ord = Some(ord as usize);
        }
        if let Some(exact) = h.by_id.get(reply_to_id) {
            let last = exact.last as usize;
            best_ord = Some(best_ord.map_or(last, |cur| cur.max(last)));
        }
        for (id, pos) in &h.by_id {
            if id.starts_with(reply_to_id) {
                let last = pos.last as usize;
                best_ord = Some(best_ord.map_or(last, |cur| cur.max(last)));
            }
        }
        let mut best_span = best_ord.map(|ord| h.spans[ord]);
        if let Some(t) = &tail.chat_row {
            let matches = t
                .id
                .as_deref()
                .is_some_and(|id| id == reply_to_id || id.starts_with(reply_to_id))
                || t.ts == reply_to_id;
            if matches {
                best_span = Some(t.span);
            }
        }
        match best_span {
            Some(span) => Ok(Some(read_chat_row_at(file, span)?)),
            None => Ok(None),
        }
    })?
    else {
        return Ok(None);
    };
    Ok(res)
}

/// Whether `path` already has a warm span index held in memory (so querying `span_index` is O(delta)).
pub(crate) fn is_warm_path(path: &Path) -> bool {
    hold()
        .lock()
        .ok()
        .is_some_and(|all| all.rooms.contains_key(path))
}

/// Return true if any valid `ChatRow` in `room` carries `id`, consulting `rowindex` before
/// cold-indexing a large uncached room into `span_index`.
pub(crate) fn has_row_id_fast(store: &ChatStore, room: &str, id: &str) -> Result<bool> {
    if id.is_empty() {
        return Ok(false);
    }
    let path = store.room_path(room);
    if !is_warm_path(&path) {
        if let Some((file, meta)) = open_room_regular(&path)? {
            if let Some(spans) = crate::rowindex::lookup_id_spans_if_clean(
                store,
                room,
                &file,
                meta.dev(),
                meta.ino(),
                meta.len(),
                id,
            ) {
                for (off, end) in spans {
                    if let Ok(row) = read_chat_row_at(&file, RowSpan { at: off, len: end - off }) {
                        if row.id.as_deref() == Some(id) {
                            return Ok(true);
                        }
                    }
                }
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    has_row_id_path(&path, id)
}

/// Return true if any valid `ChatRow` in `path` carries `id`.
pub(crate) fn has_row_id_path(path: &Path, id: &str) -> Result<bool> {
    let Some(found) = with_synced(path, |_file, h, tail| {
        Ok(tail.chat_row.as_ref().is_some_and(|t| t.id.as_deref() == Some(id))
            || h.by_id.contains_key(id))
    })?
    else {
        return Ok(false);
    };
    Ok(found)
}

/// Return the unique 0-based valid `ChatRow` ordinal carrying `id` in `room`, or `None` if 0 or >1.
pub(crate) fn unique_pos_by_id(store: &ChatStore, room: &str, id: &str) -> Result<Option<usize>> {
    let resolved = store.resolve_dm_target(room)?;
    let Some(pos) = with_synced(&store.room_path(&resolved), |_file, h, tail| {
        let base = h.by_id.get(id);
        let tail_hit = tail.chat_row.as_ref().is_some_and(|t| t.id.as_deref() == Some(id));
        let count = base.map_or(0, |p| p.count) + u32::from(tail_hit);
        if count != 1 {
            return Ok(None);
        }
        Ok(Some(base.map_or(h.spans.len(), |p| p.first as usize)))
    })?
    else {
        return Ok(None);
    };
    Ok(pos)
}

/// Find the last valid `ChatRow` carrying `id` in `room` (resolving `.dm-redirect`).
pub(crate) fn find_last_by_id(store: &ChatStore, room: &str, id: &str) -> Result<Option<ChatRow>> {
    let resolved = store.resolve_dm_target(room)?;
    let Some(row) = with_synced(&store.room_path(&resolved), |file, h, tail| {
        match last_span_by_id(h, tail, id) {
            Some(span) => Ok(Some(read_chat_row_at(file, span)?)),
            None => Ok(None),
        }
    })?
    else {
        return Ok(None);
    };
    Ok(row)
}

/// One paged slice of `ChatRow`s past an anchor ID for `chat.rows`.
pub(crate) struct RowsPage {
    pub(crate) rows: Vec<ChatRow>,
    pub(crate) total: usize,
    pub(crate) reset: bool,
    pub(crate) more: bool,
}

/// Read only the rows needed for one `chat.rows` page past `after_id` within `page_bytes`.
pub(crate) fn read_rows_page_path(
    path: &Path,
    after_id: Option<&str>,
    page_bytes: usize,
    spent: &mut usize,
) -> Result<RowsPage> {
    let Some(page) = with_synced(path, |file, h, tail| {
        let total = h.spans.len() + usize::from(tail.chat_row.is_some());
        let (start, reset) = match after_id {
            Some(anchor) => {
                let pos = h.by_id.get(anchor).map(|p| p.first as usize).or_else(|| {
                    tail.chat_row
                        .as_ref()
                        .filter(|t| t.id.as_deref() == Some(anchor))
                        .map(|_| h.spans.len())
                });
                match pos {
                    Some(p) => (p + 1, false),
                    None => (0, true),
                }
            }
            None => (0, false),
        };
        let mut rows = Vec::new();
        let mut more = false;
        for ord in start..total {
            let span = if ord < h.spans.len() {
                h.spans[ord]
            } else {
                tail.chat_row.as_ref().expect("tail ord in range").span
            };
            let row = read_chat_row_at(file, span)?;
            let sz = serde_json::to_vec(&row).map(|b| b.len()).unwrap_or(0);
            if !rows.is_empty() && *spent + sz > page_bytes {
                more = true;
                break;
            }
            *spent += sz;
            rows.push(row);
        }
        Ok(RowsPage { rows, total, reset, more })
    })?
    else {
        return Ok(RowsPage {
            rows: Vec::new(),
            total: 0,
            reset: after_id.is_some(),
            more: false,
        });
    };
    Ok(page)
}

/// Row count and newest row metadata for `read::list_rooms`.
pub(crate) struct SpanSummary {
    pub(crate) rows: usize,
    pub(crate) last_ts: Option<String>,
    pub(crate) last_from: Option<String>,
}

/// Compute `(rows, last_ts, last_from)` incrementally without re-reading the room file.
/// Uses a settled 2 s `symlink_metadata` fast-path so unchanged rooms return in 0 read bytes
/// without opening the file or running the 128-byte probe.
pub(crate) fn room_summary_path(path: &Path) -> Result<SpanSummary> {
    if let Some(settled_stamp) = crate::statkey::settled(path) {
        let slot = {
            let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
            all.tick = all.tick.wrapping_add(1);
            let tick = all.tick;
            all.rooms.get_mut(path).map(|e| {
                e.2 = tick;
                Arc::clone(&e.0)
            })
        };
        if let Some(slot) = slot {
            let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = guard.as_ref().filter(|h| h.stamp == Some(settled_stamp)) {
                let (last_ts, last_from) = match &h.last_meta {
                    Some((ts, from)) => (Some(ts.to_string()), Some(from.to_string())),
                    None => (None, None),
                };
                return Ok(SpanSummary {
                    rows: h.spans.len(),
                    last_ts,
                    last_from,
                });
            }
        }
    }
    let Some(sum) = with_synced(path, |_file, h, tail| {
        let rows = h.spans.len() + usize::from(tail.chat_row.is_some());
        let (last_ts, last_from) = if let Some(t) = &tail.chat_row {
            (Some(t.ts.clone()), Some(t.from.clone()))
        } else if let Some((ts, from)) = &h.last_meta {
            (Some(ts.to_string()), Some(from.to_string()))
        } else {
            (None, None)
        };
        Ok(SpanSummary { rows, last_ts, last_from })
    })?
    else {
        return Ok(SpanSummary { rows: 0, last_ts: None, last_from: None });
    };
    Ok(sum)
}

/// Find the FIRST JSON-object row with string `"id" == id` in `room`, consulting `rowindex`
/// before cold-indexing a large uncached room into `span_index` (`postop::commit`, `ackop::row_of`).
pub(crate) fn find_first_obj_by_id_fast(
    store: &ChatStore,
    room: &str,
    id: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    if id.is_empty() {
        return Ok(None);
    }
    let path = store.room_path(room);
    if !is_warm_path(&path) {
        if let Some((file, meta)) = open_room_regular(&path)? {
            if let Some(spans) = crate::rowindex::lookup_id_spans_if_clean(
                store,
                room,
                &file,
                meta.dev(),
                meta.ino(),
                meta.len(),
                id,
            ) {
                for (off, end) in spans {
                    if let Some(obj) = read_json_obj_at(&file, RowSpan { at: off, len: end - off })? {
                        if obj.get("id").and_then(serde_json::Value::as_str) == Some(id) {
                            return Ok(Some(obj));
                        }
                    }
                }
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
    }
    find_first_obj_by_id_path(&path, id)
}

/// Find the FIRST JSON-object row with string `"id" == id` (matching `rows::Checked::matching`),
/// used by `postop::Poster::commit`.
pub(crate) fn find_first_obj_by_id_path(
    path: &Path,
    id: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    if id.is_empty() {
        return Ok(None);
    }
    Ok(with_synced(path, |file, h, tail| first_obj(file, h, tail, id))?.flatten())
}

fn first_obj(file: &File, h: &HeldIndex, tail: &TailOverlay, id: &str) -> Result<Option<crate::render::Row>> {
    let mut best = h.by_id.get(id).map(|p| h.spans[p.first as usize]);
    if let Some(raw) = h.raw_obj_by_id.get(id) {
        if best.is_none_or(|b| raw.first.at < b.at) { best = Some(raw.first); }
    }
    if best.is_none() {
        if let Some(t) = &tail.chat_row {
            if t.id.as_deref() == Some(id) { best = Some(t.span); }
        }
        if let Some((tid, tspan)) = &tail.raw_obj {
            if tid == id && best.is_none_or(|b| tspan.at < b.at) { best = Some(*tspan); }
        }
    }
    match best {
        Some(span) => read_json_obj_at(file, span),
        None => Ok(None),
    }
}

/// One sync for the entire receipt, retaining only the selected fields, not the bodies.
pub(crate) fn visit_receipt(path: &Path, ids: &[String], mut visit: impl FnMut(&str, &crate::render::Row)) -> Result<()> {
    if ids.is_empty() { return Ok(()); }
    with_synced(path, |file, h, tail| {
        for id in ids.iter().filter(|id| !id.is_empty()) {
            if let Some(row) = first_obj(file, h, tail, id)? { visit(id, &row); }
        }
        Ok(())
    })?;
    Ok(())
}

/// Result of resolving an exact row id or unique >=4-char prefix within one room.
pub(crate) enum IdResolve {
    Found(String),
    Ambiguous,
    NotFound,
}

/// Resolve an exact row id or unique `>=4`-char prefix in `path` using the incremental span index
/// without parsing the whole room via `rows::read_checked`.
pub(crate) fn resolve_id_or_prefix_path(path: &Path, id: &str) -> Result<IdResolve> {
    if id.is_empty() {
        return Ok(IdResolve::NotFound);
    }
    let Some(res) = with_synced(path, |_file, h, tail| {
        if h.by_id.contains_key(id)
            || h.raw_obj_by_id.contains_key(id)
            || tail.chat_row.as_ref().and_then(|t| t.id.as_deref()) == Some(id)
            || tail.raw_obj.as_ref().is_some_and(|(tid, _)| tid == id)
        {
            return Ok(IdResolve::Found(id.to_owned()));
        }
        if id.len() < 4 {
            return Ok(IdResolve::NotFound);
        }
        let mut hit: Option<String> = None;
        let all_ids = h
            .by_id
            .keys()
            .map(Box::as_ref)
            .chain(h.raw_obj_by_id.keys().map(Box::as_ref))
            .chain(tail.chat_row.as_ref().and_then(|t| t.id.as_deref()))
            .chain(tail.raw_obj.as_ref().map(|(tid, _)| tid.as_str()));
        for cand in all_ids {
            if !cand.starts_with(id) {
                continue;
            }
            match &hit {
                None => hit = Some(cand.to_owned()),
                Some(prev) if prev == cand => {}
                Some(_) => return Ok(IdResolve::Ambiguous),
            }
        }
        Ok(match hit {
            Some(found) => IdResolve::Found(found),
            None => IdResolve::NotFound,
        })
    })?
    else {
        return Ok(IdResolve::NotFound);
    };
    Ok(res)
}

/// Look up the target row for `post::owner_react` (last row whose id equals or starts with `row_id`)
/// and its current toggle state (`on`) by reading only the target span and `h.react_ords` spans.
/// Returns `Ok(None)` when the room contains non-`ChatRow` raw objects so the caller can fall back
/// to `rows::read_checked`.
pub(crate) fn owner_react_target_and_state_path(
    path: &Path,
    row_id: &str,
    emoji: &str,
    who: &str,
) -> Result<Option<Option<(crate::render::Row, bool)>>> {
    if row_id.is_empty() {
        return Ok(Some(None));
    }
    let Some(res) = with_synced(path, |file, h, tail| {
        if h.raw_obj_count > 0 || tail.has_raw_obj || tail.raw_obj.is_some() {
            return Ok(None);
        }
        let mut best: Option<RowSpan> = None;
        if let Some(t) = &tail.chat_row {
            if t.id.as_deref().is_some_and(|id| id == row_id || id.starts_with(row_id)) {
                best = Some(t.span);
            }
        }
        if best.is_none() {
            for (cand, pos) in &h.by_id {
                if cand.as_ref() == row_id || cand.starts_with(row_id) {
                    let span = h.spans[pos.last as usize];
                    if best.is_none_or(|b| span.at > b.at) {
                        best = Some(span);
                    }
                }
            }
        }
        let Some(target_span) = best else {
            return Ok(Some(None));
        };
        let Some(target) = read_json_obj_at(file, target_span)? else {
            return Ok(None);
        };
        let tts = target.get("ts").cloned().unwrap_or(serde_json::Value::Null);
        let tfrom = target.get("from").cloned().unwrap_or(serde_json::Value::Null);
        let mut on = false;
        let react_spans = h
            .react_ords
            .iter()
            .map(|&ord| h.spans[ord as usize])
            .chain(tail.chat_row.iter().filter(|t| t.is_react).map(|t| t.span));
        for span in react_spans {
            if let Some(r) = read_json_obj_at(file, span)? {
                if r.get("react").and_then(serde_json::Value::as_str) == Some(emoji)
                    && r.get("from").and_then(serde_json::Value::as_str) == Some(who)
                    && r.get("tts") == Some(&tts)
                    && r.get("tfrom") == Some(&tfrom)
                {
                    on = !crate::render::truthy(r.get("un"));
                }
            }
        }
        Ok(Some(Some((target, on))))
    })?
    else {
        return Ok(Some(None));
    };
    Ok(res)
}

/// Find the LAST JSON-object row with string `"id" == id`, used by `postop::Poster::echo`
/// to resolve a reply's single parent without scanning the whole room.
pub(crate) fn find_last_obj_by_id_path(
    path: &Path,
    id: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>> {
    if id.is_empty() {
        return Ok(None);
    }
    let Some(obj) = with_synced(path, |file, h, tail| {
        let mut best: Option<RowSpan> = None;
        if let Some(t) = &tail.chat_row {
            if t.id.as_deref() == Some(id) {
                best = Some(t.span);
            }
        }
        if let Some((tid, tspan)) = &tail.raw_obj {
            if tid == id && best.is_none_or(|b| tspan.at > b.at) {
                best = Some(*tspan);
            }
        }
        if best.is_none() {
            best = h.by_id.get(id).map(|p| h.spans[p.last as usize]);
            if let Some(raw) = h.raw_obj_by_id.get(id) {
                if best.is_none_or(|b| raw.last.at > b.at) {
                    best = Some(raw.last);
                }
            }
        }
        match best {
            Some(span) => read_json_obj_at(file, span),
            None => Ok(None),
        }
    })?
    else {
        return Ok(None);
    };
    Ok(obj)
}

/// Collect legacy in-room acked row IDs for `seat` at byte offset `>= from_byte`
/// (matching `delivery::acks_of(..., SessionKey::Every)` without cloning or reading the whole room).
pub(crate) fn ack_ids_for_seat_from_path(
    path: &Path,
    seat: &str,
    from_byte: u64,
) -> Result<BTreeSet<String>> {
    let seat_owned = seat.to_string();
    let Some(ids) = with_synced(path, |_file, h, tail| {
        let mut out = BTreeSet::new();
        let start_idx = h.acks.partition_point(|a| a.span.at < from_byte);
        for ack in &h.acks[start_idx..] {
            if !ack.withdrawn && crate::names::names_match(&ack.from, std::iter::once(&seat_owned)) {
                out.extend(ack.ids.iter().cloned());
            }
        }
        if let Some(ack) = &tail.ack {
            if !ack.withdrawn
                && ack.span.at >= from_byte
                && crate::names::names_match(&ack.from, std::iter::once(&seat_owned))
            {
                out.extend(ack.ids.iter().cloned());
            }
        }
        Ok(out)
    })?
    else {
        return Ok(BTreeSet::new());
    };
    Ok(ids)
}

/// Find the first newline-terminated JSON object carrying `"id" == row_id` at byte offset `>= off`
/// (where `off = if past <= file_size { past } else { 0 }`), returning `(dev, ino, start, end)`.
/// Uses the bounded incremental span index instead of uncached whole-file `read_regular`.
pub(crate) fn find_terminated_id_from_path(
    path: &Path,
    row_id: &str,
    past: u64,
) -> std::io::Result<Option<(u64, u64, u64, u64)>> {
    let res = with_synced(path, |file, h, _tail| {
        let size = file.metadata()?.len();
        let off = if past <= size { past } else { 0 };
        let chat_spans = h
            .by_id
            .get(row_id)
            .map(|p| (h.spans[p.first as usize], h.spans[p.last as usize]));
        let raw_spans = h.raw_obj_by_id.get(row_id).map(|r| (r.first, r.last));
        let earliest = match (chat_spans, raw_spans) {
            (Some((c, _)), Some((r, _))) => Some(if c.at <= r.at { c } else { r }),
            (Some((c, _)), None) => Some(c),
            (None, Some((r, _))) => Some(r),
            (None, None) => None,
        };
        let latest = match (chat_spans, raw_spans) {
            (Some((_, c)), Some((_, r))) => Some(if c.at >= r.at { c } else { r }),
            (Some((_, c)), None) => Some(c),
            (None, Some((_, r))) => Some(r),
            (None, None) => None,
        };
        let (Some(first), Some(last)) = (earliest, latest) else {
            return Ok(None);
        };
        if first.at >= off {
            return Ok(Some((h.dev, h.ino, first.at, first.at + first.len)));
        }
        if last.at < off {
            return Ok(None);
        }
        // Rare duplicate-ID fallback straddling `off`: stream newline-terminated lines from `off`.
        let mut reader = file;
        reader.seek(SeekFrom::Start(off))?;
        let mut lines = fleetd_infra::lines::Lines::new(reader, off);
        while let Some(line) = lines.next_line().map_err(ChatError::Io)? {
            if !line.terminated {
                break;
            }
            let long = if line.over_long {
                fleetd_infra::lines::read_span(file, line.at, line.len).ok()
            } else {
                None
            };
            let raw = long
                .as_deref()
                .map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
            if let Ok(serde_json::Value::Object(row)) = serde_json::from_slice::<serde_json::Value>(raw) {
                if row.get("id").and_then(serde_json::Value::as_str) == Some(row_id) {
                    return Ok(Some((h.dev, h.ino, line.at, line.at + line.len)));
                }
            }
        }
        Ok(None)
    });
    match res {
        Ok(Some(found)) => Ok(found),
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("room file missing: {}", path.display()),
        )),
        Err(ChatError::Io(e)) => Err(e),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

/// Find the first byte start offset for each row ID in `wanted` (for `delivery::shown_tokens`),
/// returning `(dev, ino, starts)` without materializing or cloning `rows::Checked`.
pub(crate) fn first_occurrences_by_ids_path(
    path: &Path,
    wanted: &BTreeSet<&str>,
) -> Result<Option<(u64, u64, Vec<u64>)>> {
    with_synced(path, |_file, h, tail| {
        let mut starts = Vec::with_capacity(wanted.len());
        for &id in wanted {
            let mut best: Option<u64> = h.by_id.get(id).map(|p| h.spans[p.first as usize].at);
            if let Some(raw) = h.raw_obj_by_id.get(id) {
                if best.is_none_or(|b| raw.first.at < b) {
                    best = Some(raw.first.at);
                }
            }
            if best.is_none() {
                if let Some(t) = &tail.chat_row {
                    if t.id.as_deref() == Some(id) {
                        best = Some(t.span.at);
                    }
                }
                if let Some((tid, tspan)) = &tail.raw_obj {
                    if tid == id && best.is_none_or(|b| tspan.at < b) {
                        best = Some(tspan.at);
                    }
                }
            }
            if let Some(at) = best {
                starts.push(at);
            }
        }
        Ok((h.dev, h.ino, starts))
    })
}

/// Compute `doorbell::pull_start` (`--after <prev>` / `--since <k>`) from the incremental span index.
/// Returns `Ok(None)` if the room contains non-`ChatRow` raw JSON objects so the caller falls back
/// to `rows::read_checked` for exact ordinal parity.
pub(crate) fn pull_start_for_ids_path(
    path: &Path,
    ids: &BTreeSet<String>,
) -> Result<Option<Option<String>>> {
    if ids.is_empty() {
        return Ok(Some(None));
    }
    let Some(ans) = with_synced(path, |file, h, tail| {
        if h.raw_obj_count > 0 || tail.has_raw_obj {
            return Ok(None);
        }
        let mut min_k: Option<usize> = None;
        for id in ids {
            if let Some(pos) = h.by_id.get(id.as_str()) {
                let first = pos.first as usize;
                min_k = Some(min_k.map_or(first, |k| k.min(first)));
            }
        }
        if min_k.is_none() {
            if let Some(t) = &tail.chat_row {
                if t.id.as_deref().is_some_and(|id| ids.contains(id)) {
                    min_k = Some(h.spans.len());
                }
            }
        }
        let Some(k) = min_k else {
            return Ok(Some(None));
        };
        if k > 0 {
            if let Some(prev_obj) = read_json_obj_at(file, h.spans[k - 1])? {
                if let Some(prev) = prev_obj
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|p| crate::delivery::row_id_ok(p))
                {
                    return Ok(Some(Some(format!("--after {prev}"))));
                }
            }
        }
        Ok(Some(Some(format!("--since {k}"))))
    })?
    else {
        return Ok(Some(None));
    };
    Ok(ans)
}

/// Read legacy in-room ack JSON objects whose `ack_ids` intersect `ids` (`ackop.rs`).
/// On a cold room whose `rowindex` places every target row within `COLD_TAIL_CAP` of EOF, scans
/// only from the earliest target row's end offset to EOF via `delivery::RoomTailCache` (an in-room
/// ack can only arrive after its target row exists) instead of cold-indexing the entire room.
pub(crate) fn legacy_ack_rows_for_ids_fast(
    store: &ChatStore,
    room: &str,
    ids: &[String],
) -> Result<Vec<crate::render::Row>> {
    const COLD_TAIL_CAP: u64 = 256 * 1024;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let path = store.room_path(room);
    if !is_warm_path(&path) {
        if let Some((file, meta)) = open_room_regular(&path)? {
            let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
            let mut min_end: Option<u64> = None;
            let mut all_found = true;
            for id in ids {
                match crate::rowindex::lookup_id_spans_if_clean(store, room, &file, dev, ino, size, id) {
                    Some(spans) if !spans.is_empty() => {
                        let first_end = spans[0].1;
                        min_end = Some(min_end.map_or(first_end, |cur| cur.min(first_end)));
                    }
                    _ => {
                        all_found = false;
                        break;
                    }
                }
            }
            if all_found {
                if let Some(from) = min_end.filter(|&e| size.saturating_sub(e) <= COLD_TAIL_CAP) {
                    if let Some(tail) = crate::delivery::read_range_from_cached(&path, dev, ino, from, COLD_TAIL_CAP) {
                        let mut out = Vec::new();
                        for row in crate::rows::parse(&tail).rows {
                            if crate::render::ack_ids(&row).iter().any(|a| ids.contains(a)) {
                                out.push(row);
                            }
                        }
                        return Ok(out);
                    }
                }
            }
        } else {
            return Ok(Vec::new());
        }
    }
    legacy_ack_rows_for_ids_path(&path, ids)
}

/// Read only legacy in-room ack JSON objects whose `ack_ids` intersect `ids` (`ackop.rs`).
pub(crate) fn legacy_ack_rows_for_ids_path(
    path: &Path,
    ids: &[String],
) -> Result<Vec<crate::render::Row>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rows) = with_synced(path, |file, h, tail| {
        let mut out = Vec::new();
        for ack in &h.acks {
            if ack.ids.iter().any(|a| ids.contains(a)) {
                if let Some(row) = read_json_obj_at(file, ack.span)? {
                    out.push(row);
                }
            }
        }
        if let Some(ack) = &tail.ack {
            if ack.ids.iter().any(|a| ids.contains(a)) {
                if let Some(row) = read_json_obj_at(file, ack.span)? {
                    out.push(row);
                }
            }
        }
        Ok(out)
    })?
    else {
        return Ok(Vec::new());
    };
    Ok(rows)
}

fn tail_dup_id(h: &HeldIndex, tail: &TailOverlay) -> bool {
    tail.chat_row
        .as_ref()
        .and_then(|t| t.id.as_deref())
        .is_some_and(|id| h.by_id.contains_key(id) || h.raw_obj_by_id.contains_key(id))
}

fn is_clean_display_index(h: &HeldIndex, tail: &TailOverlay) -> bool {
    h.raw_obj_count == 0
        && !tail.has_raw_obj
        && !h.has_duplicate_ids
        && !tail_dup_id(h, tail)
        && !h.has_legacy_rts_reply
        && !tail.chat_row.as_ref().is_some_and(|t| t.has_legacy_rts)
}

fn is_react_ord(h: &HeldIndex, tail: &TailOverlay, ord: usize) -> bool {
    if ord < h.spans.len() {
        u32::try_from(ord)
            .ok()
            .is_some_and(|o| h.react_ords.binary_search(&o).is_ok())
    } else {
        tail.chat_row.as_ref().is_some_and(|t| t.is_react)
    }
}

fn total_non_react_count(h: &HeldIndex, tail: &TailOverlay) -> usize {
    let base = h.spans.len().saturating_sub(h.react_ords.len());
    base + usize::from(tail.chat_row.as_ref().is_some_and(|t| !t.is_react))
}

fn prefix_width(total_non_reacts: usize) -> usize {
    if total_non_reacts == 0 {
        0
    } else {
        format!("[{total_non_reacts}]").len()
    }
}

fn ordinal_of(h: &HeldIndex, tail: &TailOverlay, ord: usize) -> Option<usize> {
    if is_react_ord(h, tail, ord) {
        return None;
    }
    let target = u32::try_from(ord).unwrap_or(u32::MAX);
    Some(ord + 1 - h.react_ords.partition_point(|&r| r < target))
}

fn span_of(h: &HeldIndex, tail: &TailOverlay, ord: usize) -> RowSpan {
    if ord < h.spans.len() {
        h.spans[ord]
    } else {
        tail.chat_row.as_ref().expect("tail ord in range").span
    }
}

fn ts_epoch_of(h: &HeldIndex, tail: &TailOverlay, ord: usize) -> i64 {
    if ord < h.ts_epochs.len() {
        h.ts_epochs[ord]
    } else {
        tail.chat_row.as_ref().map_or(TS_NONE, |t| t.ts_epoch)
    }
}

fn find_id_ord(h: &HeldIndex, tail: &TailOverlay, id: &str) -> Option<usize> {
    if let Some(pos) = h.by_id.get(id) {
        return Some(pos.first as usize);
    }
    tail.chat_row
        .as_ref()
        .filter(|t| t.id.as_deref() == Some(id))
        .map(|_| h.spans.len())
}

/// The one row ord an anchor names, by the same rule every id-taking read uses (`locate::resolve`):
/// an exact id wins; else an unambiguous prefix of at least 4 characters; a shared prefix is
/// Ambiguous and no match is Absent, never a guess. A room read prints each id cut at `ID_SHOWN`
/// (8 chars), so a continuation copied from a read is a prefix, not the whole id.
enum Anchor {
    One(usize),
    Absent,
    Ambiguous,
}

fn find_anchor(h: &HeldIndex, tail: &TailOverlay, anchor: &str) -> Anchor {
    if let Some(pos) = h.by_id.get(anchor) {
        return Anchor::One(pos.first as usize);
    }
    let tail_ord = h.spans.len();
    if tail.chat_row.as_ref().is_some_and(|t| t.id.as_deref() == Some(anchor)) {
        return Anchor::One(tail_ord);
    }
    let mut hit: Option<usize> = None;
    if anchor.chars().count() >= 4 {
        for (id, pos) in &h.by_id {
            if id.starts_with(anchor) {
                match hit {
                    Some(had) if had != pos.first as usize => return Anchor::Ambiguous,
                    Some(_) => {}
                    None => hit = Some(pos.first as usize),
                }
            }
        }
        if let Some(t) = &tail.chat_row {
            if t.id.as_deref().is_some_and(|id| id.starts_with(anchor)) {
                match hit {
                    Some(had) if had != tail_ord => return Anchor::Ambiguous,
                    Some(_) => {}
                    None => hit = Some(tail_ord),
                }
            }
        }
    }
    match hit {
        Some(ord) => Anchor::One(ord),
        None => Anchor::Absent,
    }
}

fn reply_count_for(h: &HeldIndex, tail: &TailOverlay, id: &str) -> usize {
    let base = h.reply_counts.get(id).copied().unwrap_or(0) as usize;
    let tail_hit = tail
        .chat_row
        .as_ref()
        .is_some_and(|t| !t.is_react && t.reply_to.as_deref() == Some(id));
    base + usize::from(tail_hit)
}

fn fault_of(h: &HeldIndex, tail: &TailOverlay) -> Option<String> {
    let valid_objs = h.spans.len()
        + h.raw_obj_count
        + usize::from(tail.chat_row.is_some())
        + usize::from(tail.has_raw_obj);
    let raw_lines = h.non_empty_lines + usize::from(tail.non_empty_line);
    if h.undecodable || tail.undecodable {
        Some("undecodable".into())
    } else if valid_objs != raw_lines {
        Some("torn-rows".into())
    } else {
        None
    }
}

fn short_prefix_id(row: &crate::render::Row, is_react: bool) -> String {
    if is_react {
        return String::new();
    }
    let rid = crate::render::field(row, "id", "");
    if crate::render::is_row_id(&rid) {
        rid.chars().take(crate::render::ID_SHOWN).collect()
    } else {
        String::new()
    }
}

/// Resolve a `--reply-to` reference (`postop::Poster::resolve_ref`) via the incremental span index.
/// Returns `Ok(None)` when the room requires the `rows::read_checked` fallback (duplicate IDs or
/// non-`ChatRow` raw objects); returns `Ok(Some(row_opt))` when resolved authoritatively.
pub(crate) fn resolve_reply_ref_path(
    path: &Path,
    reference: &str,
) -> Result<Option<Option<crate::render::Row>>> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Ok(Some(None));
    }
    let Some(res) = with_synced(path, |file, h, tail| {
        if h.raw_obj_count > 0 || tail.has_raw_obj || h.has_duplicate_ids || tail_dup_id(h, tail) {
            return Ok(None);
        }
        if let Some(ord) =
            find_id_ord(h, tail, reference).filter(|&ord| !is_react_ord(h, tail, ord))
        {
            return Ok(Some(read_json_obj_at(file, span_of(h, tail, ord))?));
        }
        if reference.chars().count() >= 4 {
            let mut hit_ord: Option<usize> = None;
            let mut hit_count = 0usize;
            for (id, pos) in &h.by_id {
                let first = pos.first as usize;
                if id.starts_with(reference) && !is_react_ord(h, tail, first) {
                    hit_ord = Some(first);
                    hit_count += 1;
                    if hit_count > 1 {
                        return Ok(Some(None));
                    }
                }
            }
            if let Some(t) = &tail.chat_row {
                if !t.is_react && t.id.as_deref().is_some_and(|id| id.starts_with(reference)) {
                    hit_ord = Some(h.spans.len());
                    hit_count += 1;
                    if hit_count > 1 {
                        return Ok(Some(None));
                    }
                }
            }
            if let Some(ord) = hit_ord {
                return Ok(Some(read_json_obj_at(file, span_of(h, tail, ord))?));
            }
        }
        let digits = reference.trim_start_matches('-');
        if reference.chars().count() <= 7
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let Ok(n) = reference.parse::<i64>() else {
                return Ok(Some(None));
            };
            let len = total_non_react_count(h, tail) as i64;
            if n != 0 && -len <= n && n <= len {
                let target = (if n > 0 { n - 1 } else { len + n }) as usize;
                let mut ord = target;
                for &r in &h.react_ords {
                    if (r as usize) <= ord {
                        ord += 1;
                    } else {
                        break;
                    }
                }
                return Ok(Some(read_json_obj_at(file, span_of(h, tail, ord))?));
            }
        }
        Ok(Some(None))
    })?
    else {
        return Ok(Some(None));
    };
    Ok(res)
}

/// Sparse single-row display context for `readop::read_row` (`fleet chat read --id`).
pub(crate) struct SingleRowView {
    pub(crate) index: usize,
    pub(crate) row: crate::render::Row,
    pub(crate) prefix: crate::render::Prefix,
    pub(crate) parent: Option<(String, crate::render::Row)>,
    pub(crate) reply_count: usize,
}

/// Fetch one row + sparse prefix + parent quote + reply count for `readop::read_row`.
/// Returns `Ok(None)` when the room needs the `rows::read_checked` fallback.
pub(crate) fn read_single_row_for_display_path(
    path: &Path,
    id: &str,
) -> Result<Option<Option<SingleRowView>>> {
    if id.is_empty() {
        return Ok(Some(None));
    }
    let Some(res) = with_synced(path, |file, h, tail| {
        if !is_clean_display_index(h, tail) {
            return Ok(None);
        }
        let Some(ord) = find_id_ord(h, tail, id) else {
            return Ok(Some(None));
        };
        let Some(row) = read_json_obj_at(file, span_of(h, tail, ord))? else {
            return Ok(None);
        };
        let is_react = is_react_ord(h, tail, ord);
        let width = prefix_width(total_non_react_count(h, tail));
        let ord_num = ordinal_of(h, tail, ord);
        let short_id = short_prefix_id(&row, is_react);
        let prefix = crate::render::Prefix::sparse(width, HashMap::from([(ord, (ord_num, short_id))]));
        let mut parent = None;
        if !is_react {
            if let Some(rt) = row.get("reply_to").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
                if let Some(pord) = find_id_ord(h, tail, rt).filter(|&p| !is_react_ord(h, tail, p)) {
                    if let Some(prow) = read_json_obj_at(file, span_of(h, tail, pord))? {
                        parent = Some((rt.to_string(), prow));
                    }
                }
            }
        }
        let reply_count = if !is_react { reply_count_for(h, tail, id) } else { 0 };
        Ok(Some(Some(SingleRowView { index: ord, row, prefix, parent, reply_count })))
    })?
    else {
        return Ok(Some(None));
    };
    Ok(res)
}

/// Query parameters for `read_window_for_display_path` (`readop::read`).
pub(crate) struct WindowQuery<'a> {
    pub(crate) after: Option<&'a str>,
    pub(crate) since: usize,
    pub(crate) had_since: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) recent: Option<f64>,
    pub(crate) is_dm_lane: bool,
    pub(crate) cursor_anchor: Option<&'a str>,
    pub(crate) check_no_cursor: bool,
    pub(crate) room_default_last: usize,
    pub(crate) max_forward_rows: usize,
}

/// Sparse room window display context for `readop::read`.
pub(crate) struct RoomWindowView {
    pub(crate) total: usize,
    pub(crate) fault: Option<String>,
    pub(crate) after_error: Option<String>,
    pub(crate) since: usize,
    pub(crate) since_past_total: bool,
    pub(crate) no_cursor_refusal: bool,
    pub(crate) tail_fit: bool,
    pub(crate) omitted: usize,
    pub(crate) selected_total: usize,
    pub(crate) selected: Vec<(usize, crate::render::Row)>,
    pub(crate) prefix: crate::render::Prefix,
    pub(crate) parents: HashMap<String, crate::render::Row>,
    pub(crate) reply_counts: HashMap<String, usize>,
}

/// Compute a room read window via `span_index` + bounded `pread`s of only the selected rows and
/// their reply parents. Returns `Ok(None)` when the room needs the `rows::read_checked` fallback.
pub(crate) fn read_window_for_display_path(
    path: &Path,
    q: &WindowQuery<'_>,
) -> Result<Option<RoomWindowView>> {
    let Some(res) = with_synced(path, |file, h, tail| {
        if !is_clean_display_index(h, tail) {
            return Ok(None);
        }
        let total = h.spans.len() + usize::from(tail.chat_row.is_some());
        let fault = fault_of(h, tail);
        let mut since = q.since;
        let mut limit = q.limit;
        let mut tail_fit = false;
        let empty_prefix = || crate::render::Prefix::sparse(0, HashMap::new());
        if let Some(anchor) = q.after {
            let reason = if let Some(f) = &fault {
                Some(f.clone())
            } else {
                match find_anchor(h, tail, anchor) {
                    Anchor::One(idx) => {
                        since = idx + 1;
                        None
                    }
                    Anchor::Ambiguous => Some("anchor ambiguous".into()),
                    Anchor::Absent => Some("anchor absent".into()),
                }
            };
            if let Some(reason) = reason {
                return Ok(Some(RoomWindowView {
                    total,
                    fault,
                    after_error: Some(reason),
                    since,
                    since_past_total: false,
                    no_cursor_refusal: false,
                    tail_fit: false,
                    omitted: 0,
                    selected_total: 0,
                    selected: Vec::new(),
                    prefix: empty_prefix(),
                    parents: HashMap::new(),
                    reply_counts: HashMap::new(),
                }));
            }
        }
        if since > total {
            return Ok(Some(RoomWindowView {
                total,
                fault,
                after_error: None,
                since,
                since_past_total: true,
                no_cursor_refusal: false,
                tail_fit: false,
                omitted: 0,
                selected_total: 0,
                selected: Vec::new(),
                prefix: empty_prefix(),
                parents: HashMap::new(),
                reply_counts: HashMap::new(),
            }));
        }
        if !q.is_dm_lane
            && limit.is_none()
            && !q.had_since
            && q.after.is_none()
            && q.recent.is_none()
            && total > 0
        {
            let cursor_since =
                q.cursor_anchor.and_then(|a| find_id_ord(h, tail, a)).map(|idx| idx + 1);
            match cursor_since {
                Some(at) if at < total => since = at,
                _ if q.check_no_cursor => {
                    let ack_count = h.acks.len() + usize::from(tail.ack.is_some());
                    if total.saturating_sub(ack_count) > crate::render::FULL_LINES {
                        return Ok(Some(RoomWindowView {
                            total,
                            fault,
                            after_error: None,
                            since,
                            since_past_total: false,
                            no_cursor_refusal: true,
                            tail_fit: false,
                            omitted: 0,
                            selected_total: 0,
                            selected: Vec::new(),
                            prefix: empty_prefix(),
                            parents: HashMap::new(),
                            reply_counts: HashMap::new(),
                        }));
                    }
                    if total > crate::render::FULL_LINES {
                        return Ok(None);
                    }
                    limit = Some(q.room_default_last);
                    tail_fit = true;
                }
                _ => {
                    limit = Some(q.room_default_last);
                    tail_fit = true;
                }
            }
        }
        let mut selected_ords: Vec<usize> = (since.min(total)..total).collect();
        if let Some(at) = q.recent {
            selected_ords.retain(|&ord| {
                decode_recent_epoch(ts_epoch_of(h, tail, ord)).is_some_and(|ts| (ts as f64) >= at)
            });
        }
        let omitted = limit.map_or(0, |l| selected_ords.len().saturating_sub(l));
        if let Some(l) = limit {
            let cut = selected_ords.len().saturating_sub(l);
            selected_ords.drain(..cut);
        }
        let selected_total = selected_ords.len();
        if !tail_fit && !q.is_dm_lane && selected_ords.len() > q.max_forward_rows {
            if h.acks.is_empty() && tail.ack.is_none() {
                selected_ords.truncate(q.max_forward_rows);
            } else {
                return Ok(None);
            }
        }
        let width = prefix_width(total_non_react_count(h, tail));
        let mut selected = Vec::with_capacity(selected_ords.len());
        let mut prefix_entries = HashMap::with_capacity(selected_ords.len());
        let mut wanted_parents: BTreeSet<String> = BTreeSet::new();
        let mut reply_counts = HashMap::new();
        for ord in selected_ords {
            let Some(row) = read_json_obj_at(file, span_of(h, tail, ord))? else {
                return Ok(None);
            };
            let is_react = is_react_ord(h, tail, ord);
            prefix_entries.insert(ord, (ordinal_of(h, tail, ord), short_prefix_id(&row, is_react)));
            if !is_react {
                if let Some(rid) = row.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
                    let cnt = reply_count_for(h, tail, rid);
                    if cnt > 0 {
                        reply_counts.insert(rid.to_string(), cnt);
                    }
                }
                if let Some(rt) = row.get("reply_to").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
                    wanted_parents.insert(rt.to_string());
                }
            }
            selected.push((ord, row));
        }
        let mut parents = HashMap::with_capacity(wanted_parents.len());
        for rt in wanted_parents {
            if let Some(pord) = find_id_ord(h, tail, &rt).filter(|&p| !is_react_ord(h, tail, p)) {
                if let Some(prow) = read_json_obj_at(file, span_of(h, tail, pord))? {
                    parents.insert(rt, prow);
                }
            }
        }
        Ok(Some(RoomWindowView {
            total,
            fault,
            after_error: None,
            since,
            since_past_total: false,
            no_cursor_refusal: false,
            tail_fit,
            omitted,
            selected_total,
            selected,
            prefix: crate::render::Prefix::sparse(width, prefix_entries),
            parents,
            reply_counts,
        }))
    })?
    else {
        return Ok(None);
    };
    Ok(res)
}

/// Heap census reading for the bounded incremental room-span index (`chat.span_index.hold`).
pub(crate) fn census() -> Vec<Reading> {
    let reading = Reading::new(
        "chat.span_index.hold",
        "span_index.rs:HOLD",
        "MAX_HELD_ROOMS / MAX_HELD_BYTES",
    )
    .bound(MAX_HELD_ROOMS)
    .bound_bytes(MAX_HELD_BYTES);
    let slots: Vec<IndexSlot> = match peek(hold()) {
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
            .and_then(|g| g.as_ref().map(|h| (h.spans.len(), h.heap_bytes)))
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

    #[test]
    fn compact_span_index_drops_iso_by_ts_bloat_and_preserves_reply_lookup_parity() {
        assert_eq!(std::mem::size_of::<IdPos>(), 12);

        let dir = std::env::temp_dir().join(format!(
            "g5-span-index-compact-unit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("room.jsonl");

        {
            let mut fh = File::create(&path).unwrap();
            for i in 0..2000usize {
                let sec = i % 60;
                let min = (i / 60) % 60;
                let hr = i / 3600;
                let ts = format!("2026-12-18T{hr:02}:{min:02}:{sec:02}Z");
                writeln!(
                    fh,
                    "{}",
                    json!({
                        "id": format!("{i:012x}"),
                        "ts": ts,
                        "from": "seat-a",
                        "room": "room",
                        "text": format!("row {i}")
                    })
                )
                .unwrap();
            }
            // Same-second subsecond ISO rows + a non-ISO legacy timestamp row.
            writeln!(
                fh,
                "{}",
                json!({
                    "id": "subsec000001",
                    "ts": "2026-12-18T12:34:56.111Z",
                    "from": "seat-a",
                    "room": "room",
                    "text": "subsec 1"
                })
            )
            .unwrap();
            writeln!(
                fh,
                "{}",
                json!({
                    "id": "subsec000002",
                    "ts": "2026-12-18T12:34:56.222Z",
                    "from": "seat-b",
                    "room": "room",
                    "text": "subsec 2"
                })
            )
            .unwrap();
            writeln!(
                fh,
                "{}",
                json!({
                    "id": "noniso000001",
                    "ts": "legacy-custom-ts",
                    "from": "seat-c",
                    "room": "room",
                    "text": "non-iso"
                })
            )
            .unwrap();
            fh.flush().unwrap();
        }

        // Exact ISO timestamp lookup (including subsecond disambiguation within the same epoch second).
        let r1 = find_reply_target_path(&path, "2026-12-18T12:34:56.111Z")
            .unwrap()
            .expect("subsec 1 found");
        assert_eq!(r1.id.as_deref(), Some("subsec000001"));
        let r2 = find_reply_target_path(&path, "2026-12-18T12:34:56.222Z")
            .unwrap()
            .expect("subsec 2 found");
        assert_eq!(r2.id.as_deref(), Some("subsec000002"));
        // Non-ISO timestamp lookup via by_ts_noniso fallback.
        let r3 = find_reply_target_path(&path, "legacy-custom-ts")
            .unwrap()
            .expect("non-iso found");
        assert_eq!(r3.id.as_deref(), Some("noniso000001"));
        // Exact and prefix ID lookup still resolve identically.
        let r4 = find_reply_target_path(&path, "0000000007cf")
            .unwrap()
            .expect("exact id found");
        assert_eq!(r4.id.as_deref(), Some("0000000007cf"));
        let r5 = find_reply_target_path(&path, "subsec0000")
            .unwrap()
            .expect("prefix id resolves to newest");
        assert_eq!(r5.id.as_deref(), Some("subsec000002"));

        // Verify compact heap footprint: << 120 B/row (down from ~230 B/row) and only 1 non-ISO ts stored.
        let (heap_bytes, rows, noniso_len) = {
            let all = hold().lock().unwrap();
            let slot = Arc::clone(&all.rooms.get(&path).expect("room indexed").0);
            drop(all);
            let g = slot.lock().unwrap();
            let h = g.as_ref().expect("held index");
            (h.heap_bytes, h.spans.len(), h.by_ts_noniso.len())
        };
        assert_eq!(rows, 2003);
        assert_eq!(noniso_len, 1, "only non-ISO timestamps belong in by_ts_noniso");
        assert!(
            heap_bytes < 115 * 2003,
            "expected compact span_index < 115 B/row (was ~230 B/row), got {heap_bytes} B / {rows} rows"
        );

        // Rewrite invalidation drops stale entries cleanly.
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "id": "fresh0000001",
                    "ts": "2026-12-18T13:00:00Z",
                    "from": "seat-a",
                    "room": "room",
                    "text": "fresh"
                })
            ),
        )
        .unwrap();
        assert!(find_reply_target_path(&path, "legacy-custom-ts").unwrap().is_none());
        assert_eq!(
            find_reply_target_path(&path, "2026-12-18T13:00:00Z")
                .unwrap()
                .and_then(|r| r.id),
            Some("fresh0000001".to_string())
        );

        let evicted = hold().lock().unwrap().drop_room(&path, None);
        drop(evicted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn census_reports_busy_while_hold_locked_and_recovers_after_release() {
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!(
            "g5-span-index-census-busy-unit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("room.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "id": "busy00000001",
                    "ts": "2026-12-19T00:00:00Z",
                    "from": "seat-a",
                    "room": "room",
                    "text": "hello"
                })
            ),
        )
        .unwrap();
        assert!(find_reply_target_path(&path, "busy00000001").unwrap().is_some());

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = hold().lock().unwrap_or_else(|e| e.into_inner());
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().expect("holder acquired hold lock");

        let busy = census().into_iter().next().expect("span_index reading");
        assert_eq!(
            busy.skipped.as_deref(),
            Some("skipped: busy"),
            "non-blocking census must report skipped: busy while HOLD is locked: {busy:?}"
        );
        assert!(busy.bytes.is_none(), "skipped: busy reading must report bytes=None: {busy:?}");

        let _ = release_tx.send(());
        holder.join().expect("holder released hold lock");

        let ready = crate::testwait::until("census reads un-busy after HOLD is released", || {
            let r = census().into_iter().next().expect("span_index reading");
            (r.skipped.as_deref() != Some("skipped: busy")).then_some(r)
        });
        assert!(
            ready.skipped.is_none(),
            "census must recover once HOLD is released: {ready:?}"
        );
        assert!(
            ready.entries >= 1 && ready.bytes.is_some_and(|b| b > 0 && b <= MAX_HELD_BYTES),
            "recovered census must report indexed entries and bounded bytes: {ready:?}"
        );

        let evicted = hold().lock().unwrap().drop_room(&path, None);
        drop(evicted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
