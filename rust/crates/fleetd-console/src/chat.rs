//! The Chat page: the room list, an opened room's newest rows, and the owner's composer and read mark (gen3
//! fleetd/console_pages.py chat_read/_chat_list/_chat_read/_room_lines/chat_draw and fleetd/ownerweb.py chat_route and
//! chat_read_route, 7de2de59df72). Every fact comes through duty 9's own readers and writers (fleetd_chat: rooms, the
//! room's checked rows, the CLI's read lines, the owner's read mark, the row writer), never a file layout of the
//! console's own. The expected answers are gen3's, run on fab: blackbox/12-console/chat/expected.json (oracle.py).
//!
//! Rooms are read through [RoomRows], a resident hold of each room's parsed rows keyed by the file's identity, size and
//! mtime: a draw re-reads only a room whose file changed since the last draw, and the console's page hold
//! (console.chat_ttl_s) serves draws in between, retired by the owner's own writes.

use crate::render::{ago_words, esc};
use crate::settings::ConsoleSettings;
use fleetd_chat::ownerread;
use fleetd_chat::post::{dm as chat_dm, owner_react, post, reply as chat_reply, PostOptions};
use fleetd_chat::readop::partial_rooms;
use fleetd_chat::render::{ack_runs, cut_line, foreign_note, run_line, truthy, Index, Prefix, Row, Verifier};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{slug, ChatStore};
use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

/// gen3 paths.DM_PREFIX.
const DM_PREFIX: &str = "dm-";
/// Bytes held right before `covered` to prove same-inode growth is an append rather than an in-place overwrite.
const PROOF_BYTES: usize = 64;
/// Same cap as `fleetd_chat::ownerread::MARK_MAX_BYTES`.
const MARK_MAX_BYTES: u64 = 4096;
/// Default cap on held room summaries (matches `ConsoleSettings::default().max_memo_entries`).
const DEFAULT_ROOM_ROWS_MAX_ENTRIES: usize = 256;
/// Default heap byte cap on held room summaries (32 MiB).
const DEFAULT_ROOM_ROWS_MAX_BYTES: usize = 32 * 1024 * 1024;

/// A room file's (dev, inode, size, mtime ns): the hold re-reads a room only when this changes.
type Stamp = (u64, u64, u64, i64);

/// One listed room's row, and its incremental summary when the room could be read.
type Listed = (Map<String, Value>, Option<Arc<RoomSummary>>);

/// Incremental, zero-DOM-scan summary of one room log: byte spans of every valid JSON-object row,
/// last row index per string id (for O(1) read-mark lookup), and only the single parsed last row.
#[derive(Clone, Debug, Default)]
struct RoomSummary {
    covered: u64,
    proof: Vec<u8>,
    fault: Option<String>,
    spans: Vec<(u64, u64)>,
    row_ids: HashMap<String, usize>,
    last_row: Option<Row>,
}

impl RoomSummary {
    fn total(&self) -> usize { self.spans.len() }
    fn is_unreadable(&self) -> bool { self.fault.as_deref() == Some("unreadable") }
    fn unreadable() -> Self { Self { fault: Some("unreadable".into()), ..Default::default() } }

    /// Estimated resident heap bytes of this summary plus its cache key.
    fn approx_bytes(&self, key_bytes: usize) -> usize {
        let id_keys: usize = self.row_ids.keys().map(String::capacity).sum();
        let id_tbl = self.row_ids.capacity() * (std::mem::size_of::<(String, usize)>() + 1);
        std::mem::size_of::<HeldRoom>() + std::mem::size_of::<Self>() + key_bytes + self.proof.capacity()
            + self.fault.as_ref().map_or(0, String::capacity) + self.spans.capacity() * std::mem::size_of::<(u64, u64)>()
            + id_tbl + id_keys + self.last_row.as_ref().map_or(0, row_heap_bytes)
    }
}

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

enum Meta { File(Metadata), Missing, Unreadable }

fn regular_meta(path: &Path) -> Meta {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Meta::File(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Meta::Missing,
        _ => Meta::Unreadable,
    }
}

fn file_stamp(m: &Metadata) -> Stamp {
    (m.dev(), m.ino(), m.len(), m.mtime_nsec() + m.mtime() * 1_000_000_000)
}

fn open_ro(path: &Path) -> Option<std::fs::File> {
    // fail-open-allow: callers treat None as incremental-fallback, explicit unreadable, or no mark (cursor 0)
    open_no_follow(path, OpenOptions::new().read(true), true).ok()
}

fn parse_obj(slice: &[u8]) -> Option<Row> {
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(slice)) {
        Ok(Value::Object(row)) => Some(row),
        _ => None,
    }
}

fn json_map(v: Value) -> Map<String, Value> {
    match v { Value::Object(m) => m, _ => Map::new() }
}

fn nonempty_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn trimmed_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn err_json(status: u16, why: impl std::fmt::Display) -> (u16, Value) {
    (status, json!({"error": why.to_string()}))
}

fn web_opts() -> PostOptions {
    PostOptions { origin: Some("web".into()), ..Default::default() }
}

fn set_proof(summary: &mut RoomSummary, covered: u64, tail: &[u8]) {
    if tail.ends_with(b"\n") {
        summary.covered = covered;
        summary.proof = tail[tail.len().saturating_sub(PROOF_BYTES)..].to_vec();
    } else {
        summary.covered = 0;
        summary.proof.clear();
    }
}

fn value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::String(s) => s.capacity(),
        Value::Array(a) => a.capacity() * std::mem::size_of::<Value>() + a.iter().map(value_heap_bytes).sum::<usize>(),
        Value::Object(m) => row_heap_bytes(m),
        _ => 0,
    }
}

fn row_heap_bytes(m: &Map<String, Value>) -> usize {
    m.iter().map(|(k, v)| k.capacity() + std::mem::size_of::<(String, Value)>() + value_heap_bytes(v)).sum()
}

struct IsIdKey(bool);
impl<'de> serde::Deserialize<'de> for IsIdKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = bool;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("key") }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<bool, E> { Ok(v == "id") }
        }
        d.deserialize_str(V).map(IsIdKey)
    }
}

/// Zero-DOM-alloc validator matching `fleetd_chat::rows::parse`'s JSON-object accept set while extracting `"id"`.
struct JsonObjId(Option<String>);
impl<'de> serde::Deserialize<'de> for JsonObjId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("a JSON object") }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id = None;
                while let Some(IsIdKey(is_id)) = map.next_key::<IsIdKey>()? {
                    if is_id {
                        id = match map.next_value::<Value>()? {
                            Value::String(s) if !s.is_empty() => Some(s),
                            _ => None,
                        };
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(id)
            }
        }
        d.deserialize_any(V).map(JsonObjId)
    }
}

