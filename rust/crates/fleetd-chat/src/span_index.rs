//! Bounded, purely in-memory, incremental per-room byte-span index for `fleetd-chat`.
//!
//! Eliminates repeated full-file `read_room_all` / oversized `rows::read_checked` scans on
//! hot write/lookup/poll paths (`post::commit_row`, `post::reply`, `ackop::tell_asker`,
//! `delivery::consume`, `duty_ops::op_rows`, `relay::write`, `relay::written`,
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
use fleetd_infra::heap::{over_budget, peek, shallow_hash, HeapSize, Reading, Skip};
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Head/tail bytes sampled to detect same-inode in-place rewrites (matching `rows.rs`).
const PROBE_BYTES: u64 = 64;

/// Maximum number of room span indexes held simultaneously in memory.
pub(crate) const MAX_HELD_ROOMS: usize = 256;

/// Maximum total heap bytes across all held room span indexes (16 MiB).
pub(crate) const MAX_HELD_BYTES: u64 = 16 * 1024 * 1024;

/// Byte range `[at, at + len)` of one JSONL line inside a room file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowSpan {
    at: u64,
    len: u64,
}

/// First ordinal, last ordinal, and occurrence count of a `ChatRow.id` in valid `ChatRow` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdPos {
    first: usize,
    last: usize,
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