fn scan_chunk(summary: &mut RoomSummary, base: u64, data: &[u8]) {
    if std::str::from_utf8(data).is_err() { summary.fault = Some("undecodable".into()); }
    let (mut raw, mut valid, mut pos, mut last_valid_chunk) = (0usize, 0usize, base, None);
    let pieces: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    let last = pieces.len().saturating_sub(1);
    for (n, chunk) in pieces.iter().enumerate() {
        let end = pos + chunk.len() as u64 + u64::from(n < last);
        if !chunk.is_empty() {
            raw += 1;
            if let Ok(JsonObjId(id)) = serde_json::from_str::<JsonObjId>(&String::from_utf8_lossy(chunk)) {
                let idx = summary.spans.len();
                summary.spans.push((pos, end));
                if let Some(id) = id { summary.row_ids.insert(id, idx); }
                last_valid_chunk = Some(*chunk);
                valid += 1;
            }
        }
        pos = end;
    }
    if summary.fault.is_none() && valid != raw { summary.fault = Some("torn-rows".into()); }
    if let Some(row) = last_valid_chunk.and_then(parse_obj) { summary.last_row = Some(row); }
}

fn scan_full(path: &Path) -> RoomSummary {
    let data = match read_regular(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RoomSummary::default(),
        Err(_) => return RoomSummary::unreadable(),
    };
    let mut s = RoomSummary::default();
    scan_chunk(&mut s, 0, &data);
    set_proof(&mut s, data.len() as u64, &data);
    s
}

fn scan_incremental(path: &Path, prev: &RoomSummary, new_len: u64) -> Option<RoomSummary> {
    if prev.covered == 0 || new_len <= prev.covered { return None; }
    let proof_len = prev.proof.len();
    let start = prev.covered.saturating_sub(proof_len as u64);
    let mut file = open_ro(path)?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((new_len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    if buf.len() < proof_len || buf[..proof_len] != prev.proof[..] { return None; }
    let delta = &buf[proof_len..];
    let mut next = prev.clone();
    scan_chunk(&mut next, prev.covered, delta);
    set_proof(&mut next, prev.covered + delta.len() as u64, &buf);
    Some(next)
}

/// Read and parse only `summary.spans[start_idx..]` in one bounded seek + read.
fn read_row_range(store: &ChatStore, room: &str, summary: &RoomSummary, start_idx: usize) -> Option<Vec<Row>> {
    if summary.is_unreadable() { return None; }
    let total = summary.spans.len();
    if start_idx >= total { return Some(Vec::new()); }
    let (base, end) = (summary.spans[start_idx].0, summary.spans[total - 1].1);
    let mut file = open_ro(&store.room_path(room))?;
    file.seek(SeekFrom::Start(base)).ok()?;
    let mut buf = vec![0u8; end.saturating_sub(base) as usize];
    file.read_exact(&mut buf).ok()?;
    let mut out = Vec::with_capacity(total - start_idx);
    for &(s, e) in &summary.spans[start_idx..] {
        let slice = &buf[(s - base) as usize..(e - base) as usize];
        if let Some(row) = parse_obj(slice.strip_suffix(b"\n").unwrap_or(slice)) { out.push(row); }
    }
    Some(out)
}

fn read_mark(store: &ChatStore, room: &str) -> Option<Map<String, Value>> {
    let file = open_ro(&ownerread::mark_path(store, room))?;
    if !file.metadata().ok()?.is_file() { return None; }
    let mut bytes = Vec::new();
    file.take(MARK_MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MARK_MAX_BYTES { return None; }
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(st) => Some(st),
        _ => None,
    }
}

fn cursor_from_summary(store: &ChatStore, room: &str, summary: &RoomSummary) -> usize {
    let Some(st) = read_mark(store, room) else { return 0; };
    if let Some(&idx) = nonempty_str(&st, "rid").and_then(|rid| summary.row_ids.get(rid)) {
        return idx + 1;
    }
    st.get("n").and_then(Value::as_u64).map(|n| n as usize).filter(|&n| n <= summary.total()).unwrap_or(0)
}

fn owner_rail(row: &Row, names: &[String]) -> bool {
    let origin = row.get("origin").and_then(Value::as_str).unwrap_or("");
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").to_lowercase();
    ownerread::OWNER_RAILS.contains(&origin) && names.iter().any(|n| n.to_lowercase() == from)
}

fn unread_from_summary(store: &ChatStore, room: &str, summary: &RoomSummary, cap: usize, names: &[String]) -> Option<ownerread::Unread> {
    if summary.is_unreadable() { return None; }
    let (start, total) = (cursor_from_summary(store, room, summary), summary.total());
    if start >= total {
        return Some(ownerread::Unread { unread: 0, mentions: 0, more: 0, answers: Vec::new() });
    }
    let first = start.max(total.saturating_sub(cap));
    let omitted = first - start;
    let tail = read_row_range(store, room, summary, first)?;
    let mut out = ownerread::Unread { unread: omitted, mentions: 0, more: omitted, answers: Vec::new() };
    for row in &tail {
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() || truthy(row.get("react")) || owner_rail(row, names) { continue; }
        out.unread += 1;
        if ownerread::mentions(text, names) {
            out.mentions += 1;
            let from = nonempty_str(row, "from").unwrap_or("?");
            out.answers.insert(0, json!({"room": room, "id": row.get("id"), "from": from, "ts": row.get("ts"), "text": text}));
        }
    }
    Some(out)
}

/// Single `read_dir` pass over `chat_dir` collecting `.owner-read` and `.owner-unread` slugs.
fn chat_dir_flags(store: &ChatStore) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut marked, mut unread) = (BTreeSet::new(), BTreeSet::new());
    let Ok(entries) = std::fs::read_dir(&store.chat_dir) else { return (marked, unread); };
    for name in entries.filter_map(|e| e.ok()?.file_name().into_string().ok()) {
        if let Some(stem) = name.strip_suffix(ownerread::SUFFIX) { marked.insert(stem.to_owned()); }
        else if let Some(stem) = name.strip_suffix(".owner-unread") { unread.insert(stem.to_owned()); }
    }
    (marked, unread)
}

struct HeldRoom { stamp: Stamp, summary: Arc<RoomSummary>, approx_bytes: usize, tick: u64 }

#[derive(Default)]
struct RoomRowsState { map: HashMap<String, HeldRoom>, bytes: usize, tick: u64 }

impl RoomRowsState {
    fn remove(&mut self, room: &str) {
        if let Some(old) = self.map.remove(room) { self.bytes = self.bytes.saturating_sub(old.approx_bytes); }
    }
}

/// The rooms' incremental summaries, bounded by entry count and estimated heap bytes (LRU eviction), updated O(delta)
/// on append without holding the lock across I/O.
struct RoomRows { max_entries: usize, max_bytes: usize, held: Mutex<RoomRowsState> }

impl Default for RoomRows {
    fn default() -> Self { Self::new(DEFAULT_ROOM_ROWS_MAX_ENTRIES, DEFAULT_ROOM_ROWS_MAX_BYTES) }
}

impl RoomRows {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { max_entries: max_entries.max(1), max_bytes: max_bytes.max(1024), held: Mutex::new(RoomRowsState::default()) }
    }

    fn evict_room(&self, room: &str) { lock_unpoison(&self.held).remove(room); }

    /// Non-blocking census snapshot: `(entries, max_entries, bytes_or_unknown_if_busy, max_bytes)`.
    fn census(&self) -> (usize, usize, Option<u64>, u64) {
        let st = match self.held.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return (0, self.max_entries, None, self.max_bytes as u64),
        };
        (st.map.len(), self.max_entries, Some(st.bytes as u64), self.max_bytes as u64)
    }

    /// `(summary, mtime seconds)` of `room`, from the hold when its file is unchanged, or updated incrementally on append.
    fn get(&self, store: &ChatStore, room: &str) -> (Arc<RoomSummary>, Option<f64>) {
        let path = store.room_path(room);
        let meta = match regular_meta(&path) {
            Meta::File(m) => m,
            Meta::Missing => { self.evict_room(room); return (Arc::new(RoomSummary::default()), None); }
            Meta::Unreadable => { self.evict_room(room); return (Arc::new(RoomSummary::unreadable()), None); }
        };
        let (stamp, mtime) = (file_stamp(&meta), meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9);
        let prev = {
            let mut st = lock_unpoison(&self.held);
            let next_tick = st.tick.saturating_add(1);
            if let Some(entry) = st.map.get_mut(room) {
                if entry.stamp == stamp {
                    entry.tick = next_tick;
                    let hit = Arc::clone(&entry.summary);
                    st.tick = next_tick;
                    return (hit, Some(mtime));
                }
                (entry.stamp.0 == stamp.0 && entry.stamp.1 == stamp.1).then(|| Arc::clone(&entry.summary))
            } else { None }
        };
        let next = prev.as_deref().and_then(|p| scan_incremental(&path, p, stamp.2)).unwrap_or_else(|| scan_full(&path));
        let approx_bytes = next.approx_bytes(room.len());
        let cacheable = !next.is_unreadable() && approx_bytes <= self.max_bytes;
        let arc = Arc::new(next);
        {
            let mut st = lock_unpoison(&self.held);
            st.remove(room);
            if cacheable {
                st.tick = st.tick.saturating_add(1);
                let tick = st.tick;
                st.map.insert(room.to_string(), HeldRoom { stamp, summary: Arc::clone(&arc), approx_bytes, tick });
                st.bytes = st.bytes.saturating_add(approx_bytes);
                while st.map.len() > self.max_entries || st.bytes > self.max_bytes {
                    let Some(victim) = st.map.iter().filter(|(k, _)| k.as_str() != room).min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) else { break };
                    st.remove(&victim);
                }
            }
        }
        (arc, Some(mtime))
    }
}

/// Owner unread summary across every marked chat room (gen3 `console_pages.py:unread_total` / `unread_badge`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnreadSummary {
    pub unread: usize,
    pub mentions: usize,
    pub more: bool,
    pub not_read: usize,
}

impl UnreadSummary {
    /// Nav badge & title beacon string (`"12"` or `"12+"`), or `None` when no unread rows exist.
    pub fn badge(&self) -> Option<String> {
        if self.unread == 0 { return None; }
        Some(format!("{}{}", self.unread, if self.more || self.not_read > 0 { "+" } else { "" }))
    }
}

/// Upper bound on rooms cached in [`UnreadCache`] (~400 KiB worst-case).
const UNREAD_CACHE_MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedRoomUnread { stamp: Stamp, mark: (Option<String>, Option<u64>), unread: usize, mentions: usize, more: bool }

/// Bounded per-room stamp-keyed cache for [`ChatPage::unread_summary_cached`].
#[derive(Default)]
pub(crate) struct UnreadCache { cap: usize, names: Vec<String>, rooms: HashMap<String, CachedRoomUnread> }

/// The Chat page over duty 9's store.
pub struct ChatPage {
    store: ChatStore,
    settings: ChatSettings,
    rows: RoomRows,
}

impl ChatPage {
    /// Stamp-keyed incremental unread summary across every readable room and DM lane (gen3 `unread_total` / shell beacon):
    /// only rooms whose `.jsonl` stamp or `.owner-read` cursor changed are re-read.
    pub(crate) fn unread_summary(&self, cs: &ConsoleSettings, cache: &Mutex<UnreadCache>) -> UnreadSummary {
        let (names, cap) = (self.owner_names(), cs.chat_unread_cap);
        let (marked_slugs, _) = chat_dir_flags(&self.store);
        let mut out = UnreadSummary::default();
        let mut targets = Vec::new();
        for dms in [false, true] {
            let (listed, skipped) = partial_rooms(&self.store, dms);
            out.not_read += skipped;
            for room in listed {
                let meta = match regular_meta(&self.store.room_path(&room)) {
                    Meta::File(m) => m,
                    Meta::Missing => continue,
                    Meta::Unreadable => { out.not_read += 1; continue; }
                };
                let mark = if marked_slugs.contains(&slug(&room)) {
                    read_mark(&self.store, &room).map_or((None, None), |st| (
                        nonempty_str(&st, "rid").map(str::to_owned),
                        st.get("n").and_then(Value::as_u64),
                    ))
                } else { (None, None) };
                targets.push((room, file_stamp(&meta), mark));
            }
        }
        let mut misses = Vec::new();
        let needs_sync = {
            let st = lock_unpoison(cache);
            let valid = st.cap == cap && st.names == names;
            for (room, stamp, mark) in &targets {
                if valid {
                    if let Some(h) = st.rooms.get(room).filter(|h| h.stamp == *stamp && h.mark == *mark) {
                        out.unread += h.unread; out.mentions += h.mentions; out.more |= h.more;
                        continue;
                    }
                }
                misses.push((room.clone(), *stamp, mark.clone()));
            }
            !valid || st.rooms.len() != targets.len()
        };
        let mut computed = Vec::with_capacity(misses.len());
        for (room, stamp, mark) in misses {
            let (src, _) = self.rows.get(&self.store, &room);
            match unread_from_summary(&self.store, &room, &src, cap, &names) {
                Some(got) => {
                    let more = got.more > 0;
                    out.unread += got.unread; out.mentions += got.mentions; out.more |= more;
                    computed.push((room, Some(CachedRoomUnread { stamp, mark, unread: got.unread, mentions: got.mentions, more })));
                }
                None => { out.not_read += 1; computed.push((room, None)); }
            }
        }
        if needs_sync || !computed.is_empty() {
            let live: BTreeSet<&str> = targets.iter().map(|(r, _, _)| r.as_str()).collect();
            let mut st = lock_unpoison(cache);
            if st.cap != cap || st.names != names { st.rooms.clear(); st.cap = cap; st.names = names; }
            st.rooms.retain(|k, _| live.contains(k.as_str()));
            for (room, entry) in computed {
                match entry {
                    Some(e) if st.rooms.contains_key(&room) || st.rooms.len() < UNREAD_CACHE_MAX_ENTRIES => { st.rooms.insert(room, e); }
                    None => { st.rooms.remove(&room); }
                    Some(_) => {}
                }
            }
        }
        out
    }
    /// Over the chat store at \`chat_dir\`, whose global dir (keys, settings) is \`state_root\`, as duty 9 binds it.
    pub fn new(chat_dir: &Path, state_root: &Path) -> Self {
        Self::with_settings_root(chat_dir, state_root, state_root)
    }