/// Compact incremental index of one room file up to byte offset `len` (always a `\n` boundary).
struct HeldIndex {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    probe: Vec<u8>,
    spans: Vec<RowSpan>,
    by_id: HashMap<String, IdPos>,
    by_ts: HashMap<String, usize>,
    by_idem: HashMap<String, usize>,
    raw_obj_by_id: HashMap<String, RawIdSpans>,
    raw_obj_count: usize,
    acks: Vec<AckEntry>,
    non_empty_lines: usize,
    undecodable: bool,
    has_duplicate_ids: bool,
    has_legacy_rts_reply: bool,
    react_ords: Vec<usize>,
    ts_epochs: Vec<i64>,
    reply_counts: HashMap<String, usize>,
    last_meta: Option<(String, String)>,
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
            probe: Vec::new(),
            spans: Vec::new(),
            by_id: HashMap::new(),
            by_ts: HashMap::new(),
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
        self.spans.push(span);
        self.ts_epochs.push(ts_epoch);
        if is_react {
            self.react_ords.push(ord);
        } else {
            if let Some(rt) = reply_to {
                if let Some(cnt) = self.reply_counts.get_mut(&rt) {
                    *cnt = cnt.saturating_add(1);
                } else {
                    self.key_heap_bytes = self.key_heap_bytes.saturating_add(rt.capacity() as u64);
                    self.reply_counts.insert(rt, 1);
                }
            }
            if has_legacy_rts {
                self.has_legacy_rts_reply = true;
            }
        }
        if let Some(id) = id {
            if self.raw_obj_by_id.contains_key(&id) {
                self.has_duplicate_ids = true;
            }
            if let Some(pos) = self.by_id.get_mut(&id) {
                pos.last = ord;
                pos.count = pos.count.saturating_add(1);
                self.has_duplicate_ids = true;
            } else {
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(id.capacity() as u64);
                self.by_id.insert(id, IdPos { first: ord, last: ord, count: 1 });
            }
        }
        if let Some(idem) = idem_key {
            if let Some(slot) = self.by_idem.get_mut(&idem) {
                *slot = ord;
            } else {
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(idem.capacity() as u64);
                self.by_idem.insert(idem, ord);
            }
        }
        if let Some(slot) = self.by_ts.get_mut(&ts) {
            *slot = ord;
        } else {
            let ts_key = ts.clone();
            self.key_heap_bytes = self.key_heap_bytes.saturating_add(ts_key.capacity() as u64);
            self.by_ts.insert(ts_key, ord);
        }
        if let Some((ack_from, ack_ids, withdrawn)) = ack {
            self.record_ack(span, ack_from, ack_ids, withdrawn);
        }
        self.last_meta = Some((ts, from));
    }

    fn record_raw_obj(
        &mut self,
        id: Option<String>,
        span: RowSpan,
        ack: Option<(String, Vec<String>, bool)>,
    ) {
        self.raw_obj_count = self.raw_obj_count.saturating_add(1);
        if let Some(id) = id {
            if self.by_id.contains_key(&id) {
                self.has_duplicate_ids = true;
            }
            if let Some(slot) = self.raw_obj_by_id.get_mut(&id) {
                slot.last = span;
                self.has_duplicate_ids = true;
            } else {
                self.key_heap_bytes = self.key_heap_bytes.saturating_add(id.capacity() as u64);
                self.raw_obj_by_id.insert(id, RawIdSpans { first: span, last: span });
            }
        }
        if let Some((ack_from, ack_ids, withdrawn)) = ack {
            self.record_ack(span, ack_from, ack_ids, withdrawn);
        }
    }

    fn refresh_heap_bytes(&mut self) {
        let spans = self.spans.capacity() * std::mem::size_of::<RowSpan>();
        let acks = self.acks.capacity() * std::mem::size_of::<AckEntry>();
        let react_ords = self.react_ords.capacity() * std::mem::size_of::<usize>();
        let ts_epochs = self.ts_epochs.capacity() * std::mem::size_of::<i64>();
        let tables = shallow_hash(&self.by_id)
            + shallow_hash(&self.by_ts)
            + shallow_hash(&self.by_idem)
            + shallow_hash(&self.raw_obj_by_id)
            + shallow_hash(&self.reply_counts);
        let last = self
            .last_meta
            .as_ref()
            .map_or(0, |(ts, from)| ts.heap_bytes() + from.heap_bytes());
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
    fn drop_room(&mut self, path: &Path, slot: Option<&IndexSlot>) {
        if slot.is_none_or(|s| self.rooms.get(path).is_some_and(|e| Arc::ptr_eq(&e.0, s))) {
            if let Some(gone) = self.rooms.remove(path) {
                self.total = self.total.saturating_sub(gone.1);
            }
        }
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
            let ts_epoch = crate::readop::parse_ts_epoch(&row.ts).unwrap_or(i64::MIN);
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
        hold().lock().unwrap_or_else(|e| e.into_inner()).drop_room(path, None);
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

    let out = f(&file, &h, &tail)?;

    let kept_bytes = h.heap_bytes;
    let fits = kept_bytes <= MAX_HELD_BYTES;
    *guard = fits.then_some(h);
    drop(guard);

    let mut all = hold().lock().unwrap_or_else(|e| e.into_inner());
    if !fits {
        all.drop_room(&path_buf, Some(&slot));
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
        all.drop_room(&oldest, None);
    }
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
    h.by_id.get(id).map(|p| h.spans[p.last])
}

fn last_span_by_idem(h: &HeldIndex, tail: &TailOverlay, key: &str) -> Option<RowSpan> {
    if let Some(t) = &tail.chat_row {
        if t.idem_key.as_deref() == Some(key) {
            return Some(t.span);
        }
    }
    h.by_idem.get(key).map(|&ord| h.spans[ord])
}

/// Match result for `post::commit_row` checking both `row_key` and `idem_key` in one incremental pass.
pub(crate) enum CommitPrior {
    None,
    ByRowKey(Box<ChatRow>),
    ByIdemKey(Box<ChatRow>),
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
        let mut best_ord: Option<usize> = h.by_ts.get(reply_to_id).copied();
        if let Some(exact) = h.by_id.get(reply_to_id) {
            best_ord = Some(best_ord.map_or(exact.last, |cur| cur.max(exact.last)));
        }
        for (id, pos) in &h.by_id {
            if id.starts_with(reply_to_id) {
                best_ord = Some(best_ord.map_or(pos.last, |cur| cur.max(pos.last)));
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
        Ok(Some(base.map_or(h.spans.len(), |p| p.first)))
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
                let pos = h.by_id.get(anchor).map(|p| p.first).or_else(|| {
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
pub(crate) fn room_summary_path(path: &Path) -> Result<SpanSummary> {
    let Some(sum) = with_synced(path, |_file, h, tail| {
        let rows = h.spans.len() + usize::from(tail.chat_row.is_some());
        let (last_ts, last_from) = if let Some(t) = &tail.chat_row {
            (Some(t.ts.clone()), Some(t.from.clone()))
        } else if let Some((ts, from)) = &h.last_meta {
            (Some(ts.clone()), Some(from.clone()))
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
    let mut best = h.by_id.get(id).map(|p| h.spans[p.first]);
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
            best = h.by_id.get(id).map(|p| h.spans[p.last]);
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
        let chat_spans = h.by_id.get(row_id).map(|p| (h.spans[p.first], h.spans[p.last]));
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
            let mut best: Option<u64> = h.by_id.get(id).map(|p| h.spans[p.first].at);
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
            if let Some(pos) = h.by_id.get(id) {
                min_k = Some(min_k.map_or(pos.first, |k| k.min(pos.first)));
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
        h.react_ords.binary_search(&ord).is_ok()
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
    Some(ord + 1 - h.react_ords.partition_point(|&r| r < ord))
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
        tail.chat_row.as_ref().map_or(i64::MIN, |t| t.ts_epoch)
    }
}

fn find_id_ord(h: &HeldIndex, tail: &TailOverlay, id: &str) -> Option<usize> {
    if let Some(pos) = h.by_id.get(id) {
        return Some(pos.first);
    }
    tail.chat_row
        .as_ref()
        .filter(|t| t.id.as_deref() == Some(id))
        .map(|_| h.spans.len())
}

fn reply_count_for(h: &HeldIndex, tail: &TailOverlay, id: &str) -> usize {
    let base = h.reply_counts.get(id).copied().unwrap_or(0);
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
                if id.starts_with(reference) && !is_react_ord(h, tail, pos.first) {
                    hit_ord = Some(pos.first);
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
                    if r <= ord {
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
                match find_id_ord(h, tail, anchor) {
                    Some(idx) => {
                        since = idx + 1;
                        None
                    }
                    None => Some("anchor absent".into()),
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
                let ts = ts_epoch_of(h, tail, ord);
                ts != i64::MIN && (ts as f64) >= at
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