    /// Over the chat store at \`chat_dir\` / \`state_root\`, reading chat settings (including \`chat.owner_names\`) from
    /// \`settings_root\` so a front with a separate global settings dir never falls back to the login user.
    pub fn with_settings_root(chat_dir: &Path, state_root: &Path, settings_root: &Path) -> Self {
        Self {
            store: ChatStore::new(chat_dir, state_root).with_settings_root(settings_root),
            settings: ChatSettings::new(settings_root),
            rows: RoomRows::default(),
        }
    }

    /// Configure the entry and byte caps on the room-summary hold.
    pub fn with_room_rows_cap(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.rows = RoomRows::new(max_entries, max_bytes);
        self
    }

    /// Live room-summary hold census: `(entries, max_entries, bytes, max_bytes)`.
    pub fn room_rows_census(&self) -> (usize, usize, Option<u64>, u64) {
        self.rows.census()
    }

    /// The owner's display names, lowercased (gen3 machine.owner_names).
    fn owner_names(&self) -> Vec<String> {
        fleetd_chat::needs_act::owner_names(&self.settings)
    }

    /// The first configured owner name, else the login (gen3 machine.owner_name): who his posts are from.
    pub fn owner_name(&self) -> String {
        if let Some(n) = self.settings.words("chat.owner_names").iter().map(|n| n.trim()).find(|n| !n.is_empty()) {
            return n.to_string();
        }
        ["LOGNAME", "USER", "LNAME", "USERNAME"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "owner".into())
    }

    /// One view: the room list (or the DM lanes), and for `arg` that room's newest rows. -> (status, data).
    pub fn read(&self, arg: &str, query: &Map<String, Value>, cs: &ConsoleSettings) -> (u16, Value) {
        let q = |k: &str| query.get(k).and_then(Value::as_str).unwrap_or("");
        let dms = q("dms") == "1" || arg.starts_with(DM_PREFIX);
        let (listed, mut not_indexed) = partial_rooms(&self.store, dms);
        let (names, now, cap) = (self.owner_names(), now_s(), cs.chat_unread_cap);
        let (marked_slugs, unread_slugs) = chat_dir_flags(&self.store);
        let (mut rows, mut owner_unread, mut rows_total) = (Vec::with_capacity(listed.len()), 0, 0);
        for name in &listed {
            let (src, mtime) = self.rows.get(&self.store, name);
            let readable = !src.is_unreadable();
            let total = readable.then(|| src.total());
            let flag = unread_slugs.contains(&slug(name));
            owner_unread += usize::from(flag);
            not_indexed += usize::from(total.is_none());
            rows_total += total.unwrap_or(0);
            let row = json_map(json!({
                "room": name, "rows": total, "owner_unread": flag,
                "age_s": mtime.map(|m| (now - m).max(0.0) as i64),
            }));
            rows.push((row, readable.then_some(src)));
        }
        rows.sort_by_key(|(r, _)| r["age_s"].as_i64().map_or((1, 0), |a| (0, a)));
        let needle = q("q").to_lowercase();
        let mut shown: Vec<Listed> = rows.into_iter()
            .filter(|(r, _)| needle.is_empty() || r["room"].as_str().unwrap_or("").to_lowercase().contains(&needle))
            .collect();
        let unread_only = q("unread") == "1";
        let fill_for_you = |list: &mut [Listed]| {
            for (row, src) in list {
                let name = row["room"].as_str().unwrap_or("");
                let total = row["rows"].as_u64().map(|n| n as usize);
                let fy = if marked_slugs.contains(&slug(name)) {
                    src.as_deref().and_then(|s| unread_from_summary(&self.store, name, s, cap, &names)).map_or(Value::Null, |u| u.to_value())
                } else if let Some(n) = total.filter(|&n| n > 0 && !dms) {
                    json!({"unread": n.min(cap), "mentions": 0, "more": n > cap, "answers": []})
                } else { Value::Null };
                row.insert("for_you".into(), fy);
            }
        };
        let truncate = |list: &mut Vec<Listed>| { if q("all") != "1" { list.truncate(cs.chat_rooms_shown); } };
        let matched = if unread_only {
            fill_for_you(&mut shown);
            shown.retain(|(r, _)| r["for_you"]["unread"].as_u64().unwrap_or(0) > 0);
            let n = shown.len();
            truncate(&mut shown);
            n
        } else {
            let n = shown.len();
            truncate(&mut shown);
            fill_for_you(&mut shown);
            n
        };
        let arg_exists = !arg.is_empty() && listed.iter().any(|r| r == arg);
        let verifier = (!shown.is_empty() || arg_exists).then(|| Verifier::new(&self.store));
        if let Some(v) = verifier.as_ref() {
            for (row, src) in &mut shown {
                let last = src.as_ref().and_then(|s| s.last_row.as_ref())
                    .map_or(Value::Null, |r| json!(fleetd_chat::render::fmt(r, v, None, None)));
                row.insert("last".into(), last);
            }
        }
        let mut data = json_map(json!({
            "count": listed.len(), "matched": matched, "rows_total": rows_total,
            "unread_only": unread_only, "owner_unread": owner_unread, "not_indexed": not_indexed,
            "rooms": shown.iter().map(|(r, _)| Value::Object(r.clone())).collect::<Vec<_>>(),
            "q": q("q"), "room": Value::Null, "dms": dms, "quiet_s": cs.chat_quiet_days * 86_400.0,
        }));
        if arg.is_empty() { return (200, Value::Object(data)); }
        if !arg_exists {
            data.insert("missing".into(), json!(arg));
            return (404, Value::Object(data));
        }
        let count = bounded(q("last"), cs.chat_rows_shown);
        let (src, _) = self.rows.get(&self.store, arg);
        let v = verifier.as_ref().expect("verifier built when arg_exists");
        let room = self.room_view(arg, &src, count, q("full") == "1", marked_slugs.contains(&slug(arg)), dms, &names, cs, v);
        data.insert("room".into(), room);
        (200, Value::Object(data))
    }

    /// Seat presence strip: `{up: [seat], idle: n}` (gen3 `console_pages.py:presence`).
    fn presence(&self, cs: &ConsoleSettings) -> Value {
        let (rows, failed) = fleetd_chat::roster::roster_checked(&self.store);
        if failed { return json!({"why": "the roster can't be read"}); }
        let (now, fresh) = (now_s(), cs.chat_presence_s as f64);
        let mut seen: Vec<(f64, String)> = rows.iter().map(|(seat, val)| {
            (fleetd_chat::roster::last_seen(&self.store, seat, val.as_object()).unwrap_or(0.0), seat.clone())
        }).collect();
        seen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let up: Vec<String> = seen.iter().filter(|(at, _)| now - *at <= fresh).map(|(_, s)| s.clone()).collect();
        json!({"up": up, "idle": seen.len().saturating_sub(up.len())})
    }

    #[allow(clippy::too_many_arguments)]
    fn room_view(
        &self,
        name: &str,
        src: &RoomSummary,
        count: usize,
        full: bool,
        marked: bool,
        dm: bool,
        names: &[String],
        cs: &ConsoleSettings,
        v: &Verifier<'_>,
    ) -> Value {
        let total = src.total();
        let start = total.saturating_sub(count);
        let (not_read, window_owned) = match read_row_range(&self.store, name, src, start) {
            Some(rows) => (false, rows),
            None => (true, Vec::new()),
        };
        let window: Vec<&Row> = window_owned.iter().collect();
        let mark = marked.then(|| cursor_from_summary(&self.store, name, src));
        let val_s = |r: &Row, k: &str| r.get(k).map_or_else(|| "null".to_owned(), ToString::to_string);
        let key = |r: &Row, ts: &str, from: &str| (val_s(r, ts), val_s(r, from));
        let shown: HashSet<_> = window.iter().filter(|r| !truthy(r.get("react"))).map(|r| key(r, "ts", "from")).collect();
        let mut on = HashMap::new();
        for r in &window {
            if !truthy(r.get("react")) { continue; }
            let target = key(r, "tts", "tfrom");
            if shown.contains(&target) {
                let emoji = r.get("react").and_then(Value::as_str).unwrap_or("").to_owned();
                on.insert((target, val_s(r, "from"), emoji), !truthy(r.get("un")));
            }
        }
        let mut tally: HashMap<(String, String), BTreeMap<String, u64>> = HashMap::new();
        for ((target, _, emoji), state) in on {
            if state { *tally.entry(target).or_default().entry(emoji).or_default() += 1; }
        }
        let (prefix, idx) = (Prefix::of(&window), Index::of(&window));
        let pairs: Vec<(usize, &Row)> = window.iter().copied().enumerate().collect();
        let (mut lines, mut ts, mut ids, mut foreign, mut reply_to, mut reacts) = (vec![], vec![], vec![], vec![], vec![], vec![]);
        let mut new_at = Value::Null;
        for run in ack_runs(&pairs) {
            let (i, row) = run[0];
            if truthy(row.get("react")) && shown.contains(&key(row, "tts", "tfrom")) { continue; }
            if new_at.is_null() && mark.is_some_and(|m| start + i >= m) { new_at = json!(lines.len()); }
            let line = owner_row_untagged(run_line(&run, &prefix, Some(&idx), v), &run, names);
            lines.push(json!(cut_line(&run, &prefix, Some(&idx), line, full, &self.settings, v).text));
            ts.push(row.get("ts").cloned().unwrap_or(Value::Null));
            let message = !truthy(row.get("react"));
            ids.push(if message { row.get("id").filter(|i| i.is_string()).cloned().unwrap_or(Value::Null) } else { Value::Null });
            foreign.push(json!(!foreign_note(row).is_empty()));
            reply_to.push(row.get("reply_to").filter(|r| r.is_string()).cloned().unwrap_or(Value::Null));
            reacts.push(if message { tally.get(&key(row, "ts", "from")).map_or(Value::Null, |t| json!(t)) } else { Value::Null });
        }
        let for_you = if dm {
            Value::Null
        } else {
            unread_from_summary(&self.store, name, src, cs.chat_unread_cap, names).map_or(Value::Null, |u| u.to_value())
        };
        let presence = if dm { Value::Null } else { self.presence(cs) };
        json!({"name": name, "total": total, "last": count, "not_read": not_read, "lines": lines, "ts": ts, "ids": ids,
               "foreign": foreign, "reply_to": reply_to, "reacts": reacts, "new_at": new_at, "seat": Value::Null, "dm": dm,
               "marked": marked, "for_you": for_you, "presence": presence})
    }

    /// \`data\` with the opened room's write controls, for a request the owner may write on (gen3 \`_chat_controls\`).
    pub fn controls(&self, data: &mut Map<String, Value>, cs: &ConsoleSettings) {
        let me = self.owner_name();
        let (roster, _) = fleetd_chat::roster::roster_checked(&self.store);
        let mut names: Vec<String> = roster.keys().filter(|n| **n != me).cloned().collect();
        names.sort();
        data.insert("write".into(), json!(true));
        data.insert("reacts".into(), json!(cs.chat_reacts));
        data.insert("names".into(), json!(names));
    }

    /// (room, why): a room that exists, never a DM lane; the door posts only where the chat page reads (gen3 \`_room\`).
    fn room_of(&self, payload: &Map<String, Value>) -> Result<String, String> {
        let room = trimmed_field(payload, "room");
        if room.is_empty() { return Err("room is required".into()); }
        // The partial listing: only regular room logs are listed, and an unreadable sibling refuses no other room.
        if room.starts_with(DM_PREFIX) || !partial_rooms(&self.store, false).0.contains(&room) {
            return Err(format!("no room named {room}"));
        }
        Ok(room)
    }

    /// POST /api/owner/chat: his post in a room, as his (his name, origin \`web\`). -> (status, answer).
    pub fn post(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let room = match self.room_of(payload) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let Some(text) = trimmed_str(payload, "text") else { return err_json(400, "text is required"); };
        match post(&self.store, &room, &self.owner_name(), text, &web_opts()) {
            Ok(row) => (200, json!({"ok": true, "said": format!("Posted in {room}."), "room": room, "id": row.id})),
            Err(e) => err_json(503, format!("the post was not written: {e}")),
        }
    }

    /// POST /api/owner/chat/read: his read mark moved to the room's end. -> (status, answer).
    pub fn mark_read(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let room = match self.room_of(payload) { Ok(r) => r, Err(why) => return err_json(400, why) };
        match ownerread::mark_read(&self.store, &room) {
            Ok(Some((room, read))) => (200, json!({"ok": true, "said": format!("Marked {room} read."), "room": room, "read": read})),
            Ok(None) => err_json(503, format!("the room index can't answer for {room} yet; nothing was marked")),
            Err(e) => err_json(503, format!("the read mark was not written: {e}")),
        }
    }

    /// POST /api/owner/reply: reply to a row in a room (gen3 `ownerweb.py:chat_reply_route`).
    pub fn reply(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let room = match self.room_of(payload) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let to = trimmed_field(payload, "to");
        let (false, Some(text)) = (to.is_empty(), trimmed_str(payload, "text")) else {
            return err_json(400, "to and text are required");
        };
        match chat_reply(&self.store, &room, &self.owner_name(), &to, text, &web_opts()) {
            Ok(row) => (200, json!({"ok": true, "said": format!("Replied in {room}."), "room": room, "id": row.id})),
            Err(e) => err_json(400, e),
        }
    }

    /// POST /api/owner/react: toggle a reaction on a row (gen3 `ownerweb.py:react_route`).
    pub fn react(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let room = match self.room_of(payload) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let rid = trimmed_field(payload, "id");
        let (false, Some(emoji)) = (rid.is_empty(), trimmed_str(payload, "emoji")) else {
            return err_json(400, "id and emoji are required");
        };
        match owner_react(&self.store, &room, &rid, emoji, &self.owner_name()) {
            Ok(row) => {
                let verb = if truthy(row.get("un")) { "Took off" } else { "Reacted" };
                let sym = row.get("react").and_then(Value::as_str).unwrap_or(emoji);
                (200, json!({"ok": true, "said": format!("{verb} {sym}."), "room": room}))
            }
            Err(why) => err_json(400, why),
        }
    }

    /// POST /api/owner/dm: private message to a rostered seat (gen3 `ownerweb.py:dm_route`).
    pub fn dm(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let seat = trimmed_field(payload, "seat");
        if !valid_seat(&seat) { return err_json(400, "seat is a seat's name"); }
        let Some(text) = trimmed_str(payload, "text") else { return err_json(400, "text is required"); };
        let (roster, failed) = fleetd_chat::roster::roster_checked(&self.store);
        if failed { return err_json(400, "the roster can't be read; nothing was sent"); }
        if fleetd_chat::roster::canonical_keys(&seat, &roster).is_empty() {
            return err_json(400, format!("no seat named {seat} is on the roster"));
        }
        match chat_dm(&self.store, &seat, &self.owner_name(), text, &web_opts()) {
            Ok((_, row)) => (200, json!({"ok": true, "said": format!("Sent to {seat}."), "id": row.id})),
            Err(e) => err_json(400, e),
        }
    }
}

fn trimmed_field(payload: &Map<String, Value>, key: &str) -> String {
    match payload.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim().to_string(),
    }
}

fn valid_seat(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn bounded(raw: &str, default: usize) -> usize {
    match raw.parse::<usize>() {
        Ok(n) if raw.bytes().all(|b| b.is_ascii_digit()) && n > 0 && n <= 10 * default => n,
        _ => default,
    }
}

fn now_s() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) }

fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) { out.push(b as char); } else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

fn for_you_pill(got: &Value) -> String {
    let unread = got["unread"].as_u64().unwrap_or(0);
    if unread == 0 { return String::new(); }
    let more = if truthy(got.get("more")) { "+" } else { "" };
    let mentions = got["mentions"].as_u64().unwrap_or(0);
    let mention = if mentions > 0 { format!(r#" <span class="pill bad">@you {mentions}</span>"#) } else { String::new() };
    format!(r#" <span class="pill warn">{unread}{more} new</span>{mention}"#)
}

/// Shared leading day/time stamp splitter for read lines (`split_line`) and list previews (`strip_stamp`).
fn split_stamp(s: &str, strict_digits: bool) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let day = if b.len() > 7 && b[0].is_ascii_uppercase() && b[3] == b' ' && b[6] == b' ' { 7 } else { 0 };
    let t = s[day..].get(..7)?;
    let tb = t.as_bytes();
    let ok = t == "--:--Z "
        || (tb[2] == b':' && t.ends_with("Z ") && (!strict_digits || [0, 1, 3, 4].iter().all(|&i| tb[i].is_ascii_digit())));
    ok.then(|| (&s[..day + 6], &s[day + 7..]))
}

/// A read line's parts: \`[n] <id8> <stamp> <who>: <text>\` (gen3 \`_LINE\`).
fn split_line(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = line.trim_start();
    let rest = match rest.strip_prefix('[') {
        Some(r) => r.split_once(']')?.1.trim_start(),
        None => rest,
    };
    let (id, rest) = match rest.split_once(' ') {
        Some((id, r)) if (8..=12).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) => (id, r.trim_start()),
        _ => ("", rest),
    };
    let (stamp, rest) = split_stamp(rest, true)?;
    let end = rest.find([' ', ':'])?;
    let text = rest[end..].strip_prefix(": ").or_else(|| rest[end..].strip_prefix(' '))?;
    Some((id, stamp, &rest[..end], text))
}

fn opt_attr(name: &str, val: Option<&str>) -> String {
    val.map_or_else(String::new, |v| format!(r#" {name}="{}""#, esc(v)))
}

fn row_html(line: &str, ts: &Value, rid: Option<&str>, foreign: bool, reply_to: Option<&str>, reacts: &Value) -> String {
    let (cls, badge) = if foreign { (r#" class="foreign""#, r#" <span class="foreign-badge">another fleet</span>"#) } else { ("", "") };
    let Some((id, stamp, who, text)) = split_line(line) else {
        return format!(r#"<article{cls}><div class="txt">{}{badge}</div></article>"#, esc(line));
    };
    let when = ts.as_str().map_or_else(|| esc(stamp), |t| format!(r#"<time datetime="{}">{}</time>"#, esc(t), esc(stamp)));
    let under = match reacts.as_object() {
        Some(m) if !m.is_empty() => format!(r#"<div class="rx">{}</div>"#, m.iter().map(|(e, n)| format!("{} {}", esc(e), esc(&n.to_string()))).collect::<Vec<_>>().join(" ")),
        _ => String::new(),
    };
    format!(
        r#"<article{cls}{}{}><div class="meta"><b>{}</b>{badge} {when} <code>{}</code></div><div class="txt">{}</div>{under}</article>"#,
        opt_attr("data-id", rid), opt_attr("data-reply", reply_to), esc(who), esc(id), esc(text)
    )
}

fn composer(room: &str) -> String {
    format!(r#"<form class="post" data-write="chat"><textarea name="text" rows="2" placeholder="Write to {}"></textarea><button>Post</button></form>"#, esc(room))
}

/// A person's own row carries no seat-signature tag: the console's session is its authentication, and `[unsigned]` on
/// the message you just wrote reads as a warning about you. A seat's unsigned row keeps the tag.
fn owner_row_untagged(line: String, run: &[(usize, &Row)], names: &[String]) -> String {
    let own = run.len() == 1 && owner_rail(run[0].1, names);
    match line.strip_suffix(" [unsigned]") {
        Some(rest) if own => rest.to_owned(),
        _ => line,
    }
}

/// The page's HTML body (gen3 chat_draw).
pub fn draw(data: &Value) -> String {
    let (dms, q) = (truthy(data.get("dms")), data["q"].as_str().unwrap_or(""));
    let pl = |n: u64| if n == 1 { "" } else { "s" };
    let (rooms, rows_total) = (data["count"].as_u64().unwrap_or(0), data["rows_total"].as_u64().unwrap_or(0));
    let head = format!(
        r#"<div class="stats"><b>{rooms}</b> room{} <b>{rows_total}</b> row{}{}{}</div>"#,
        pl(rooms),
        pl(rows_total),
        match data["not_indexed"].as_u64().unwrap_or(0) { 0 => String::new(), n => format!(" <b>{n}</b> not indexed yet") },
        if truthy(data.get("unread_only")) { " <small>only rooms with something new for you</small>" } else { "" }
    );
    let what = if dms { "DM lane" } else { "room" };
    let form = format!(r#"<form class="find">{}<input name="q" value="{}" placeholder="Find a {what}" aria-label="Find a {what}"></form>"#, if dms { r#"<input type="hidden" name="dms" value="1">"# } else { "" }, esc(q));
    let lanes = format!(r#"<div class="chips"><a class="pill{}" href="/chat">Rooms</a><a class="pill{}" href="/chat?dms=1">DMs</a></div>"#, if dms { "" } else { " ok" }, if dms { " ok" } else { "" });
    let room = data.get("room").filter(|r| r.is_object());
    let current = room.and_then(|r| r["name"].as_str()).or_else(|| data["missing"].as_str()).unwrap_or("");
    let quiet_s = data["quiet_s"].as_f64().unwrap_or(0.0);
    let (mut plain, mut melds, mut quiet) = (String::new(), Vec::new(), Vec::new());
    for row in data["rooms"].as_array().into_iter().flatten() {
        let name = row["room"].as_str().unwrap_or("");
        let count = row["rows"].as_u64().map_or("?".to_string(), |n| n.to_string());
        let age = row["age_s"].as_i64();
        let last = row["last"].as_str().map(strip_stamp).unwrap_or("");
        let item = format!(
            r#"<a href="/chat/{}"{}><span class="rn">{}{}</span><span class="rc">{count} row{} - {} ago</span><span class="rl">{}</span></a>"#,
            quote(name), if name == current { r#" class="on""# } else { "" }, esc(name),
            for_you_pill(&row["for_you"]),
            if row["rows"].as_u64() == Some(1) { "" } else { "s" },
            age.map_or("?".to_string(), ago_words), esc(last)
        );
        if dms { plain.push_str(&item); }
        else if name.starts_with("meld-") { melds.push((name, item)); }
        else if age.is_some_and(|a| a as f64 > quiet_s) { quiet.push((name, item)); }
        else { plain.push_str(&item); }
    }
    for (label, group) in [("Melds", melds), ("Quiet rooms", quiet)] {
        if !group.is_empty() {
            plain.push_str(&format!(
                r#"<details class="fold"{}><summary>{label} <small>{}</small></summary>{}</details>"#,
                if group.iter().any(|(n, _)| *n == current) { " open" } else { "" }, group.len(),
                group.iter().map(|(_, i)| i.as_str()).collect::<String>()
            ));
        }
    }
    let matched = data["matched"].as_u64().unwrap_or(0);
    let more = if matched > data["rooms"].as_array().map_or(0, |a| a.len() as u64) {
        format!(r#"<a class="more" href="?all=1{}&amp;q={}">All {matched} {}</a>"#, if dms { "&amp;dms=1" } else { "" }, quote(q), if dms { "DM lanes" } else { "rooms" })
    } else { String::new() };
    let pane = if let Some(missing) = data["missing"].as_str() {
        format!(r#"<section class="room empty"><p class="notice warn">No room named {}.</p></section>"#, esc(missing))
    } else if let Some(room) = room {
        room_pane(data, room)
    } else {
        r#"<section class="room empty"><p>Pick a room.</p><p class="same cli">Same facts from the CLI: <code>fleet chat rooms</code></p></section>"#.to_string()
    };
    let side = format!(r#"<section class="list{}">{head}{lanes}{form}<div class="items">{plain}</div>{more}</section>"#, if current.is_empty() { "" } else { " has-room" });
    format!(r#"<div class="chat">{side}<div class="raildrag" id="chatrail" title="drag to resize — double-click resets"></div>{pane}</div>"#)
}

fn room_pane(data: &Value, room: &Value) -> String {
    let (name, total, last) = (room["name"].as_str().unwrap_or(""), room["total"].as_u64().unwrap_or(0), room["last"].as_u64().unwrap_or(0));
    let body = if truthy(room.get("not_read")) {
        format!(
            r#"<p class="notice">The room can't be read yet; it shows here once it can (<a href="/health">Health</a> says why).<span class="cli"> <code>fleet chat read --room {} --last 40</code> reads it whole.</span></p>"#,
            esc(name)
        )
    } else {
        let null = Value::Null;
        let at = |k: &str, i: usize| room[k].as_array().and_then(|a| a.get(i)).unwrap_or(&null);
        let dm = truthy(room.get("dm"));
        let mut rows: Vec<String> = room["lines"].as_array().into_iter().flatten().enumerate().map(|(i, line)| {
            let rid = if dm { None } else { at("ids", i).as_str() };
            row_html(line.as_str().unwrap_or(""), at("ts", i), rid, truthy(Some(at("foreign", i))), at("reply_to", i).as_str(), at("reacts", i))
        }).collect();
        if let Some(pos) = room["new_at"].as_u64().map(|n| n as usize).filter(|&p| p > 0 || total > rows.len() as u64) {
            rows.insert(pos.min(rows.len()), r#"<p class="new" id="new">New since you last looked</p>"#.to_string());
        }
        rows.concat()
    };
    let older = if total > last { format!(r#"<a class="more" href="?last={}">Show {} rows, of {total}</a>"#, last * 2, last * 2) } else { String::new() };
    let (mut write, mut attrs) = (String::new(), String::new());
    if truthy(data.get("write")) && !truthy(room.get("dm")) {
        write = composer(name) + r#"<p class="said" id="said"></p>"#;
        let unread = room["for_you"].is_null() || room["for_you"]["unread"].as_u64().unwrap_or(0) > 0;
        let words = |k: &str| data[k].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        attrs = format!(
            r#" data-room="{}"{} data-reacts="{}" data-names="{}""#,
            esc(name),
            if unread { format!(r#" data-unread="{total}""#) } else { String::new() },
            esc(&words("reacts")),
            esc(&words("names"))
        );
    }
    format!(
        r#"<section class="room"{attrs}><h2><a class="back" href="/chat">Rooms</a> {} <small>{total} rows</small>{}</h2>{}<div class="rows" id="rows">{older}{body}</div><button class="jump" type="button" hidden>Latest</button>{write}<span class="cli"> Same rows: <code>fleet chat read --room {} --last {last}</code>.</span></section>"#,
        esc(name), for_you_pill(&room["for_you"]), presence_strip(room.get("presence")), esc(name)
    )
}

const PRESENCE_SHOWN: usize = 12;

fn presence_strip(got: Option<&Value>) -> String {
    let Some(obj) = got.and_then(Value::as_object) else { return String::new(); };
    if let Some(why) = obj.get("why").and_then(Value::as_str) { return format!(r#"<p class="notice warn">{}</p>"#, esc(why)); }
    let up: Vec<&str> = obj.get("up").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let idle = obj.get("idle").and_then(Value::as_u64).unwrap_or(0);
    if up.is_empty() && idle == 0 { return String::new(); }
    let shown = &up[..up.len().min(PRESENCE_SHOWN)];
    let more = up.len().saturating_sub(shown.len());
    let head = if shown.is_empty() { "Nobody up".to_string() } else { format!("Up: {}", shown.iter().map(|s| esc(s)).collect::<Vec<_>>().join(", ")) };
    let extra = if more > 0 { format!(" +{more}") } else { String::new() };
    let idle_html = if idle > 0 { format!(" <small>{idle} idle</small>") } else { String::new() };
    format!(r#"<p class="presence">{head}{extra}{idle_html}</p>"#)
}

/// gen3 \`_STAMP\`: a list line's leading day/time stamp, which the list drops beside the room's age.
fn strip_stamp(line: &str) -> &str {
    split_stamp(line, false).map_or(line, |(_, rest)| rest)
}

#[cfg(test)]
mod room_rows_cap_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("fleet-roomrows-{tag}-{}-{ns}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_owners_own_row_loses_the_unsigned_tag_and_a_seats_keeps_it() {
        let names = vec!["you".to_owned()];
        let owner: Row = [("from".to_owned(), json!("You")), ("origin".to_owned(), json!("web"))].into_iter().collect();
        let seat: Row = [("from".to_owned(), json!("demo-claude")), ("origin".to_owned(), json!("web"))].into_iter().collect();
        assert_eq!(owner_row_untagged("you: hi [unsigned]".to_owned(), &[(0, &owner)], &names), "you: hi");
        assert_eq!(owner_row_untagged("demo-claude: hi [unsigned]".to_owned(), &[(0, &seat)], &names), "demo-claude: hi [unsigned]");
        // A row in the owner's name that came through none of the owner's doors: the tag is the one mark that tells.
        let in_his_name: Row = [("from".to_owned(), json!("You"))].into_iter().collect();
        assert_eq!(owner_row_untagged("you: hi [unsigned]".to_owned(), &[(0, &in_his_name)], &names), "you: hi [unsigned]");
    }

    #[test]
    fn room_rows_bounds_distinct_rooms() {
        let dir = Scratch::new("entries");
        let store = ChatStore::new(&dir.0, &dir.0);
        let rows = RoomRows::default();
        for i in 0..300usize {
            let name = format!("room-{i:03}");
            let line = format!("{}\n", json!({"id": format!("id-{i}"), "text": "hi"}));
            std::fs::write(store.room_path(&name), line).unwrap();
            let (summary, mtime) = rows.get(&store, &name);
            assert_eq!(summary.total(), 1);
            assert!(mtime.is_some());
        }
        let (held, max_entries, bytes, max_bytes) = rows.census();
        assert_eq!(max_entries, DEFAULT_ROOM_ROWS_MAX_ENTRIES);
        assert!(held <= 256, "RoomRows::held grew unbounded to {held} entries (> 256)");
        assert!(bytes.is_some_and(|b| b > 0 && b <= max_bytes), "census bytes out of range: {bytes:?}/{max_bytes}");
    }

    #[test]
    fn room_rows_refuses_symlinks_without_following_or_caching() {
        let dir = Scratch::new("symlink");
        let store = ChatStore::new(&dir.0, &dir.0);
        let real = store.room_path("real");
        std::fs::write(&real, "{\"id\":\"r1\",\"text\":\"ok\"}\n").unwrap();
        symlink(&real, store.room_path("link")).unwrap();
        symlink(dir.0.join("missing.jsonl"), store.room_path("dangling")).unwrap();

        let rows = RoomRows::default();
        let (link_sum, link_mtime) = rows.get(&store, "link");
        assert_eq!(link_sum.fault.as_deref(), Some("unreadable"), "symlink must be unreadable");
        assert!(link_mtime.is_none(), "symlink must not expose target mtime");
        let (dang_sum, dang_mtime) = rows.get(&store, "dangling");
        assert_eq!(dang_sum.fault.as_deref(), Some("unreadable"), "dangling symlink must be unreadable, not empty");
        assert!(dang_mtime.is_none());
        let held = rows.held.lock().unwrap();
        assert!(!held.map.contains_key("link") && !held.map.contains_key("dangling"), "symlinks must not be cached");
    }

    #[test]
    fn room_rows_evicts_lru_by_bytes_skips_oversized_and_drops_deleted() {
        let dir = Scratch::new("bytes-lru");
        let store = ChatStore::new(&dir.0, &dir.0);
        let write_room = |name: &str, rows_n: usize, pad: usize| {
            let mut body = String::new();
            let text = "x".repeat(pad);
            for i in 0..rows_n {
                body.push_str(&json!({"id": format!("{name}-{i:04}"), "text": &text}).to_string());
                body.push('\n');
            }
            std::fs::write(store.room_path(name), body).unwrap();
        };
        write_room("a", 80, 16);
        write_room("b", 80, 16);
        write_room("c", 80, 16);

        // Measure one room's approx_bytes, then set max_bytes to fit 2 rooms but not 3.
        let probe = RoomRows::default();
        probe.get(&store, "a");
        let one_bytes = probe.census().2.unwrap() as usize;
        let cap = (one_bytes * 2) + (one_bytes / 2);

        let page = ChatPage::new(&dir.0, &dir.0).with_room_rows_cap(16, cap);
        page.rows.get(&store, "a");
        page.rows.get(&store, "b");
        // Touch "a" so "b" becomes the LRU victim when "c" arrives.
        page.rows.get(&store, "a");
        page.rows.get(&store, "c");
        let (entries, max_entries, bytes, max_bytes) = page.room_rows_census();
        assert_eq!((max_entries, max_bytes), (16, cap as u64));
        assert_eq!(entries, 2, "byte cap must evict LRU to 2 entries");
        assert!(bytes.unwrap() <= max_bytes, "bytes {} > cap {}", bytes.unwrap(), max_bytes);
        {
            let st = page.rows.held.lock().unwrap();
            assert!(st.map.contains_key("a") && st.map.contains_key("c") && !st.map.contains_key("b"),
                "LRU victim must be 'b'; held keys: {:?}", st.map.keys().collect::<Vec<_>>());
        }

        // Oversized single room still parses cleanly and is not stored in the cache.
        write_room("huge", 600, 32);
        let (huge_sum, huge_mtime) = page.rows.get(&store, "huge");
        assert_eq!(huge_sum.total(), 600);
        assert!(huge_mtime.is_some());
        assert!(!page.rows.held.lock().unwrap().map.contains_key("huge"));

        // Deleting a cached room evicts it and reclaims its bytes on next read.
        std::fs::remove_file(store.room_path("a")).unwrap();
        let (gone, gone_mtime) = page.rows.get(&store, "a");
        assert_eq!(gone.total(), 0);
        assert!(gone_mtime.is_none());
        let (entries_after, _, bytes_after, _) = page.room_rows_census();
        assert_eq!(entries_after, 1);
        assert!(bytes_after.unwrap() < bytes.unwrap());
    }
}
