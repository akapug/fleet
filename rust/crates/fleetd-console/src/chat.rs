//! Rooms are read through [RoomRows], a resident hold of each room's parsed rows keyed by the file's identity, size and
//! mtime: a draw re-reads only a room whose file changed since the last draw, and the console's page hold
//! (console.chat_ttl_s) serves draws in between, retired by the owner's own writes.

pub(crate) mod shared;
mod visitor;
pub(crate) use visitor::{name_taken, of_project};

use crate::byte_cache::ByteCache;
use crate::render::{ago_words, esc};
use crate::roster::epoch_secs;
use crate::sensors::Agent;
use crate::settings::ConsoleSettings;
use crate::voice::call_record::{CutReceipt, TurnSource};
use fleetd_chat::meld;
use fleetd_chat::needs_act::sender_is_machine;
use fleetd_chat::owneraway;
use fleetd_chat::ownerread;
use fleetd_chat::post::{dm as chat_dm, owner_react, post, reply as chat_reply, PostOptions, Sender, Typed};
use fleetd_chat::postop::{self, Caller, Poster};
use fleetd_chat::readop::partial_rooms;
use fleetd_chat::roomname;
use fleetd_chat::render::{ack_ids, ack_runs, cut_line, foreign_note, run_line, truthy, Index, Prefix, Row, Verifier};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{agent_lane, dm_room, is_lane_of, is_person_lane, slug, ChatStore};
use fleetd_chat::types::ChatRow;
use fleetd_chat::viewer::{Eyes, Open, Viewer};
use fleetd_chat::wait::WakePlane;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, HeldDirectory, ReplaceOptions};
use fleetd_infra::ownerwords::SentFrom;
use fleetd_room::people::Person;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DM_PREFIX: &str = "dm-";
const CONSOLE_DOOR: &str = "web";
/// Bytes held right before `covered` to prove same-inode growth is an append rather than an in-place overwrite.
const PROOF_BYTES: usize = 64;
/// Same cap as `fleetd_chat::ownerread::MARK_MAX_BYTES`.
const MARK_MAX_BYTES: u64 = 4096;
/// Default cap on held room summaries (matches `ConsoleSettings::default().max_memo_entries`, sized above live room+DM working sets so LRU never thrashes).
pub const DEFAULT_ROOM_ROWS_MAX_ENTRIES: usize = 2048;
/// Default heap byte cap on held room summaries (32 MiB).
const DEFAULT_ROOM_ROWS_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Default per-sentence TTS upstream timeout (15s: bounds console worker hold and keeps fallback snappy).
const VOICE_TTS_DEFAULT_TIMEOUT_S: f64 = 15.0;
/// Shipped text and audio byte caps for `/api/owner/voice/tts`.
const VOICE_TTS_DEFAULT_MAX_TEXT: usize = 8192;
const VOICE_TTS_DEFAULT_MAX_AUDIO: usize = 4 * 1024 * 1024;
const VOICE_STT_DEFAULT_TIMEOUT_S: f64 = 15.0;
/// `console.voice_stt_first_url` gets this long for a turn (it takes 0.3 s, nine of ten 0.5), and is not asked again for this long after it failed.
const VOICE_STT_FIRST_TIMEOUT_S: f64 = 2.5;
const VOICE_STT_FIRST_RESTS: Duration = Duration::from_secs(60);
/// Shipped audio byte cap for `/api/owner/voice/stt` (4 MiB).
const VOICE_STT_DEFAULT_MAX_AUDIO: usize = 4 * 1024 * 1024;
/// Upper bound for the millisecond knobs `console.voice_stt_redemption_ms` and
/// `console.voice_stt_min_speech_ms` (`shipped_fleet.json`; defaults 1000/250 ride the page).
const VOICE_STT_MAX_TIMING_MS: usize = 60000;
/// Strict body cap for `POST /api/owner/voice/eot` (512 KiB covers <= 8 s of 16 kHz mono 16-bit WAV + framing).
pub(crate) const VOICE_EOT_MAX_BODY_BYTES: usize = 512 * 1024;
/// Shipped EOT upstream timeout (500 ms).
const VOICE_EOT_DEFAULT_TIMEOUT_MS: usize = 500;
/// `console.voice_ahead_ms`: the silence after which the page works ahead on an answer; 0 never does.
const VOICE_DEFAULT_AHEAD_MS: u64 = 200;
const VOICE_MAX_AHEAD_MS: u64 = 5_000;
/// Shipped phantom-noise speech floor (1500 ms).
const VOICE_STT_DEFAULT_PHANTOM_MS: usize = 1500;
/// Default and catalog max for `console.voice_stt_keep_turns` (`shipped_fleet.json`):
/// how many recent voice turn WAV+JSON captures the console keeps under
/// `<state>/console/voice-turns/` for QC; 0 keeps none and removes those already there.
const VOICE_STT_DEFAULT_KEEP_TURNS: u64 = 20;
const VOICE_STT_MAX_KEEP_TURNS: u64 = 1000;
/// The recordings one message may name: a few pieces, each with the tries made ahead of its end.
const VOICE_TURN_MAX_SOUNDS: usize = 20;
/// `console.voice_stt_url` names the transcription endpoint (an OpenAI-compatible
/// `POST /v1/audio/transcriptions`, the request shape a Parakeet transcription service answers);
/// unset or blank means unconfigured — the route answers a clear 503 and an unreachable
/// upstream a 502, either way the voice call falls back to its local engine.
const VOICE_STT_DEFAULT_MODEL: &str = "nemo-parakeet-tdt-0.6b-v3";

/// One listed room's row, and its incremental summary when the room could be read.
type Listed = (Map<String, Value>, Option<Arc<RoomSummary>>);

/// The rooms, or the private lanes, newest word first, and what their logs add up to.
struct Listing { rows: Vec<Listed>, not_indexed: usize, owner_unread: usize, rows_total: usize, arg_exists: bool }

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
    /// The newest row a person or an agent wrote: what the room list is ordered by and quotes.
    spoken: Option<Row>,
    /// Rows of the log that stand before the first span and are not his who reads ([`Self::heard_by`]); 0 for the whole room.
    before: usize,
}

impl RoomSummary {
    fn total(&self) -> usize { self.spans.len() }
    fn is_unreadable(&self) -> bool { self.fault.as_deref() == Some("unreadable") }
    fn unreadable() -> Self { Self { fault: Some("unreadable".into()), ..Default::default() } }

    /// The room as `by` has it: from the first row he hears (`Eyes::hears`), so what stands before it is in no count, no window
    /// and no last word. A log's times never go back, so the place is found by halves; a row that does not read is not his.
    fn heard_by(self: Arc<Self>, store: &ChatStore, room: &str, by: &Eyes) -> Arc<Self> {
        if by.since(room).is_none() || self.is_unreadable() { return self; }
        let heard = |row: &Row| by.hears(room, row.get("ts").and_then(Value::as_str).unwrap_or(""));
        let Some(mut file) = open_ro(&store.room_path(room)) else { return Arc::new(Self::unreadable()) };
        let before = self.spans.partition_point(|span| !read_spans_from_file(&mut file, std::slice::from_ref(span)).is_some_and(|rows| rows.first().is_some_and(heard)));
        let newest = |row: &Option<Row>| row.clone().filter(heard);
        Arc::new(Self {
            fault: self.fault.clone(), spans: self.spans[before..].to_vec(), before, last_row: newest(&self.last_row), spoken: newest(&self.spoken),
            row_ids: self.row_ids.iter().filter(|(_, at)| **at >= before).map(|(id, at)| (id.clone(), at - before)).collect(), ..Self::default()
        })
    }

    /// Estimated resident heap bytes of this summary plus its cache key.
    fn approx_bytes(&self, key_bytes: usize) -> usize {
        let id_keys: usize = self.row_ids.keys().map(String::capacity).sum();
        let id_tbl = self.row_ids.capacity() * (std::mem::size_of::<(String, usize)>() + 1);
        std::mem::size_of::<HeldRoom>() + std::mem::size_of::<Self>() + key_bytes + self.proof.capacity()
            + self.fault.as_ref().map_or(0, String::capacity) + self.spans.capacity() * std::mem::size_of::<(u64, u64)>()
            + id_tbl + id_keys + self.last_row.as_ref().map_or(0, row_heap_bytes) + self.spoken.as_ref().map_or(0, row_heap_bytes)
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

pub(crate) fn err_json(status: u16, why: impl std::fmt::Display) -> (u16, Value) {
    (status, json!({"error": why.to_string()}))
}

/// Where a row says it came from when somebody signed in here wrote it who is not the owner. No rail of the owner's.
use fleetd_infra::outside::PERSON;
/// Said to a signed-in person who is not the owner of this computer.
pub(crate) const NOT_YOURS: &str = "This is for the owner of this Fleet alone. Nothing was changed.";

fn web_opts() -> PostOptions {
    PostOptions { origin: Some("web".into()), ..Default::default() }
}

/// The words a message carries AFTER his word, as the fleet notice a pane's `/away <message>` writes. "" when he typed
/// none after it. [`owneraway::verb_of`]'s reading of a word, punctuation and all.
fn notice_after(text: &str, verb: &str) -> String {
    const PUNCT: &str = ".,;:!?()[]{}<>\"'`*~";
    let mut words = text.split_whitespace();
    while let Some(word) = words.next() {
        if word.trim_matches(|c: char| PUNCT.contains(c) || c.is_whitespace()) == verb { return words.collect::<Vec<_>>().join(" "); }
    }
    String::new()
}

/// `answer` with what he is told beside it; none when there is nothing to tell.
fn noted(mut answer: Value, note: String) -> Value {
    if !note.is_empty() {
        answer["note"] = json!(note);
    }
    answer
}

/// The page's `once`: the time it was made, in milliseconds (13 digits), and some chance. The page keeps it with the words
/// while no answer came, so one older than an hour counts as none: the same words then are new words, and are written.
pub(crate) fn once_of(payload: &Map<String, Value>) -> Option<&str> {
    let made = |once: &str| once.get(..13).and_then(|ms| ms.parse::<f64>().ok());
    trimmed_str(payload, "once").filter(|once| made(once).is_none_or(|ms| now_s() - ms / 1000.0 <= 3600.0))
}

/// `opts` with what the record of his words keeps of the message (an approved window, None, keeps nothing), and with the
/// page's `once`: the same words sent again under it find the row the first send wrote and write nothing.
fn typed_opts(opts: &PostOptions, payload: &Map<String, Value>, to: Option<&str>, from: Option<Sender>) -> PostOptions {
    let idem_key = once_of(payload).map(str::to_owned);
    PostOptions { typed: from.map(|from| Typed { to: to.map(str::to_owned), from }), idem_key, ..opts.clone() }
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
    let (mut raw, mut pos, mut valid) = (0usize, base, Vec::new());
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
                valid.push(*chunk);
            }
        }
        pos = end;
    }
    if summary.fault.is_none() && valid.len() != raw { summary.fault = Some("torn-rows".into()); }
    if let Some(row) = valid.last().and_then(|c| parse_obj(c)) { summary.last_row = Some(row); }
    // From the end, so a busy room costs a few rows; only a room of nothing but automatic rows is looked through whole, once.
    if let Some(row) = valid.iter().rev().filter_map(|c| parse_obj(c)).find(|r| !automatic(r)) { summary.spoken = Some(row); }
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

/// Bounded, LRU, symlink-safe, racy-clean (2 s) verdict cache for `unread_from_summary` and `lane_new`.
/// Keeps compact counts/mentions (~16 B for `lane_new`, ~200 B for `unread`) across hundreds of rooms
/// and DM lanes so `/chat` draws hold no full-lane `Vec<Row>`. Registered under `console.chat.unread_summary`.
const SUMMARY_VERDICT_MAX_ENTRIES: usize = 2048;
const SUMMARY_VERDICT_MAX_BYTES: usize = 4 << 20;
const SUMMARY_VERDICT_MAX_ITEM_BYTES: usize = 256 << 10;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum VerdictKey {
    Unread { path: PathBuf, cap: usize, names_hash: u64 },
    LaneNew { path: PathBuf, cap: usize, names_hash: u64, floor: i64 },
}

impl VerdictKey {
    fn path_len(&self) -> usize {
        match self {
            Self::Unread { path, .. } | Self::LaneNew { path, .. } => path.as_os_str().len(),
        }
    }
}

#[derive(Clone)]
enum VerdictValue {
    Unread {
        first: usize,
        tail_unread: usize,
        mentions: usize,
        /// Per-row flags in chronological order for `first..total`:
        /// bit 0 (`1`) = counts toward `tail_unread`, bit 1 (`2`) = counts toward `mentions`.
        /// Empty when the cached slice length differed from `total - first` (disables sliding).
        window_flags: std::collections::VecDeque<u8>,
        /// Mention answers for rows in `first..total`, newest row first `(row_idx, answer)`.
        answers: std::collections::VecDeque<(usize, Value)>,
    },
    LaneNew { count: usize, more: bool, owner_seen: bool, own: bool },
}

struct CachedVerdict {
    stamp: crate::backing::FileStamp,
    probe: fleetd_infra::filecache::AppendProbe,
    total: usize,
    end: u64,
    value: VerdictValue,
    approx_bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct SummaryVerdictCacheState {
    map: HashMap<VerdictKey, CachedVerdict>,
    bytes: usize,
    tick: u64,
}

impl SummaryVerdictCacheState {
    fn remove(&mut self, key: &VerdictKey) {
        if let Some(old) = self.map.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn insert(&mut self, key: VerdictKey, mut entry: CachedVerdict) {
        if entry.approx_bytes > SUMMARY_VERDICT_MAX_ITEM_BYTES || entry.approx_bytes > SUMMARY_VERDICT_MAX_BYTES {
            return;
        }
        self.remove(&key);
        while self.map.len() >= SUMMARY_VERDICT_MAX_ENTRIES
            || self.bytes.saturating_add(entry.approx_bytes) > SUMMARY_VERDICT_MAX_BYTES
        {
            let Some(oldest) = self.map.iter().min_by_key(|(_, v)| v.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.bytes = self.bytes.saturating_add(entry.approx_bytes);
        self.map.insert(key, entry);
    }
}

static SUMMARY_VERDICT_CACHE: OnceLock<Mutex<SummaryVerdictCacheState>> = OnceLock::new();

fn summary_verdict_cache() -> &'static Mutex<SummaryVerdictCacheState> {
    SUMMARY_VERDICT_CACHE.get_or_init(|| {
        Mutex::new(SummaryVerdictCacheState::default())
    })
}

fn verdict_approx_bytes(key: &VerdictKey, value: &VerdictValue) -> usize {
    let val_bytes = match value {
        VerdictValue::LaneNew { .. } => 40,
        VerdictValue::Unread { window_flags, answers, .. } => {
            96 + window_flags.capacity()
                + answers.capacity().saturating_mul(std::mem::size_of::<(usize, Value)>())
                + answers.iter().map(|(_, v)| value_heap_bytes(v)).sum::<usize>()
        }
    };
    key.path_len().saturating_add(256).saturating_add(val_bytes)
}

fn eyes_fingerprint(by: &Eyes, room: &str) -> u64 {
    // Which rooms are open to him (`Eyes::open`) changes no count of a room, only whether it is counted; since when, it does.
    let mut joined = by.whose.key().map_or_else(String::new, |key| format!("{key}\n{:?}\n", by.since(room)));
    for n in &by.names {
        joined.push_str(n);
        joined.push('\0');
    }
    let hex = fleetd_infra::crypto::sha256_hex(joined.as_bytes());
    u64::from_str_radix(&hex[..16], 16).unwrap_or(0)
}

/// The last row of the room whose `ts` is at or before `drawn_s`, read FROM THE END (task/357, the press cost): the mark-all
/// press needs only the rows near the drawing, so it reads the room's newest `cap` rows first and widens only when the
/// drawing falls before them. A room's `ts` is written at append and is non-decreasing down the file, so the last row at or
/// before the drawing in the window is the LAST one in the whole room; a window whose earliest row is already after the
/// drawing is widened once to the whole file, which is the old `read_row_range(.., 0)` answer. Returns the absolute index of
/// that row and the parsed rows of the window it was found in (indexed from the window start), or `None` when the room does
/// not read, like [`read_row_range`]. Returns `(absolute index of the last row at or before the
/// drawing, that row's offset within the returned `rows`, the rows)` — the offset, not `absolute - start`, so a window
/// that widened to the whole file still names the right row.
fn last_row_before(store: &ChatStore, room: &str, summary: &RoomSummary, drawn_s: f64, cap: usize) -> Option<(usize, usize, Arc<Vec<Row>>)> {
    let total = summary.total();
    if total == 0 { return None; }
    let rows_from = |start: usize| -> Option<Arc<Vec<Row>>> {
        let path = store.room_path(room);
        let stamp = crate::backing::FileStamp::of_file(&path)?;
        let rows = read_row_range(store, room, summary, start)?;
        // Fail closed on a rewrite, truncation or inode swap during the read, bracketed wider than before.
        if crate::backing::FileStamp::of_file(&path)? != stamp { return None; }
        Some(rows)
    };
    let start = total.saturating_sub(cap.max(1));
    let rows = rows_from(start)?;
    // The last row at or before the drawing, searched from the end. A row with no readable `ts` is never the one.
    let at_or_before = |r: &Row| r.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch).is_some_and(|t| t <= drawn_s);
    if let Some(k) = rows.iter().rposition(at_or_before) {
        return Some((start + k, k, rows));
    }
    // The drawing falls before this window: widen once to the whole file, the old answer. The offset is `k` itself.
    let rows = rows_from(0)?;
    rows.iter().rposition(at_or_before).map(|k| (k, k, rows))
}

/// Read and parse only `summary.spans[start_idx..]` in one bounded seek + read, refusing a symlink. Nothing is kept:
/// a room lies in memory, and holding its parsed rows saved no processor time.
fn read_row_range(store: &ChatStore, room: &str, summary: &RoomSummary, start_idx: usize) -> Option<Arc<Vec<Row>>> {
    if summary.is_unreadable() { return None; }
    let total = summary.spans.len();
    if start_idx >= total { return Some(Arc::new(Vec::new())); }
    let (base, end) = (summary.spans[start_idx].0, summary.spans[total - 1].1);
    let mut file = open_ro(&store.room_path(room))?;
    file.seek(SeekFrom::Start(base)).ok()?;
    let mut buf = vec![0u8; usize::try_from(end.saturating_sub(base)).ok()?];
    file.read_exact(&mut buf).ok()?;
    let mut out = Vec::with_capacity(total - start_idx);
    for &(s, e) in &summary.spans[start_idx..] {
        let slice = &buf[(s - base) as usize..(e - base) as usize];
        if let Some(row) = parse_obj(slice.strip_suffix(b"\n").unwrap_or(slice)) { out.push(row); }
    }
    Some(Arc::new(out))
}

fn read_mark(store: &ChatStore, room: &str, whose: &Viewer) -> Option<Map<String, Value>> {
    let bytes = crate::backing::read_cached_bounded_bytes(&ownerread::mark_path(store, room, whose), MARK_MAX_BYTES as usize).ok()?;
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(st) => Some(st),
        _ => None,
    }
}

fn cursor_from_summary(store: &ChatStore, room: &str, summary: &RoomSummary, whose: &Viewer) -> usize {
    let Some(st) = read_mark(store, room, whose) else { return 0; };
    if let Some(&idx) = nonempty_str(&st, "rid").and_then(|rid| summary.row_ids.get(rid)) {
        return idx + 1;
    }
    // A mark counts the rows of the log.
    st.get("n").and_then(Value::as_u64).map(|n| (n as usize).saturating_sub(summary.before)).filter(|&n| n <= summary.total()).unwrap_or(0)
}

fn read_spans_from_file(file: &mut std::fs::File, spans: &[(u64, u64)]) -> Option<Vec<Row>> {
    if spans.is_empty() {
        return Some(Vec::new());
    }
    let base = spans[0].0;
    let end = spans[spans.len() - 1].1;
    let len = usize::try_from(end.checked_sub(base)?).ok()?;
    file.seek(SeekFrom::Start(base)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    let mut rows = Vec::with_capacity(spans.len());
    for &(s, e) in spans {
        let a = usize::try_from(s.checked_sub(base)?).ok()?;
        let b = usize::try_from(e.checked_sub(base)?).ok()?;
        if b > buf.len() || a > b {
            return None;
        }
        let slice = buf[a..b].strip_suffix(b"\n").unwrap_or(&buf[a..b]);
        if let Some(row) = parse_obj(slice) {
            rows.push(row);
        }
    }
    Some(rows)
}

#[allow(clippy::too_many_arguments)]
fn fold_unread_indexed_rows(
    room: &str,
    start_idx: usize,
    rows: &[Row],
    by: &Eyes,
    tail_unread: &mut usize,
    mentions: &mut usize,
    mut window_flags: Option<&mut std::collections::VecDeque<u8>>,
    answers: &mut std::collections::VecDeque<(usize, Value)>,
) {
    for (offset, row) in rows.iter().enumerate() {
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() || truthy(row.get("react")) || by.wrote(row) {
            if let Some(flags) = window_flags.as_deref_mut() {
                flags.push_back(0);
            }
            continue;
        }
        let mut bits = 1u8;
        *tail_unread += 1;
        if fleetd_chat::address::mentions_any(text, &by.names) {
            bits |= 2;
            *mentions += 1;
            let from = nonempty_str(row, "from").unwrap_or("?");
            answers.push_front((
                start_idx + offset,
                json!({"room": room, "id": row.get("id"), "from": from, "ts": row.get("ts"), "text": text}),
            ));
        }
        if let Some(flags) = window_flags.as_deref_mut() {
            flags.push_back(bits);
        }
    }
}

fn slide_unread_window_front(
    cur_first: &mut usize,
    target_first: usize,
    tail_unread: &mut usize,
    mentions: &mut usize,
    window_flags: &mut std::collections::VecDeque<u8>,
    answers: &mut std::collections::VecDeque<(usize, Value)>,
) {
    while *cur_first < target_first {
        if let Some(bits) = window_flags.pop_front() {
            if bits & 1 != 0 {
                *tail_unread = tail_unread.saturating_sub(1);
            }
            if bits & 2 != 0 {
                *mentions = mentions.saturating_sub(1);
            }
        }
        *cur_first += 1;
    }
    while answers.back().is_some_and(|(idx, _)| *idx < target_first) {
        answers.pop_back();
    }
}

fn unread_answers_vec(answers: &std::collections::VecDeque<(usize, Value)>) -> Vec<Value> {
    answers.iter().map(|(_, v)| v.clone()).collect()
}

fn unread_from_summary(store: &ChatStore, room: &str, summary: &RoomSummary, cap: usize, by: &Eyes) -> Option<ownerread::Unread> {
    if summary.is_unreadable() { return None; }
    let (start, total) = (cursor_from_summary(store, room, summary, &by.whose), summary.total());
    if start >= total {
        return Some(ownerread::Unread { unread: 0, mentions: 0, more: 0, answers: Vec::new() });
    }
    let first = start.max(total.saturating_sub(cap));
    let omitted = first - start;
    let end = summary.spans[total - 1].1;
    let room_path = store.room_path(room);
    let key = VerdictKey::Unread { path: room_path.clone(), cap, names_hash: eyes_fingerprint(by, room) };

    // Fast settled hit: zero opens, zero read bytes (exact match or pure-RAM forward slide on mark advance).
    if let Some(st) = crate::backing::settled_file_stamp(&room_path) {
        let mut guard = lock_unpoison(summary_verdict_cache());
        let hit = guard
            .map
            .get(&key)
            .filter(|e| e.stamp == st && e.total == total && e.end == end)
            .and_then(|e| match &e.value {
                VerdictValue::Unread { first: cached_first, window_flags, .. }
                    if *cached_first == first
                        || (*cached_first < first && first <= total && window_flags.len() == total.saturating_sub(*cached_first)) =>
                {
                    Some(e.value.clone())
                }
                _ => None,
            });
        if let Some(VerdictValue::Unread {
            first: mut cur_first,
            mut tail_unread,
            mut mentions,
            mut window_flags,
            mut answers,
        }) = hit
        {
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            if let Some(entry) = guard.map.get_mut(&key) {
                entry.tick = tick;
            }
            drop(guard);
            if cur_first < first {
                slide_unread_window_front(&mut cur_first, first, &mut tail_unread, &mut mentions, &mut window_flags, &mut answers);
            }
            return Some(ownerread::Unread {
                unread: omitted + tail_unread,
                mentions,
                more: omitted,
                answers: unread_answers_vec(&answers),
            });
        }
    }

    let Some(mut file) = open_ro(&room_path) else {
        lock_unpoison(summary_verdict_cache()).remove(&key);
        return None;
    };
    let Ok(meta) = file.metadata() else { return None; };
    let cur_stamp = crate::backing::FileStamp::from_meta(&meta);
    let infra_stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);

    // Proof-checked O(delta) sliding-window append / unsettled same-stamp hit (reads only appended spans, never the whole tail).
    let prev = {
        let guard = lock_unpoison(summary_verdict_cache());
        guard.map.get(&key).and_then(|e| {
            let aligned = e.total <= total
                && e.end <= end
                && summary.spans.get(e.total).map_or(e.total == total, |s| s.0 == e.end);
            let slide_ok = match &e.value {
                VerdictValue::Unread { first: prev_first, window_flags, .. } => {
                    *prev_first <= first
                        && first <= e.total
                        && (*prev_first == first || window_flags.len() == e.total.saturating_sub(*prev_first))
                }
                _ => false,
            };
            (aligned && slide_ok).then(|| (e.probe.clone(), e.total, e.value.clone()))
        })
    };
    if let Some((
        probe,
        prev_total,
        VerdictValue::Unread {
            first: mut cur_first,
            mut tail_unread,
            mut mentions,
            mut window_flags,
            mut answers,
        },
    )) = prev
    {
        if probe.prefix_matches(&mut file, infra_stamp) {
            if cur_first < first {
                slide_unread_window_front(&mut cur_first, first, &mut tail_unread, &mut mentions, &mut window_flags, &mut answers);
            }
            if prev_total == total {
                return Some(ownerread::Unread {
                    unread: omitted + tail_unread,
                    mentions,
                    more: omitted,
                    answers: unread_answers_vec(&answers),
                });
            }
            if let Some(delta_rows) = read_spans_from_file(&mut file, &summary.spans[prev_total..total]) {
                let expected_delta = total - prev_total;
                if delta_rows.len() == expected_delta {
                    let track_flags = window_flags.len() == prev_total.saturating_sub(first);
                    if !track_flags {
                        window_flags.clear();
                    }
                    fold_unread_indexed_rows(
                        room,
                        prev_total,
                        &delta_rows,
                        by,
                        &mut tail_unread,
                        &mut mentions,
                        track_flags.then_some(&mut window_flags),
                        &mut answers,
                    );
                    let out_answers = unread_answers_vec(&answers);
                    if let Ok(next_probe) = fleetd_infra::filecache::AppendProbe::capture(&mut file, infra_stamp, end) {
                        if let Meta::File(post) = regular_meta(&room_path) {
                            if crate::backing::FileStamp::from_meta(&post) == cur_stamp {
                                let value = VerdictValue::Unread {
                                    first,
                                    tail_unread,
                                    mentions,
                                    window_flags,
                                    answers,
                                };
                                let approx_bytes = verdict_approx_bytes(&key, &value);
                                lock_unpoison(summary_verdict_cache()).insert(
                                    key,
                                    CachedVerdict { stamp: cur_stamp, probe: next_probe, total, end, value, approx_bytes, tick: 0 },
                                );
                            }
                        }
                    }
                    return Some(ownerread::Unread { unread: omitted + tail_unread, mentions, more: omitted, answers: out_answers });
                }
            }
        }
    }

    let tail = read_row_range(store, room, summary, first)?;
    let (mut tail_unread, mut mentions) = (0usize, 0usize);
    let track_flags = tail.len() == total.saturating_sub(first);
    let mut window_flags = if track_flags {
        std::collections::VecDeque::with_capacity(tail.len())
    } else {
        std::collections::VecDeque::new()
    };
    let mut answers = std::collections::VecDeque::new();
    fold_unread_indexed_rows(
        room,
        first,
        &tail,
        by,
        &mut tail_unread,
        &mut mentions,
        track_flags.then_some(&mut window_flags),
        &mut answers,
    );
    let out_answers = unread_answers_vec(&answers);
    if let Ok(probe) = fleetd_infra::filecache::AppendProbe::capture(&mut file, infra_stamp, end) {
        if let Meta::File(post) = regular_meta(&room_path) {
            if crate::backing::FileStamp::from_meta(&post) == cur_stamp {
                let value = VerdictValue::Unread { first, tail_unread, mentions, window_flags, answers };
                let approx_bytes = verdict_approx_bytes(&key, &value);
                lock_unpoison(summary_verdict_cache()).insert(
                    key,
                    CachedVerdict { stamp: cur_stamp, probe, total, end, value, approx_bytes, tick: 0 },
                );
            }
        }
    }
    Some(ownerread::Unread { unread: omitted + tail_unread, mentions, more: omitted, answers: out_answers })
}

/// Where the counting of a lane's new rows starts (task/357): the later of his last word in the window and the
/// "all seen up to the drawing" floor. `wrote` is the last row of the window that is his; the floor cuts by time.
fn lane_start(rows: &[Row], wrote: Option<usize>, floor_epoch: Option<i64>) -> usize {
    let by_word = wrote.map_or(0, |i| i + 1);
    let Some(floor) = floor_epoch else { return by_word };
    let by_time = rows.partition_point(|r| r.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch).is_none_or(|at| at < floor as f64));
    by_word.max(by_time)
}

/// The "all seen up to the drawing" time of one lane (task/357): `ownerread::ALL_SEEN_SUFFIX` beside its log, a small
/// JSON object `{"at": epoch seconds}` the mark-all press wrote. None when there is no file or it does not read.
fn lane_seen_at(store: &ChatStore, lane: &str) -> Option<i64> {
    let path = store.chat_dir.join(format!("{}{}", slug(lane), ownerread::ALL_SEEN_SUFFIX));
    let bytes = crate::backing::read_cached_bounded_bytes(&path, MARK_MAX_BYTES as usize).ok()?;
    match serde_json::from_slice::<Value>(&bytes).ok()? {
        Value::Object(st) => st.get("at").and_then(Value::as_i64),
        _ => None,
    }
}

/// What is new for a reader in a private lane, which no read mark covers: his own lane holds what anybody sent him, and an
/// agent's lane what that agent answered since he last wrote there. Agents writing to each other are nobody's answer to him.
/// `(rows, more than that)`; `None` when the lane does not read.
fn lane_new(store: &ChatStore, lane: &str, summary: &RoomSummary, cap: usize, by: &Eyes, floor_epoch: Option<i64>) -> Option<(usize, bool)> {
    if summary.is_unreadable() { return None; }
    let total = summary.total();
    if total == 0 {
        return Some((0, false));
    }
    let end = summary.spans[total - 1].1;
    let lane_path = store.room_path(lane);
    let key = VerdictKey::LaneNew { path: lane_path.clone(), cap, names_hash: eyes_fingerprint(by, lane), floor: floor_epoch.unwrap_or(0) };

    // Fast settled hit: zero opens, zero read bytes.
    if let Some(st) = crate::backing::settled_file_stamp(&lane_path) {
        let mut guard = lock_unpoison(summary_verdict_cache());
        let hit = guard
            .map
            .get(&key)
            .filter(|e| e.stamp == st && e.total == total && e.end == end)
            .map(|e| e.value.clone());
        if let Some(VerdictValue::LaneNew { count, more, .. }) = hit {
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            if let Some(entry) = guard.map.get_mut(&key) {
                entry.tick = tick;
            }
            return Some((count, more));
        }
    }

    let Some(mut file) = open_ro(&lane_path) else {
        lock_unpoison(summary_verdict_cache()).remove(&key);
        return None;
    };
    let Ok(meta) = file.metadata() else { return None; };
    let cur_stamp = crate::backing::FileStamp::from_meta(&meta);
    let infra_stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);

    let belongs = |who: &str| dm_room(who).eq_ignore_ascii_case(agent_lane(lane));
    // Another person has no lane of his own that agents send to: his are those agents keep with him.
    let own = by.whose.is_owner() && by.names.iter().any(|n| belongs(n));
    let count_qualifying = |rows: &[Row]| -> usize {
        rows.iter()
            .filter(|r| nonempty_str(r, "text").is_some() && !automatic(r) && (own || nonempty_str(r, "from").is_some_and(belongs)))
            .count()
    };

    // Proof-checked O(delta) append / unsettled same-stamp hit (avoids re-reading multi-MB DM lanes from byte 0).
    let prev = {
        let guard = lock_unpoison(summary_verdict_cache());
        guard.map.get(&key).and_then(|e| {
            let aligned = e.total <= total
                && e.end <= end
                && summary.spans.get(e.total).map_or(e.total == total, |s| s.0 == e.end);
            aligned.then(|| (e.probe.clone(), e.total, e.value.clone()))
        })
    };
    if let Some((probe, prev_total, VerdictValue::LaneNew { count, more, owner_seen, own: prev_own })) = prev {
        if prev_own == own && probe.prefix_matches(&mut file, infra_stamp) {
            if prev_total == total {
                return Some((count, more));
            }
            if let Some(delta_rows) = read_spans_from_file(&mut file, &summary.spans[prev_total..total]) {
                let wrote_delta = delta_rows
                    .iter()
                    .rposition(|r| by.wrote(r));
                let updated = if !own {
                    // A quiet capped tail hides both earlier questions and earlier answers.
                    // Recheck the window when a reply could appear or fall out of it.
                    let added = count_qualifying(&delta_rows);
                    match wrote_delta {
                        _ if delta_rows.len() > cap => None,
                        Some(i) => Some((count_qualifying(&delta_rows[i + 1..]), false, true)),
                        None if !owner_seen && prev_total > cap && added > 0 => None,
                        None if count > 0 && total > cap && added == 0 => None,
                        None if owner_seen => Some((count.saturating_add(added), false, true)),
                        None => Some((0, false, false)),
                    }
                } else if total <= cap {
                    let (next_count, next_owner_seen) = match wrote_delta {
                        Some(i) => (count_qualifying(&delta_rows[i + 1..]), true),
                        None => (count.saturating_add(count_qualifying(&delta_rows)), owner_seen),
                    };
                    Some((next_count, false, next_owner_seen))
                } else {
                    wrote_delta
                        .filter(|&i| delta_rows.len().saturating_sub(i) <= cap)
                        .map(|i| (count_qualifying(&delta_rows[i + 1..]), false, true))
                };
                if let Some((next_count, next_more, next_owner_seen)) = updated {
                    if let Ok(next_probe) = fleetd_infra::filecache::AppendProbe::capture(&mut file, infra_stamp, end) {
                        if let Meta::File(post) = regular_meta(&lane_path) {
                            if crate::backing::FileStamp::from_meta(&post) == cur_stamp {
                                let value = VerdictValue::LaneNew {
                                    count: next_count,
                                    more: next_more,
                                    owner_seen: next_owner_seen,
                                    own,
                                };
                                let approx_bytes = verdict_approx_bytes(&key, &value);
                                lock_unpoison(summary_verdict_cache()).insert(
                                    key,
                                    CachedVerdict { stamp: cur_stamp, probe: next_probe, total, end, value, approx_bytes, tick: 0 },
                                );
                            }
                        }
                    }
                    return Some((next_count, next_more));
                }
            }
        }
    }

    let mut start = total.saturating_sub(cap);
    let (count, more, owner_seen) = loop {
        let rows = read_row_range(store, lane, summary, start)?;
        let wrote = rows.iter().rposition(|r| by.wrote(r));
        // task/357: the "all seen up to the drawing" press keeps ONE time per lane; counting starts at the LATER of
        // his last word and that time, and nothing else moves the floor.
        let new = count_qualifying(&rows[lane_start(&rows, wrote, floor_epoch)..]);
        // An answer whose question is further back than the cap: only the whole lane can say whether he ever asked.
        if wrote.is_some() || new == 0 || own {
            break (new, own && wrote.is_none() && start > 0, wrote.is_some());
        }
        if start == 0 {
            break (0, false, false);
        }
        start = 0;
    };
    if let Ok(probe) = fleetd_infra::filecache::AppendProbe::capture(&mut file, infra_stamp, end) {
        if let Meta::File(post) = regular_meta(&lane_path) {
            if crate::backing::FileStamp::from_meta(&post) == cur_stamp {
                let value = VerdictValue::LaneNew { count, more, owner_seen, own };
                let approx_bytes = verdict_approx_bytes(&key, &value);
                lock_unpoison(summary_verdict_cache()).insert(
                    key,
                    CachedVerdict { stamp: cur_stamp, probe, total, end, value, approx_bytes, tick: 0 },
                );
            }
        }
    }
    Some((count, more))
}

/// The left list's tabs, by their word in the address; the first is the bare address.
const TABS: [(&str, &str); 4] = [("rooms", "Rooms"), ("agents", "Agents"), ("melds", "Meetings"), ("quiet", "Quiet")];

/// What a meeting room is called: who is in it where the room is a pair's standing one, else what it is about. None for
/// any other room, and for a pair whose names are not among `seats`.
fn meeting_name(room: &str, seats: &[String]) -> Option<String> {
    if let Some(rest) = room.strip_prefix(fleetd_chat::meld::standing::PREFIX) {
        let cut = |s: &str| s.to_lowercase().chars().take(14).collect::<String>().trim_matches('-').to_owned();
        let near: Vec<&String> = seats.iter().filter(|s| rest.contains(&cut(s))).collect();
        let pair = near.iter().enumerate().flat_map(|(i, a)| near[i + 1..].iter().map(move |b| (a, b)))
            .find(|(a, b)| fleetd_chat::meld::standing::room_for(a, b) == room);
        return Some(pair.map_or_else(|| format!("meeting of {rest}"), |(a, b)| format!("{a} and {b}")));
    }
    let rest = room.strip_prefix("meld-")?;
    // Each agent answers alone in a room of its own before such a meeting (fleetd-chat meld/converge.rs blind_room).
    if let Some((_, key)) = rest.strip_prefix("blind-").and_then(|r| r.split_once('-')) {
        return Some(format!("one agent's own answer for a meeting ({})", key.chars().take(6).collect::<String>()));
    }
    let about = rest.split_once('-').filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map_or(rest, |(_, about)| about);
    Some(format!("meeting on {}", about.replace('-', " ")))
}

/// A meeting room's title as it reads after "Posted in" or "Write to"; None for any other room.
fn in_a_sentence(room: &str) -> Option<String> { meeting_name(room, &[]).map(|title| with_the(&title)) }

fn with_the(title: &str) -> String { if title.starts_with("meeting ") { format!("the {title}") } else { title.to_owned() } }

/// The tab a room is listed under, by its newest word: a room only services write in is a quiet one, marked `auto`.
fn group_of(name: &str, row: &Map<String, Value>, quiet_s: f64) -> &'static str {
    let spoke = row["spoke_s"].as_i64();
    if name.starts_with("meld-") { "melds" }
    else if spoke.or(row["age_s"].as_i64()).is_some_and(|a| a as f64 > quiet_s) { "quiet" }
    else if spoke.is_none() && row["rows"].as_u64().unwrap_or(0) > 0 { "auto" }
    else if row.get("marked").is_some_and(|m| truthy(Some(m))) && row["rows"].is_null() && spoke.is_none() && row["age_s"].is_null() { "quiet" }
    else { "rooms" }
}

fn tab_of(group: &str) -> &str { if group == "auto" { "quiet" } else { group } }

#[cfg(test)]
mod group_of_tests {
    use super::*;

    #[test]
    fn a_shared_room_with_no_word_is_quiet_not_rooms() {
        let row: Map<String, Value> = json!({"room": "x", "rows": null, "marked": true, "age_s": null, "spoke_s": null}).as_object().unwrap().clone();
        assert_eq!(group_of("x", &row, 86_400.0), "quiet");
    }

    /// An empty room of our own chat (rows 0, not marked) stays where it is today.
    #[test]
    fn an_empty_room_of_our_own_chat_stays_in_rooms() {
        let row: Map<String, Value> = json!({"room": "y", "rows": 0, "age_s": null, "spoke_s": null}).as_object().unwrap().clone();
        assert_eq!(group_of("y", &row, 86_400.0), "rooms");
    }

    /// A joined room that HAS a word stands among the live rooms, marked or not: `marked` says the room came from a
    /// joined project, not that it is empty. `rows` null alone would drop it out of Rooms (shared_joined_17164).
    #[test]
    fn a_joined_room_with_a_word_stays_among_the_rooms() {
        let row: Map<String, Value> = json!({"room": "z", "rows": null, "marked": true, "age_s": 60, "spoke_s": 60}).as_object().unwrap().clone();
        assert_eq!(group_of("z", &row, 86_400.0), "rooms");
    }
}

/// Single `read_dir` pass over `chat_dir` collecting the rooms `whose` has a mark in, and those flagged `.owner-unread`.
fn chat_dir_flags(store: &ChatStore, whose: &Viewer) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut marked, mut unread) = (BTreeSet::new(), BTreeSet::new());
    let Ok(entries) = std::fs::read_dir(&store.chat_dir) else { return (marked, unread); };
    let suffix = ownerread::suffix(whose);
    for name in entries.filter_map(|e| e.ok()?.file_name().into_string().ok()) {
        if let Some(stem) = name.strip_suffix(suffix.as_str()) { marked.insert(stem.to_owned()); }
        else if let Some(stem) = name.strip_suffix(".owner-unread").filter(|_| whose.is_owner()) { unread.insert(stem.to_owned()); }
    }
    (marked, unread)
}

/// One room's held summary: the file stamp its read proved and the parsed rows. Recency and the byte
/// count are the shared memory's ([`ByteCache`]), not the entry's.
struct HeldRoom { stamp: crate::backing::FileStamp, summary: Arc<RoomSummary> }

/// The rooms' incremental summaries, bounded by entry count and estimated heap bytes (LRU eviction), updated O(delta)
/// on append without holding the lock across I/O.
struct RoomRows { max_bytes: usize, held: Mutex<ByteCache<String, HeldRoom>> }

impl Default for RoomRows {
    fn default() -> Self { Self::new(DEFAULT_ROOM_ROWS_MAX_ENTRIES, DEFAULT_ROOM_ROWS_MAX_BYTES) }
}

impl RoomRows {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { max_bytes: max_bytes.max(1024), held: Mutex::new(ByteCache::new(max_entries.max(1), max_bytes.max(1024))) }
    }

    fn evict_room(&self, room: &str) { lock_unpoison(&self.held).remove(room); }

    /// What it holds: `(entries, max_entries, bytes_or_unknown_if_busy, max_bytes)`.
    #[cfg(test)]
    fn census(&self) -> (usize, usize, Option<u64>, u64) {
        let (entries, bytes, max_entries, max_bytes) = lock_unpoison(&self.held).census();
        (entries, max_entries, Some(bytes as u64), max_bytes as u64)
    }

    /// `(summary, mtime seconds)` of `room`, from the hold when its file is unchanged, or updated incrementally on append.
    fn get(&self, store: &ChatStore, room: &str) -> (Arc<RoomSummary>, Option<f64>) {
        let path = store.room_path(room);
        let meta = match regular_meta(&path) {
            Meta::File(m) => m,
            Meta::Missing => { self.evict_room(room); return (Arc::new(RoomSummary::default()), None); }
            Meta::Unreadable => { self.evict_room(room); return (Arc::new(RoomSummary::unreadable()), None); }
        };
        let (stamp, mtime) = (
            crate::backing::FileStamp::from_meta(&meta),
            meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9,
        );
        let prev = {
            let mut st = lock_unpoison(&self.held);
            if st.peek(room).is_some_and(|entry| entry.stamp == stamp) {
                if let Some(entry) = st.get(room) {
                    return (Arc::clone(&entry.summary), Some(mtime));
                }
            }
            st.peek(room).and_then(|entry| {
                (entry.stamp.dev == stamp.dev && entry.stamp.ino == stamp.ino).then(|| Arc::clone(&entry.summary))
            })
        };
        let next = prev
            .as_deref()
            .and_then(|p| scan_incremental(&path, p, stamp.len))
            .unwrap_or_else(|| scan_full(&path));
        let approx_bytes = next.approx_bytes(room.len());
        let cacheable = !next.is_unreadable() && approx_bytes <= self.max_bytes;
        let arc = Arc::new(next);
        {
            let mut st = lock_unpoison(&self.held);
            st.remove(room);
            if cacheable {
                st.insert(room.to_string(), HeldRoom { stamp, summary: Arc::clone(&arc) }, approx_bytes);
            }
        }
        (arc, Some(mtime))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnreadSummary {
    pub unread: usize,
    pub mentions: usize,
    pub more: bool,
    pub not_read: usize,
}

impl UnreadSummary {
    /// Nav badge: the unread rows that name the owner, which reading their rooms clears. `None` when there are none.
    pub fn badge(&self) -> Option<String> { (self.mentions > 0).then(|| crate::render::capped(self.mentions)) }

    /// Every room's unread rows (`"12"`, or `"12+"` when more exist or a room did not read): exact, for `data-unread`.
    pub fn total(&self) -> String { format!("{}{}", self.unread, if self.more || self.not_read > 0 { "+" } else { "" }) }
}

/// Upper bound on rooms cached in [`UnreadCache`] (~400 KiB worst-case).
const UNREAD_CACHE_MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedRoomUnread { stamp: crate::backing::FileStamp, mark: (Option<String>, Option<u64>), unread: usize, mentions: usize, more: bool }

/// Bounded per-room stamp-keyed cache for [`ChatPage::unread_summary`].
#[derive(Default)]
pub(crate) struct UnreadCache {
    cap: usize,
    by: Eyes,
    rooms: HashMap<String, CachedRoomUnread>,
    /// Settled `chat_dir` stamp paired with `marked_slugs` so `unread_held` only checks rooms
    /// with an existing or newly created `.owner-read` file instead of stat'ing all ~600 rooms per draw.
    dir_stamp: Option<crate::backing::FileStamp>,
    marked_slugs: BTreeSet<String>,
    /// What the last whole walk counted beside `rooms` (rooms that did not read, rooms past the hold); `None` before the first.
    rest: Option<UnreadSummary>,
    /// A walk is on its way beside a draw: one at a time. `walked` rings when it ends.
    pub(crate) filling: bool,
    pub(crate) walked: Arc<std::sync::Condvar>,
}

impl UnreadCache {
    fn count(&self) -> Option<UnreadSummary> {
        let mut out = self.rest.clone()?;
        for h in self.rooms.values() { out.unread += h.unread; out.mentions += h.mentions; out.more |= h.more; }
        Some(out)
    }
}

/// Where the read mark of `whose` in `room` stands.
fn mark_of(store: &ChatStore, room: &str, whose: &Viewer) -> (Option<String>, Option<u64>) {
    read_mark(store, room, whose).map_or((None, None), |st| (nonempty_str(&st, "rid").map(str::to_owned), st.get("n").and_then(Value::as_u64)))
}

/// The Chat page over duty 9's store.
pub struct ChatPage {
    pub(crate) store: ChatStore,
    /// The rooms shared with other Fleets; unset while there are none.
    shared: OnceLock<Arc<shared::Rooms>>,
    settings: ChatSettings,
    rows: Arc<RoomRows>,
    /// The CHAT tile as last read, for a draw that does not wait out a new reading.
    tile: crate::cache::Kept<Value>,
    briefing: OnceLock<Arc<dyn Fn() -> crate::voice_front::LiveBriefing + Send + Sync>>,
    pub(crate) voice_front: Arc<crate::voice_front::VoiceFront>,
    pub voice_front_wait_s: Arc<Mutex<Option<f64>>>,
    /// Disambiguates voice turn captures written inside the same clock tick.
    voice_turn_seq: AtomicU64,
    voice_stt_first_failed: Mutex<Option<Instant>>,
    /// The end of the record of his words, and what [`ChatPage::wrote_last`] took from it, until he says more.
    wrote: Mutex<Option<WroteHeld>>,
}

type WroteHeld = (Arc<[u8]>, Arc<Vec<Wrote>>);

/// To whom and when one message of the record of his words went, its first words, and where they stand in the transcript of
/// the agent he typed them to.
#[derive(Clone)]
pub(crate) struct Wrote { speaker: Option<String>, room: Option<String>, seat: Option<String>, session: Option<String>, pub(crate) at: String, text: String, pub(crate) place: Option<(String, u64)> }

pub enum VoiceTts {
    Audio { status: u16, content_type: String, body: Vec<u8> },
    Json(u16, Value),
}

#[derive(Clone, Debug, Default)]
pub struct VoiceTurnMeta {
    /// From the first byte of the recording to its last, on its way up.
    pub body_ms: u64,
    pub preroll_ms: u64,
    pub speech_ms: u64,
    pub silence_ms: u64,
    pub end_reason: String,
    pub page: String,
    /// The room's agent (and project) names, each once, at most 32, plain characters only: sent
    /// as a `names` form field so a reader that knows names (Peel/Merge) hears them right. A
    /// reader that does not know the field ignores it and answers as before.
    pub names: Vec<String>,
}

impl ChatPage {
    pub(crate) fn unread_summary(&self, by: &Eyes, cap: usize, cache: &Mutex<UnreadCache>) -> UnreadSummary {
        let pre_dir_stamp = crate::backing::settled_dir_stamp(&self.store.chat_dir);
        let (marked_slugs, _) = chat_dir_flags(&self.store, &by.whose);
        let dir_stamp = pre_dir_stamp.filter(|pre| crate::backing::settled_dir_stamp(&self.store.chat_dir).as_ref() == Some(pre));
        let mut out = UnreadSummary::default();
        let mut targets = Vec::new();
        // Asked here, beside the draws; a file of the same name as a shared room is no room of his.
        let mut shared: BTreeSet<String> = self.shared_for(&by.whose).map(|rooms| rooms.listed(&by.names)).into_iter().flat_map(|(rows, unread)| { out.not_read += unread; rows }).filter_map(|r| r["room"].as_str().map(str::to_owned)).collect();
        if let Some(rooms) = self.shared.get() { shared.extend(rooms.configured()); }
        for dms in [false, true] {
            let (listed, skipped) = partial_rooms(&self.store, dms);
            out.not_read += skipped;
            for room in listed.into_iter().filter(|room| !shared.contains(room) && by.sees(room)) {
                let meta = match regular_meta(&self.store.room_path(&room)) {
                    Meta::File(m) => m,
                    Meta::Missing => continue,
                    Meta::Unreadable => { out.not_read += 1; continue; }
                };
                let mark = if marked_slugs.contains(&slug(&room)) { mark_of(&self.store, &room, &by.whose) } else { (None, None) };
                targets.push((room, crate::backing::FileStamp::from_meta(&meta), mark));
            }
        }
        let mut misses = Vec::new();
        {
            let st = lock_unpoison(cache);
            let valid = st.cap == cap && st.by == *by;
            for (room, stamp, mark) in &targets {
                if !valid || !st.rooms.get(room).is_some_and(|h| h.stamp == *stamp && h.mark == *mark) {
                    misses.push((room.clone(), *stamp, mark.clone()));
                }
            }
        }
        let mut computed = Vec::with_capacity(misses.len());
        for (room, stamp, mark) in misses {
            let (src, _) = self.rows_of(by, &room);
            match unread_from_summary(&self.store, &room, &src, cap, by) {
                Some(got) => computed.push((room, Some(CachedRoomUnread { stamp, mark, unread: got.unread, mentions: got.mentions, more: got.more > 0 }))),
                None => { out.not_read += 1; computed.push((room, None)); }
            }
        }
        let live: BTreeSet<&str> = targets.iter().map(|(r, _, _)| r.as_str()).collect();
        let mut st = lock_unpoison(cache);
        if st.cap != cap || st.by != *by { st.rooms.clear(); st.cap = cap; st.by = by.clone(); }
        st.rooms.retain(|k, _| live.contains(k.as_str()));
        for (room, entry) in computed {
            match entry {
                Some(e) if st.rooms.contains_key(&room) || st.rooms.len() < UNREAD_CACHE_MAX_ENTRIES => { st.rooms.insert(room, e); }
                None => { st.rooms.remove(&room); }
                Some(e) => { out.unread += e.unread; out.mentions += e.mentions; out.more |= e.more; }
            }
        }
        st.dir_stamp = dir_stamp;
        st.marked_slugs = marked_slugs.into_iter().take(UNREAD_CACHE_MAX_ENTRIES).collect();
        st.rest = Some(out);
        st.count().unwrap_or_default()
    }

    /// The count the last walk left, at once; `None` before the first. A room whose read mark moved since (he read it) is
    /// counted again now, so it loses its count at this draw.
    pub(crate) fn unread_held(&self, cache: &Mutex<UnreadCache>) -> Option<UnreadSummary> {
        let cur_dir_stamp = crate::backing::settled_dir_stamp(&self.store.chat_dir);
        let fast = {
            let st = lock_unpoison(cache);
            st.rest.as_ref()?;
            if cur_dir_stamp.is_some() && st.dir_stamp == cur_dir_stamp {
                let candidates = st
                    .rooms
                    .iter()
                    .filter(|(r, h)| h.mark != (None, None) || st.marked_slugs.contains(&slug(r)))
                    .map(|(r, h)| (r.clone(), h.mark.clone()))
                    .collect::<Vec<_>>();
                Some((candidates, st.cap, st.by.clone()))
            } else {
                None
            }
        };
        let (rooms, cap, by) = match fast {
            Some(found) => found,
            None => {
                let pre = crate::backing::settled_dir_stamp(&self.store.chat_dir);
                let whose = lock_unpoison(cache).by.whose.clone();
                let (fresh_marked, _) = chat_dir_flags(&self.store, &whose);
                let post = pre.filter(|p| crate::backing::settled_dir_stamp(&self.store.chat_dir).as_ref() == Some(p));
                let mut st = lock_unpoison(cache);
                st.rest.as_ref()?;
                let candidates = st
                    .rooms
                    .iter()
                    .filter(|(r, h)| h.mark != (None, None) || fresh_marked.contains(&slug(r)))
                    .map(|(r, h)| (r.clone(), h.mark.clone()))
                    .collect::<Vec<_>>();
                st.dir_stamp = post;
                st.marked_slugs = fresh_marked.into_iter().take(UNREAD_CACHE_MAX_ENTRIES).collect();
                (candidates, st.cap, st.by.clone())
            }
        };
        for (room, was) in rooms {
            let mark = mark_of(&self.store, &room, &by.whose);
            if mark == was { continue; }
            let fresh = match regular_meta(&self.store.room_path(&room)) {
                Meta::File(m) => {
                    let (src, _) = self.rows_of(&by, &room);
                    unread_from_summary(&self.store, &room, &src, cap, &by).map(|got| CachedRoomUnread {
                        stamp: crate::backing::FileStamp::from_meta(&m), mark, unread: got.unread, mentions: got.mentions, more: got.more > 0,
                    })
                }
                _ => None,
            };
            let mut st = lock_unpoison(cache);
            match fresh {
                Some(e) => { st.rooms.insert(room, e); }
                None => { st.rooms.remove(&room); }
            }
        }
        let mut sum = lock_unpoison(cache).count()?;
        if let Some(rooms) = self.shared.get() {
            let there = rooms.counted();
            sum = UnreadSummary { unread: sum.unread + there.unread, mentions: sum.mentions + there.mentions, more: sum.more || there.more, ..sum };
        }
        Some(sum)
    }
    /// Over the chat store at \`chat_dir\`, whose global dir (keys, settings) is \`state_root\`, as duty 9 binds it.
    pub fn new(chat_dir: &Path, state_root: &Path) -> Self {
        Self::with_settings_root(chat_dir, state_root, state_root)
    }

    /// Over the chat store at \`chat_dir\` / \`state_root\`, reading chat settings (including \`chat.owner_names\`) from
    /// \`settings_root\` so a front with a separate global settings dir never falls back to the login user.
    pub fn with_settings_root(chat_dir: &Path, state_root: &Path, settings_root: &Path) -> Self {
        let voice_front_wait_s = Arc::new(Mutex::new(None));
        Self {
            store: ChatStore::new(chat_dir, state_root).with_settings_root(settings_root),
            shared: OnceLock::new(),
            settings: ChatSettings::new(settings_root),
            rows: Arc::default(),
            tile: crate::cache::Kept::default(),
            briefing: OnceLock::new(),
            voice_front: Arc::new(crate::voice_front::VoiceFront::new(
                chat_dir.to_path_buf(),
                state_root.to_path_buf(),
                settings_root.to_path_buf(),
                Arc::clone(&voice_front_wait_s),
            )),
            voice_front_wait_s,
            voice_turn_seq: AtomicU64::new(0),
            voice_stt_first_failed: Mutex::new(None),
            wrote: Mutex::new(None),
        }
    }

    pub fn chat_dir(&self) -> &Path { &self.store.chat_dir }

    pub fn activity_doc(&self) -> Result<Value, String> {
        let cache = fleetd_chat::activity::cache_path(&self.store.chat_dir);
        fleetd_chat::activity::refresh(&self.store.chat_dir, &self.store.settings(), &cache)
    }

    /// Bind the live operational briefing reader (stack, land-flow, capacity load, open directives,
    /// top P0 tasks) for the fast voice front.
    pub fn bind_briefing(&self, reader: Arc<dyn Fn() -> crate::voice_front::LiveBriefing + Send + Sync>) {
        crate::bound_once(&self.briefing, reader, "the voice briefing");
    }

    pub(crate) fn chat_store(&self) -> &ChatStore {
        &self.store
    }

    /// Bind in-process console readers (all-projects tasks, transcript statuses) for voice look-ups.
    pub fn bind_voice_lookups(&self, lookups: crate::voice_lookups::VoiceLookups) {
        self.voice_front.bind_lookups(lookups);
    }

    /// Build a bounded live status digest from `loop.md` NOW and cached room summaries.
    fn voice_front_digest(&self, cfg: &crate::voice_front::FrontConfig) -> crate::voice_front::LiveDigest {
        let loop_now = crate::voice_front::extract_loop_now(Path::new(&cfg.loop_md));
        let (roster, _) = fleetd_chat::roster::roster_checked(&self.store);
        let (listed, _) = partial_rooms(&self.store, false);
        let mut ordered_rooms: Vec<String> = Vec::with_capacity(12);
        let preferred = slug(&cfg.room);
        if !preferred.is_empty() && listed.iter().any(|r| r == &preferred) {
            ordered_rooms.push(preferred.clone());
        }
        for name in listed {
            if ordered_rooms.len() >= 12 {
                break;
            }
            if name != preferred {
                ordered_rooms.push(name);
            }
        }
        let mut room_tails: Vec<(String, Vec<Row>)> = Vec::new();
        for name in ordered_rooms {
            let (src, _) = self.rows.get(&self.store, &name);
            if src.is_unreadable() {
                continue;
            }
            let total = src.total();
            let start = total.saturating_sub(20);
            if let Some(window) = read_row_range(&self.store, &name, &src, start) {
                room_tails.push((name, (*window).clone()));
            }
        }
        let lead_headlines = crate::voice_front::extract_lead_headlines(&room_tails, &cfg.lead, 3);
        let mut briefing = self
            .briefing
            .get()
            .map(|read| read())
            .unwrap_or_default();
        if briefing.project_headlines.is_empty() {
            briefing.project_headlines = crate::said::headlines(&self.store);
        }
        let routing_table = crate::voice_front::build_routing_table(&self.store, cfg, &roster);
        crate::voice_front::LiveDigest {
            loop_now,
            lead_headlines,
            briefing,
            routing_table,
            ask_id: String::new(),
            heard: None,
            call: Default::default(),
            via: TurnSource::Page,
            made_ms: crate::voice_call::now_epoch_ms(),
        }
    }

    /// Configure the entry and byte caps on the room-summary hold.
    pub fn with_room_rows_cap(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.rows = Arc::new(RoomRows::new(max_entries, max_bytes));
        self
    }

    /// What the room summaries hold: `(entries, max_entries, bytes, max_bytes)`.
    #[cfg(test)]
    fn room_rows_census(&self) -> (usize, usize, Option<u64>, u64) {
        self.rows.census()
    }

    /// A room as `by` has it, and when its log last changed.
    fn rows_of(&self, by: &Eyes, room: &str) -> (Arc<RoomSummary>, Option<f64>) {
        let (src, mtime) = self.rows.get(&self.store, room);
        (src.heard_by(&self.store, room, by), mtime)
    }

    fn owner_names(&self) -> Vec<String> {
        fleetd_chat::needs_act::owner_names(&self.settings)
    }

    /// By whose eyes `who` reads here: the owner is called by his names, another person by the one his words stand under, and he
    /// sees what was opened to him and nothing else.
    pub fn eyes(&self, who: &Person) -> Eyes {
        if Viewer::of(who).is_owner() { Eyes::owner(self.owner_names()) } else { self.eyes_of_person(who) }
    }

    /// [`Self::eyes`] of who sent a press; None is the hub's own address, or a window the owner approved.
    fn eyes_of(&self, from: Option<&Sender>) -> Eyes {
        from.map_or_else(|| Eyes::owner(self.owner_names()), |from| self.eyes(&from.who))
    }

    /// The rooms shared with other Fleets, for whom they are open: the owner, who joined them under his own name.
    fn shared_for(&self, whose: &Viewer) -> Option<&Arc<shared::Rooms>> { self.shared.get().filter(|_| whose.is_owner()) }

    /// Whether a message he writes to this agent is read, by the rule [`Self::dm_with`] refuses one: it is on the roster and
    /// not set aside. A roster that does not read proves nothing against it.
    pub(crate) fn reads(&self, seat: &str) -> bool {
        fleetd_chat::roster::on_roster(&self.store, seat) != Some(false)
            && crate::owner_writes_b2::set_aside_word(self.store.fleet_global(), &self.store.global_dir, seat).is_none()
    }

    /// Whether chat's own list, read, holds no agent of this name: one added and not yet heard from.
    pub(crate) fn unheard(&self, seat: &str) -> bool {
        let (rows, failed) = fleetd_chat::roster::roster_checked_shared(&self.store);
        !failed && fleetd_chat::roster::canonical_keys(seat, &rows).is_empty()
    }

    pub(crate) fn owner_name(&self) -> String {
        if let Some(n) = self.settings.words("chat.owner_names").iter().map(|n| n.trim()).find(|n| !n.is_empty()) {
            return n.to_string();
        }
        ["LOGNAME", "USER", "LNAME", "USERNAME"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "owner".into())
    }

    /// Every room (or private lane) with its age, the newest word of a person or an agent first; a room where only services
    /// write comes after, by its file's age.
    fn listed(&self, dms: bool, unread_slugs: &BTreeSet<String>, arg: &str, by: &Eyes) -> Listing {
        let (mut names, mut not_indexed) = partial_rooms(&self.store, dms);
        names.retain(|name| by.sees(name));
        let now = now_s();
        let (mut rows, mut owner_unread, mut rows_total): (Vec<Listed>, usize, usize) = (Vec::with_capacity(names.len()), 0, 0);
        let mut arg_exists = false;
        if !dms {
            let (shared, unread) = self.shared_listed(by);
            not_indexed += unread;
            rows.extend(shared.into_iter().map(|row| (row, None)));
        }
        arg_exists |= rows.iter().any(|(r, _)| r["room"] == arg);
        let mut shared: BTreeSet<String> = rows.iter().filter_map(|(r, _)| r["room"].as_str().map(str::to_owned)).collect();
        if let Some(rooms) = self.shared.get().filter(|_| !dms) { shared.extend(rooms.configured()); }
        for name in names.iter().filter(|name| !shared.contains(*name)) {
            // Membership comes from partial_rooms, before we hide rooms nobody wrote in.
            arg_exists |= name == arg;
            let (src, mtime) = self.rows_of(by, name);
            let (readable, friend) = (!src.is_unreadable(), by.since(name).is_some());
            let named = by.open.as_ref().is_some_and(|open| open.get(name).is_some_and(|open| open.named));
            let total = readable.then(|| src.total());
            let flag = unread_slugs.contains(&slug(name));
            owner_unread += usize::from(flag);
            not_indexed += usize::from(total.is_none());
            rows_total += total.unwrap_or(0);
            // A room without a single message — no row a person or an agent wrote — is not listed, but for whom it is named.
            if readable && src.spoken.is_none() && !named { continue; }
            // Nor when it changed last, where nothing in it is his to read.
            let mtime = mtime.filter(|_| !friend || src.last_row.is_some());
            let spoke = src.spoken.as_ref().and_then(|r| fleetd_infra::time::parse_ts_epoch(r.get("ts")?.as_str()?));
            let age = |at: f64| (now - at).max(0.0) as i64;
            let row = json_map(json!({
                "room": name, "rows": total, "owner_unread": flag,
                "age_s": mtime.map(age), "spoke_s": spoke.map(age),
            }));
            rows.push((row, readable.then_some(src)));
        }
        // His project's own room stands there before anybody made it; the first word does.
        for (room, _) in by.open.iter().flatten().filter(|(room, open)| !dms && open.named && !open.kept && !names.contains(room)) {
            arg_exists |= room == arg;
            rows.push((json_map(json!({"room": room, "rows": 0, "owner_unread": false, "age_s": null, "spoke_s": null})), None));
        }
        // An agent he may talk to stands there before their first word.
        for agent in by.open.iter().flat_map(|open| open.keys()).filter(|agent| dms && agent.starts_with(DM_PREFIX)) {
            let lane = by.whose.lane(agent);
            if !rows.iter().any(|(r, _)| r["room"] == lane) { rows.push((json_map(json!({"room": lane, "rows": 0, "owner_unread": false, "age_s": null, "spoke_s": null})), None)); }
        }
        rows.sort_by_key(|(r, _)| {
            let spoke = r["spoke_s"].as_i64();
            (spoke.is_none(), spoke.or(r["age_s"].as_i64()).unwrap_or(i64::MAX))
        });
        Listing { rows, not_indexed, owner_unread, rows_total, arg_exists }
    }

    /// [`Self::read_as`] by the owner's eyes.
    pub fn read(&self, arg: &str, query: &Map<String, Value>, cs: &ConsoleSettings) -> (u16, Value) {
        self.read_as(&Eyes::owner(self.owner_names()), arg, query, cs)
    }

    /// Where an address of this page leads for `by`; None where it names what is somebody else's.
    pub fn place(&self, by: &Eyes, arg: &str) -> Option<String> { by.place(&roomname::key(&self.settings, arg)) }

    /// One view: the room list (or the DM lanes), and for `arg` that room's newest rows. -> (status, data).
    pub fn read_as(&self, by: &Eyes, arg: &str, query: &Map<String, Value>, cs: &ConsoleSettings) -> (u16, Value) {
        // What is somebody else's reads as what is not there, by the address he asked for.
        let Some(arg) = self.place(by, arg) else {
            let (_, mut data) = self.read_as(by, "", query, cs);
            data["missing"] = json!(arg);
            if self.shared.get().is_some_and(|rooms| rooms.any()) { data["let_in"] = json!(false); }
            return (404, data);
        };
        let (arg, names_of) = (arg.as_str(), self.settings.snapshot());
        // What he reads for a room that has a name of its own (`chat.room_names`).
        let given = |room: &str| Some(roomname::shown(&names_of, room)).filter(|n| n != room);
        let q = |k: &str| query.get(k).and_then(Value::as_str).unwrap_or("");
        // The list and the open room are two questions: a tab changes the list and leaves the room.
        let mut asked = if q("dms") == "1" { Some("agents") } else { (!q("tab").is_empty()).then(|| crate::look::tab_on(&TABS, query)) };
        let arg_dm = arg.starts_with(DM_PREFIX);
        // Read before the rows, so a row that lands meanwhile leaves this answer behind the room, never ahead of it.
        let gen = self.generation(arg);
        let (names, cap, quiet_s) = (&by.names, cs.chat_unread_cap, cs.chat_quiet_days * 86_400.0);
        let (marked_slugs, unread_slugs) = chat_dir_flags(&self.store, &by.whose);
        let (rooms, lanes) = (self.listed(false, &unread_slugs, arg, by), self.listed(true, &unread_slugs, arg, by));
        // His own bare address opens on his agents (crate::http sets `his` for a reader who is signed in).
        let his = q("his") == "1";
        if his && asked.is_none() && arg.is_empty() && q("q").is_empty() && q("unread").is_empty() && !lanes.rows.is_empty() { asked = Some("agents"); }
        let dms = asked.map_or(arg_dm, |tab| tab == "agents");
        let lane_news: HashMap<String, (usize, bool)> = lanes.rows.iter()
            .filter_map(|(r, src)| { let lane = r["room"].as_str()?; Some((lane.to_owned(), lane_new(&self.store, lane, src.as_deref()?, cap, by, lane_seen_at(&self.store, lane))?)) })
            .collect();
        let group = |r: &Map<String, Value>| if dms { "agents" } else { group_of(r["room"].as_str().unwrap_or(""), r, quiet_s) };
        let mut tabs: BTreeMap<&str, usize> = TABS.iter().map(|(key, _)| (*key, 0)).collect();
        for (r, _) in &rooms.rows { *tabs.entry(tab_of(group_of(r["room"].as_str().unwrap_or(""), r, quiet_s))).or_default() += 1; }
        tabs.insert("agents", lanes.rows.len());
        let lanes_new = lane_news.values().filter(|(n, _)| *n > 0).count();
        let namespace = if arg_dm { &lanes } else { &rooms };
        // The voice front's lane is there before its first row: a fresh install's first call draws it. So is the lane an agent
        // here keeps with a person.
        let arg_exists = !arg.is_empty() && (namespace.arg_exists || arg_dm && self.front_seat().is_some_and(|front| fleetd_chat::store::dm_room(&front) == arg)
            || is_person_lane(arg) && fleetd_chat::roster::roster_checked_shared(&self.store).0.keys().any(|seat| is_lane_of(arg, seat)));
        let arg_row = namespace.rows.iter().find(|(r, _)| r["room"] == arg);
        let tab = asked.unwrap_or_else(|| match arg_row {
            _ if arg_dm => "agents",
            Some((r, _)) => tab_of(group_of(arg, r, quiet_s)),
            // With no live room the bare address opens on the quiet ones, never on an empty list.
            None if tabs[TABS[0].0] == 0 && tabs["quiet"] > 0 => "quiet",
            None => TABS[0].0,
        });
        let Listing { rows, not_indexed, owner_unread, rows_total, .. } = if dms { lanes } else { rooms };
        let count_listed = rows.len();
        // Where a reader who has no last room yet begins: the room that spoke last, which is never a meld or the alerts.
        let alerts = "alerts";
        let first = rows.iter().filter(|(r, _)| !r["spoke_s"].is_null()).filter_map(|(r, _)| r["room"].as_str())
            .find(|n| *n != alerts && !n.starts_with("meld-")).map(str::to_owned);
        let needle = q("q").to_lowercase();
        let mut shown: Vec<Listed> = rows.into_iter()
            .filter(|(r, _)| { let room = r["room"].as_str().unwrap_or(""); needle.is_empty() || room.to_lowercase().contains(&needle) || given(room).is_some_and(|n| n.contains(&needle)) || r.get("title").and_then(Value::as_str).is_some_and(|t| t.to_lowercase().contains(&needle)) })
            .collect();
        let unread_only = q("unread") == "1";
        let fill_for_you = |list: &mut [Listed]| {
            for (row, src) in list {
                // A shared room brought its own.
                if row.contains_key("for_you") { continue; }
                let name = row["room"].as_str().unwrap_or("");
                let total = row["rows"].as_u64().map(|n| n as usize);
                let marked = marked_slugs.contains(&slug(name));
                // A live room he never opened has no count to give, but it does say whether it names him.
                let fy = if marked || row["group"] == "rooms" {
                    src.as_deref().and_then(|s| unread_from_summary(&self.store, name, s, cap, by)).map_or(Value::Null, |u| u.to_value())
                } else if let Some(n) = total.filter(|&n| n > 0 && !dms) {
                    json!({"unread": n.min(cap), "mentions": 0, "more": n > cap, "answers": []})
                } else { Value::Null };
                let new = lane_news.get(name).map(|(n, more)| json!({"unread": n, "more": more}));
                row.insert("for_you".into(), fy);
                row.insert("marked".into(), json!(marked));
                if let Some(new) = new { row.insert("lane_new".into(), new); }
            }
        };
        // Each tab is cut by itself, so forty newer melds never push a live room off the list.
        let seats: Vec<String> = match crate::backing::read_face_book(self.store.fleet_global(), 1 << 20) {
            crate::backing::Faces::Ready(map) => map.into_keys().collect(),
            _ => Vec::new(),
        };
        for (r, _) in &mut shown {
            let g = group(r);
            r.insert("group".into(), json!(g));
            let room = r["room"].as_str().unwrap_or("");
            if let Some(said) = given(room).or_else(|| meeting_name(room, &seats)) { r.insert("shown".into(), json!(said)); }
        }
        let truncate = |list: &mut Vec<Listed>| {
            // His agents are put in order first and cut after (his_agents).
            if q("all") == "1" || (his && dms) { return; }
            let mut kept: HashMap<String, usize> = HashMap::new();
            list.retain(|(r, _)| {
                let n = kept.entry(tab_of(r["group"].as_str().unwrap_or("")).to_owned()).or_default();
                *n += 1;
                *n <= cs.chat_rooms_shown
            });
        };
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
        // task/357: how many chats of each tab have something new, so the page can offer one press for the tab he has open.
        let mut tabs_new: BTreeMap<String, usize> = TABS.iter().map(|(key, _)| ((*key).to_owned(), 0)).collect();
        for (r, _) in &shown {
            let unread = |v: &Value| v.as_object().and_then(|o| o.get("unread")).and_then(Value::as_u64).unwrap_or(0);
            let fresh = unread(r.get("for_you").unwrap_or(&Value::Null)) > 0 || unread(r.get("lane_new").unwrap_or(&Value::Null)) > 0;
            if fresh { *tabs_new.entry(tab_of(r["group"].as_str().unwrap_or("")).to_owned()).or_default() += 1; }
        }
        tabs_new.insert("agents".to_owned(), lanes_new);
        let verifier = (!shown.is_empty() || arg_exists).then(|| Verifier::new(&self.store).in_utc().for_owner(by.whose.is_owner().then_some(fleetd_chat::render::OwnerAt::Page)));
        if let Some(v) = verifier.as_ref() {
            let line = |room: &str, r: &Option<Row>| r.as_ref().and_then(|r| if by.whose.is_owner() { Some(r.clone()) } else { visitor::as_read(r, room, by) })
                .map_or(Value::Null, |r| json!(fleetd_chat::render::fmt(&r, v, None, None)));
            for (row, src) in &mut shown {
                let Some(s) = src.as_deref() else { row.insert("last".into(), Value::Null); continue };
                let room = row["room"].as_str().unwrap_or("").to_owned();
                row.insert("last".into(), line(&room, &s.last_row));
                row.insert("spoke".into(), line(&room, &s.spoken));
            }
        }
        let mut data = json_map(json!({
            "count": count_listed, "matched": matched, "rows_total": rows_total,
            "unread_only": unread_only, "owner_unread": owner_unread, "not_indexed": not_indexed,
            "rooms": shown.iter().map(|(r, _)| Value::Object(r.clone())).collect::<Vec<_>>(),
            "q": q("q"), "owner_names": names, "room": Value::Null, "dms": dms, "first": first, "quiet_s": quiet_s,
            "tab": tab, "tabs": tabs, "tabs_new": tabs_new, "lanes_new": lanes_new, "all": q("all") == "1",
        }));
        if arg.is_empty() { return (200, Value::Object(data)); }
        let count = bounded(q("last"), cs.chat_rows_shown);
        let thread = Some(q("thread")).filter(|t| !t.is_empty());
        if let Some((rooms, found)) = self.shared_at(by, arg) {
            let reader = self.reader(by);
            match found {
                shared::SharedRoom::Open(p, r) => {
                    let Some(reader) = reader else { return (404, Value::Object(data)) };
                    let mut room = rooms.opened(&(p, r), &reader, count, (q("full") == "1", q("tome") == "1"), thread);
                    let status = if truthy(room.get("not_read")) { 503 } else { 200 };
                    room["gen"] = json!(gen);
                    data.insert("room".into(), room);
                    return (status, Value::Object(data));
                }
                shared::SharedRoom::NotRead(project) => {
                    let mut room = rooms.unopened(&project, arg, names, count, (q("full") == "1", q("tome") == "1"), thread);
                    room["gen"] = json!(gen);
                    data.insert("room".into(), room);
                    return (503, Value::Object(data));
                }
                shared::SharedRoom::Refused => {
                    data.insert("missing".into(), json!(arg));
                    data.insert("let_in".into(), json!(false));
                    return (404, Value::Object(data));
                }
                shared::SharedRoom::Ordinary => {}
            }
        }
        if !arg_exists {
            data.insert("missing".into(), json!(arg));
            if self.shared.get().is_some_and(|rooms| rooms.any()) { data.insert("let_in".into(), json!(false)); }
            return (404, Value::Object(data));
        }
        let (src, _) = self.rows_of(by, arg);
        let v = verifier.as_ref().expect("verifier built when arg_exists");
        let mut room = self.room_view(arg, &src, count, q("full") == "1", q("tome") == "1", marked_slugs.contains(&slug(arg)), arg_dm, by, cs, v);
        room["gen"] = json!(gen);
        if let Some(said) = given(arg).or_else(|| meeting_name(arg, &seats)) { room["shown"] = json!(said); }
        data.insert("room".into(), room);
        (200, Value::Object(data))
    }

    /// His list of private lanes, in the order he looks for them: the agents he wrote to last, then the leads of the
    /// projects, then the other agents, each group by its newest word; then what agents sent him; then the lanes no agent
    /// here owns and he never wrote in, which are parts of fleet and agents that left. `agents` is every one here.
    pub(crate) fn his_agents(&self, facts: &mut Map<String, Value>, agents: &[Agent], global: &Path, shown: usize, by: &Eyes) {
        let whole = facts.get("all") == Some(&Value::Bool(true));
        let Some(rooms) = facts.get_mut("rooms").and_then(Value::as_array_mut) else { return };
        let me: Vec<String> = if by.whose.is_owner() { by.names.iter().map(|n| dm_room(n)).collect() } else { Vec::new() };
        let by_lane: HashMap<String, &str> = agents.iter().map(|a| (by.whose.lane(&dm_room(&a.seat)).to_lowercase(), a.seat.as_str())).collect();
        let projects: BTreeSet<&str> = agents.iter().filter_map(|a| a.project.as_deref()).collect();
        let leads = crate::projects::leads(global, &projects);
        // The record of the owner's words orders his agents and nobody else's.
        let wrote = if by.whose.is_owner() { self.wrote_last(agents) } else { HashMap::new() };
        let faces = match crate::backing::read_face_book(self.store.fleet_global(), 1 << 20) { crate::backing::Faces::Ready(map) => Some(map), _ => None };
        for room in rooms.iter_mut() {
            let lane = room["room"].as_str().unwrap_or("").to_lowercase();
            if me.iter().any(|m| m.eq_ignore_ascii_case(&lane)) { room["shown"] = json!("What agents sent you"); }
            else if let Some(seat) = by_lane.get(&lane) {
                room["seat"] = json!(seat);
                if let Some(face) = faces.as_ref().and_then(|f| f.get(*seat)) { room["face"] = json!(face); }
            }
            else if !wrote.contains_key(&lane) { room["part"] = json!(true); }
        }
        rooms.sort_by_cached_key(|room| {
            let at = wrote.get(&room["room"].as_str().unwrap_or("").to_lowercase());
            let rank = match room["seat"].as_str() {
                _ if at.is_some() => 0,
                Some(seat) => if leads.contains(seat) { 1 } else { 2 },
                None => if truthy(room.get("part")) { 4 } else { 3 },
            };
            (rank, std::cmp::Reverse(at.map(|w| w.at.clone())))
        });
        if !whole { rooms.truncate(shown); }
        let first = rooms.first().map_or(Value::Null, |r| r["room"].clone());
        facts.insert("first".into(), first);
    }

    /// The first `n` of his agents in that order, those without a lane too, and whether each has one. No lane is read: a
    /// group stands by its lanes' times.
    pub(crate) fn first_agents(&self, agents: &[Agent], global: &Path, n: usize) -> Vec<(String, bool)> {
        let mut lanes: Vec<_> = agents.iter().map(|a| {
            let lane = dm_room(&a.seat);
            let at = match regular_meta(&self.store.room_path(&lane)) { Meta::File(m) => m.modified().ok(), _ => None };
            (std::cmp::Reverse(at), lane)
        }).collect();
        lanes.sort();
        let mut facts = json_map(json!({"rooms": lanes.into_iter().map(|(at, lane)| json!({"room": lane, "lane": at.0.is_some()})).collect::<Vec<_>>()}));
        self.his_agents(&mut facts, agents, global, n, &Eyes::owner(self.owner_names()));
        facts["rooms"].as_array().into_iter().flatten().filter_map(|r| Some((r["seat"].as_str()?.to_owned(), r["lane"] == true))).collect()
    }

    /// When he last wrote to each agent, by its lane, at its pane or in this console, and what: from the end of the record of
    /// his words. It orders a list and proves nothing.
    pub(crate) fn wrote_last(&self, agents: &[Agent]) -> HashMap<String, Wrote> {
        const TAIL: usize = 1 << 20;
        let raw = self.settings.foreign(fleetd_infra::ownerwords::RECORD_KEY);
        let record = fleetd_infra::ownerwords::record_path(self.store.fleet_global(), raw.as_ref().and_then(Value::as_str), None);
        let Ok((bytes, _)) = crate::backing::read_cached_append_tail_bytes(&record, TAIL) else { return HashMap::new() };
        let mut held = self.wrote.lock().unwrap_or_else(|p| p.into_inner());
        let rows = match held.as_ref().filter(|(of, _)| Arc::ptr_eq(of, &bytes)) {
            Some((_, rows)) => Arc::clone(rows),
            None => {
                let rows = Arc::new(bytes.split(|b| *b == b'\n').filter_map(parse_obj).filter_map(|row| {
                    let word = |k: &str| nonempty_str(&row, k).map(str::to_owned);
                    let text = crate::look_home::clipped(fleetd_infra::ownerwords::attributed(&row).ok()?.trim(), LONG_CHARS);
                    let room = row.get("place").and_then(|p| p["room"].as_str()).filter(|r| r.starts_with(DM_PREFIX)).map(str::to_owned);
                    let place = row.get("place").and_then(|p| Some((p["file"].as_str()?.to_owned(), p["offset"].as_u64()?)));
                    Some(Wrote { speaker: word("speaker"), room, seat: word("seat"), session: word("session"), at: word("at")?, text, place })
                }).collect::<Vec<_>>());
                *held = Some((bytes, Arc::clone(&rows)));
                rows
            }
        };
        drop(held);
        let of_session: HashMap<&str, &str> = agents.iter().filter_map(|a| Some((a.session.as_deref()?, a.seat.as_str()))).collect();
        let names = self.owner_names();
        let mut last: HashMap<String, Wrote> = HashMap::new();
        for row in rows.iter() {
            if row.speaker.as_ref().is_some_and(|s| !names.iter().any(|n| n.eq_ignore_ascii_case(s))) { continue; }
            let seat = || row.seat.as_deref().or_else(|| of_session.get(row.session.as_deref()?).copied()).map(dm_room);
            let Some(lane) = row.room.clone().or_else(seat) else { continue };
            if last.get(&lane.to_lowercase()).is_none_or(|kept| row.at > kept.at) { last.insert(lane.to_lowercase(), row.clone()); }
        }
        last
    }

    /// When he last wrote to this agent, at its pane (`wrote`, of [`Self::wrote_last`]) or in their lane, which is read only if it
    /// moved after `since`; 0 where he never did.
    pub(crate) fn wrote_at(&self, seat: &str, wrote: &HashMap<String, Wrote>, since: f64) -> f64 {
        let lane = dm_room(seat);
        let typed = wrote.get(&lane.to_lowercase()).and_then(|w| fleetd_infra::time::parse_ts_epoch(&w.at));
        let moved = match regular_meta(&self.store.room_path(&lane)) { Meta::File(m) => m.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).is_none_or(|at| at.as_secs_f64() > since), _ => false };
        let names = self.owner_names();
        let rows = if moved { crate::voice_lookups::recent_rows(&self.store, &lane, ORDER_ROWS) } else { Vec::new() };
        let here = rows.iter().find(|row| fleetd_chat::needs_act::owner_message_with_names(row, &names)).and_then(|row| fleetd_infra::time::parse_ts_epoch(row.get("ts")?.as_str()?));
        typed.into_iter().chain(here).fold(0.0, f64::max)
    }

    /// What he last wrote to this agent, in their lane or of [`Self::wrote_last`], while Chat holds the lane open
    /// (console.chat_quiet_days), and its answer: the newest words it wrote there since, its helpers' notes to it aside, or what
    /// it said to them in its own session (`answers`, crate::sensors::answers). Without one, when it was shown them (`shown`).
    pub(crate) fn order_to(&self, seat: &str, (wrote, answers): &(HashMap<String, Wrote>, HashMap<String, Value>), cs: &ConsoleSettings) -> Value {
        let lane = dm_room(seat);
        let (rows, names) = (crate::voice_lookups::recent_rows(&self.store, &lane, ORDER_ROWS), self.owner_names());
        let told = |row: &Row| Some((fleetd_infra::time::parse_ts_epoch(row.get("ts")?.as_str()?)?, row.get("text")?.as_str()?.to_owned()));
        let typed = wrote.get(&lane.to_lowercase()).and_then(|w| Some((fleetd_infra::time::parse_ts_epoch(&w.at)?, w.text.clone(), true)));
        let row = rows.iter().find(|row| fleetd_chat::needs_act::owner_message_with_names(row, &names));
        let mine = row.and_then(told).map(|(at, text)| (at, text, false));
        let order = typed.into_iter().chain(mine).max_by(|a, b| a.0.total_cmp(&b.0));
        let Some((at, text, from_typed)) = order.filter(|(at, _, _)| now_s() - at <= cs.chat_quiet_days * 86_400.0) else { return Value::Null };
        let said = rows.iter().find(|row| row.get("from").and_then(Value::as_str) == Some(seat) && !row.contains_key("helper")).and_then(told).filter(|(then, _)| *then > at);
        let answer = from_typed.then(|| answers.get(&lane.to_lowercase()).cloned()).flatten();
        let said = said.map(|(at, text)| json!({"at": at, "text": text})).or(answer);
        let shown = row.filter(|_| said.is_none()).and_then(|row| shown_at(&self.store, seat, row.get("id")?.as_str()?).0);
        json!({"at": at, "text": text, "said": said, "shown": shown})
    }

    /// His lane with one agent as its room draws the rows, for a page that is not Chat's: `said` is its own session's part.
    pub(crate) fn talk(&self, seat: &str, said: Value, query: &Map<String, Value>, cs: &ConsoleSettings) -> String {
        let mut data = self.read(&dm_room(seat), query, cs).1;
        if !data["room"].is_object() { data["room"] = json!({}); }
        data["exchanges"] = json!(cs.chat_exchanges);
        data["room"]["seat"] = json!(seat);
        data["room"]["said"] = said;
        let room = &data["room"];
        rows_html(room, room["total"].as_u64().unwrap_or(0), &tones(room), false, Talk::of(room, &data))
    }

    pub fn tile_summary(&self, cs: &ConsoleSettings) -> Value { tile_of(&self.store, &self.rows, self.shared.get().map(|rooms| (&**rooms, self.owner_names())), cs.chat_rooms_shown) }

    /// [`ChatPage::tile_summary`] as [`crate::cache::Kept::read`] gives it, with its age in seconds.
    pub(crate) fn tile_by(&self, cs: &ConsoleSettings, by: Option<std::time::Instant>) -> Option<(Value, u64)> {
        if by.is_none() {
            let tile = self.tile_summary(cs);
            self.tile.put(tile.clone());
            return Some((tile, 0));
        }
        let (store, rows, shown, shared) = (self.store.clone(), Arc::clone(&self.rows), cs.chat_rooms_shown, self.shared.get().map(|rooms| (Arc::clone(rooms), self.owner_names())));
        self.tile.read(0.0, by, move || tile_of(&store, &rows, shared.as_ref().map(|(rooms, names)| (&**rooms, names.clone())), shown))
    }

    /// A number that changes whenever `room`'s log does; `None` when there is no such room. One stat, so an open page can
    /// wait on it (`/chat/ROOM?stream=1`) and a held page can be told from a moved one.
    pub fn generation(&self, room: &str) -> Option<u64> {
        if room.is_empty() { return None; }
        if let Some((_, found)) = self.shared_lookup(room) {
            match found {
                shared::SharedRoom::Open(project, room_obj) => {
                    let closed = project.1.votes.iter().filter(|v| v.room_id == room_obj.id && v.status != fleetd_room::VoteStatus::Open).count() as u64;
                    return Some(project.1.head ^ closed.rotate_left(48));
                }
                shared::SharedRoom::NotRead(_) | shared::SharedRoom::Refused => return None,
                shared::SharedRoom::Ordinary => {}
            }
        }
        match regular_meta(&self.store.room_path(room)) {
            Meta::File(m) => {
                let s = crate::backing::FileStamp::from_meta(&m);
                Some(s.len.rotate_left(40) ^ s.ino ^ (s.mtime as u64) ^ (s.mtime_nsec as u64) ^ (s.ctime as u64))
            }
            _ => None,
        }
    }

    /// Whether the room a held page shows has moved since the page was read.
    pub fn moved(&self, facts: &Map<String, Value>, room: &str) -> bool {
        facts.get("room").is_some_and(|r| r.is_object() && r["gen"] != json!(self.generation(room)))
    }

    #[allow(clippy::too_many_arguments)]
    fn room_view(
        &self,
        name: &str,
        src: &RoomSummary,
        count: usize,
        full: bool,
        tome: bool,
        marked: bool,
        dm: bool,
        by: &Eyes,
        cs: &ConsoleSettings,
        v: &Verifier<'_>,
    ) -> Value {
        let total = src.total();
        let start = total.saturating_sub(count);
        let (not_read, window_owned) = match read_row_range(&self.store, name, src, start) {
            Some(rows) => (false, rows),
            None => (true, Arc::new(Vec::new())),
        };
        let guest = !by.whose.is_owner();
        // Of each row its place in the room, whether it is the reader's own, and whether his console vouches for who wrote it.
        let mut said: Vec<(usize, bool, bool)> = window_owned.iter().enumerate().map(|(i, row)| { let mine = by.wrote(row); (i, mine, mine || guest && self.by_a_person(row)) }).collect();
        let window_owned = if guest {
            let mut rows = Vec::with_capacity(said.len());
            said.retain(|(i, ..)| visitor::as_read(&window_owned[*i], name, by).map(|row| rows.push(row)).is_some());
            Arc::new(rows)
        } else { window_owned };
        let window: Vec<&Row> = window_owned.iter().collect();
        let mark = marked.then(|| cursor_from_summary(&self.store, name, src, &by.whose));
        let new_earlier = mark.map_or(0, |m| start.saturating_sub(m));
        let val_s = |r: &Row, k: &str| r.get(k).map_or_else(|| "null".to_owned(), ToString::to_string);
        let key = |r: &Row, ts: &str, from: &str| (val_s(r, ts), val_s(r, from));
        let shown: HashSet<_> = window.iter().filter(|r| !truthy(r.get("react"))).map(|r| key(r, "ts", "from")).collect();
        let mut on = HashMap::new();
        for r in &window {
            if !truthy(r.get("react")) { continue; }
            let target = key(r, "tts", "tfrom");
            if shown.contains(&target) {
                let emoji = r.get("react").and_then(Value::as_str).unwrap_or("").to_owned();
                let actor = r.get("from").and_then(Value::as_str).unwrap_or("?").to_owned();
                on.insert((target, actor, emoji), !truthy(r.get("un")));
            }
        }
        let mut tally: HashMap<(String, String), BTreeMap<String, u64>> = HashMap::new();
        let mut by_emoji: HashMap<(String, String), BTreeMap<String, Vec<String>>> = HashMap::new();
        for ((target, actor, emoji), state) in on {
            if state {
                *tally.entry(target.clone()).or_default().entry(emoji.clone()).or_default() += 1;
                by_emoji.entry(target).or_default().entry(emoji).or_default().push(actor);
            }
        }
        for map in by_emoji.values_mut() {
            for actors in map.values_mut() {
                actors.sort();
                actors.dedup();
            }
        }
        let (prefix, idx) = (Prefix::of(&window), Index::of(&window));
        let pairs: Vec<(usize, &Row)> = window.iter().copied().enumerate().collect();
        let (mut lines, mut ts, mut ids, mut foreign, mut reply_to, mut reacts, mut reactors) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
        let (mut quotes, mut kinds, mut cut) = (vec![], vec![], vec![]);
        let mut new_at = Value::Null;
        for run in ack_runs(&pairs) {
            let (i, row) = run[0];
            if truthy(row.get("react")) && shown.contains(&key(row, "tts", "tfrom")) { continue; }
            let (at, mine, vouched) = said[i];
            let kind = kind_of(&run, by, mine);
            if tome && kind != "you to-owner" { continue; }
            // What he said himself is not new to him.
            if new_at.is_null() && kind != "mine" && mark.is_some_and(|m| start + at >= m) { new_at = json!(lines.len()); }
            let line = row_untagged(run_line(&run, &prefix, Some(&idx), v), &run, vouched);
            let line = cut_line(&run, &prefix, Some(&idx), line, full, &self.settings, v);
            cut.push(json!(line.partial));
            lines.push(json!(line.text));
            quotes.push(idx.quote_of(row, v).map_or(Value::Null, |(who, text)| json!([who, text])));
            kinds.push(json!(kind));
            ts.push(row.get("ts").cloned().unwrap_or(Value::Null));
            let message = !truthy(row.get("react"));
            ids.push(if message { row.get("id").filter(|i| i.is_string()).cloned().unwrap_or(Value::Null) } else { Value::Null });
            // A friend who writes in this very console comes from no other fleet.
            foreign.push(match fleetd_chat::members::by_a_person(row) { Some(service) => json!(service), None => json!(!foreign_note(row).is_empty()) });
            reply_to.push(row.get("reply_to").filter(|r| r.is_string()).cloned().unwrap_or(Value::Null));
            reacts.push(if message { tally.get(&key(row, "ts", "from")).map_or(Value::Null, |t| json!(t)) } else { Value::Null });
            reactors.push(if message { by_emoji.get(&key(row, "ts", "from")).map_or(Value::Null, |m| json!(m)) } else { Value::Null });
        }
        let for_you = if dm {
            Value::Null
        } else {
            unread_from_summary(&self.store, name, src, cs.chat_unread_cap, by).map_or(Value::Null, |u| u.to_value())
        };
        // Filled on the draw from the agents' own states (http::count_presence).
        // They are agents of every project, which the owner alone may be told of.
        let presence = if dm || guest { Value::Null } else { json!({}) };
        let show_chat_faces = true;
        let faces = if show_chat_faces {
            match crate::backing::read_face_book(self.store.fleet_global(), 1 << 20) {
                crate::backing::Faces::Ready(map) if !map.is_empty() => {
                    let obj: Map<String, Value> = map.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
                    Some(Value::Object(obj))
                }
                _ => None,
            }
        } else {
            None
        };
        let mut out = json!({"name": name, "total": total, "last": count, "not_read": not_read, "lines": lines, "ts": ts, "ids": ids,
               "foreign": foreign, "reply_to": reply_to, "reacts": reacts, "reactors": reactors, "owner_names": by.names,
               "quotes": quotes, "kinds": kinds, "cut": cut, "full": full, "tome": tome,
               "new_at": new_at, "new_earlier": new_earlier, "seat": Value::Null, "dm": dm,
               "marked": marked, "for_you": for_you, "presence": presence, "guest": guest, "since": by.since(name).map(fleetd_infra::time::epoch_ts)});
        if let Some(f) = faces {
            out["faces"] = f;
        }
        out
    }

    pub fn controls(&self, data: &mut Map<String, Value>, cs: &ConsoleSettings, by: &Eyes) {
        if !by.whose.is_owner() { return self.person_controls(data, cs, by); }
        let me = self.owner_name();
        // Which device each message of his came from, for him alone: one he did not send stands out to him.
        if let Some(room) = data.get_mut("room").filter(|r| r.is_object()) {
            let ids: Vec<&str> = room["ids"].as_array().into_iter().flatten().map(|id| id.as_str().unwrap_or("")).collect();
            let from = fleetd_chat::ownerproof::sent_from(&self.settings, &ids);
            room["sent_from"] = json!(from);
        }
        let (roster, failed) = fleetd_chat::roster::roster_checked(&self.store);
        let mut names: Vec<String> = roster.keys().filter(|n| **n != me).cloned().collect();
        let vf_cfg = self.voice_front.config();
        let vf_virtual_ok = !failed
            && vf_cfg.enabled()
            && fleetd_chat::roster::on_roster(&self.store, &vf_cfg.seat) == Some(false);
        if vf_virtual_ok && !names.iter().any(|n| n.eq_ignore_ascii_case(&vf_cfg.seat)) {
            names.push(vf_cfg.seat.clone());
        }
        names.sort();
        // The lists offer who can be written to or invited; nobody reads what goes to an agent that is set aside.
        if !data.get("room").is_some_and(Value::is_object) {
            names.retain(|n| crate::owner_writes_b2::set_aside_word(self.store.fleet_global(), &self.store.global_dir, n).is_none());
        }
        // A private lane is written to by its agent's name; a lane nobody on the roster owns, and the owner's own, only read.
        let mut voice = Value::Null;
        let mut room_project: Option<String> = None;
        if let Some(room) = data.get_mut("room").filter(|r| truthy(r.get("dm"))) {
            let lane = room["name"].as_str().unwrap_or("").to_owned();
            room["seat"] = json!(names.iter().find(|n| dm_room(n) == lane));
            room_project = room["seat"].as_str().and_then(|seat| roster.get(seat).and_then(|row| row.get("project")).and_then(Value::as_str)).map(str::to_owned);
            if room["seat"].is_string() && cs.write_routes.contains("/api/owner/dm") && self.voice_off().is_none() {
                let on = |k: &str, d: bool| self.settings.foreign(k).and_then(|v| v.as_bool()).unwrap_or(d);
                let tts = self.voice_engine(cs, "console.voice_tts", "console.voice_kokoro_url", "kokoro", "/api/owner/voice/tts");
                let stt = self.voice_engine(cs, "console.voice_stt", "console.voice_stt_url", "parakeet", "/api/owner/voice/stt");
                voice = json!({"browser_speech": on("console.voice_browser_speech", false),
                               "auto_send": on("console.voice_auto_send", true),
                               "mock": on("console.voice_mock", false),
                               "tts": tts,
                               "stt": stt,
                               "stt_phantom_ms": VOICE_STT_DEFAULT_PHANTOM_MS});
                let noted = cs.write_routes.contains("/api/owner/voice/call");
                if noted {
                    voice["calls"] = json!(true);
                }
                // What the voice front differs in from an agent, each under its own name, so that the page asks for no name:
                // it answers in seconds, its lane is only heard, it has answers of others out, and his phone calls in to it.
                if noted && vf_virtual_ok && room["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(&vf_cfg.seat)) {
                    for quality in ["quick", "voice_room", "asks_out", "phone_line"] {
                        voice[quality] = json!(true);
                    }
                    voice["no_answers"] = json!(crate::voice_front::NO_ANSWERS);
                    if stt == "parakeet" {
                        voice["ahead_ms"] = json!(VOICE_DEFAULT_AHEAD_MS.min(VOICE_MAX_AHEAD_MS));
                    }
                }
                if stt == "parakeet"
                    && cs.write_routes.contains("/api/owner/voice/eot")
                    && self.voice_eot_url().is_some()
                {
                    voice["eot"] = json!(true);
                }
                // Only the quick front's own lane has a prompt to warm.
                if vf_virtual_ok && dm_room(&vf_cfg.seat) == lane && cs.write_routes.contains("/api/owner/voice/warm") {
                    voice["warm"] = json!(true);
                }
                for (key, out, min, max) in [
                    ("console.voice_stt_redemption_ms", "stt_redemption_ms", 0, VOICE_STT_MAX_TIMING_MS),
                    ("console.voice_stt_min_speech_ms", "stt_min_speech_ms", 0, VOICE_STT_MAX_TIMING_MS),
                ] {
                    if let Some(n) = self.settings.foreign(key)
                        .and_then(|v| v.as_u64())
                        .and_then(|n| usize::try_from(n).ok())
                    {
                        // Clamp to the catalog's bounds, not a stricter code floor: the page
                        // owns its own default (a min here would silently replace it), and the
                        // catalog already refuses a value under its min at the write.
                        voice[out] = json!(n.clamp(min, max));
                    }
                }
                /// Minutes a voice call stays open after quiet; formerly `console.voice_quiet_end_min`.
                const VOICE_QUIET_END_MIN: usize = 3;
                voice["quiet_end_min"] = json!(VOICE_QUIET_END_MIN);
            }
        }
        if let Some(project) = room_project { data.insert("project".into(), json!(project)); }
        if voice.is_object() { data.insert("voice".into(), voice); }
        data.insert("write".into(), json!(true));
        if cs.write_routes.contains("/api/owner/chat/image") { data.insert("pictures".into(), json!(true)); }
        if cs.write_routes.contains("/api/owner/chat/find") { data.insert("find".into(), json!(true)); }
        data.insert("reacts".into(), json!(cs.chat_reacts));
        data.insert("names".into(), json!(names));
        // console.chat_exchanges: how many of an agent's own turns stand at the foot of its lane. Read here, beside
        // the write controls, so a draw for a reader who cannot write keeps the page's own default.
        data.insert("exchanges".into(), json!(cs.chat_exchanges));
        // A shared room calls its own agents; a picture kept by this console does not reach the others in it.
        if let Some(calls) = data.get("room").and_then(|r| r.get("calls")).cloned() {
            data.insert("names".into(), calls);
            data.insert("reacts".into(), json!(shared::marks::offered(&cs.chat_reacts)));
            data.remove("pictures");
        }
    }

    /// [`Self::controls`] for another person: he writes where it is open to him (`Eyes::writes`), searches and marks what he
    /// read. The rest is the owner's, and a press that would be refused is not drawn.
    fn person_controls(&self, data: &mut Map<String, Value>, cs: &ConsoleSettings, by: &Eyes) {
        let roster = fleetd_chat::roster::roster_checked_shared(&self.store).0;
        if let Some(room) = data.get_mut("room").filter(|r| r.is_object()) {
            let name = room["name"].as_str().unwrap_or("").to_owned();
            room["reads_only"] = json!(!by.writes(&name));
            if truthy(room.get("dm")) { room["seat"] = json!(roster.keys().find(|seat| is_lane_of(&name, seat))); }
        }
        let agents: Vec<String> = roster.keys().filter(|seat| by.writes(&by.whose.lane(&dm_room(seat)))).cloned().collect();
        let here = data.get("room").and_then(|room| room["name"].as_str()).unwrap_or("").to_owned();
        data.insert("names".into(), json!(self.named_here(&here, &agents)));
        let can_write = cs.write_routes.contains(crate::registry::post::CHAT) && by.writes(&here);
        data.insert("write".into(), json!(can_write));
        data.insert("person".into(), json!(true));
        data.insert("reacts".into(), json!([]));
        data.insert("exchanges".into(), json!(cs.chat_exchanges));
        if cs.write_routes.contains("/api/owner/chat/find") { data.insert("find".into(), json!(true)); }
    }

    fn room_of(&self, payload: &Map<String, Value>, by: &Eyes) -> Result<String, String> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        if room.is_empty() { return Err("room is required".into()); }
        // The partial listing: only regular room logs are listed, and an unreadable sibling refuses no other room.
        if room.starts_with(DM_PREFIX) || !by.sees(&room) || !partial_rooms(&self.store, false).0.contains(&room) {
            return Err(format!("no room named {room}"));
        }
        Ok(room)
    }

    // Do not classify these as an owner press (origin web) downstream. The
    // marker also travels in plain text to readers without origin metadata.
    pub(crate) fn window_message(&self, path: &str, fields: &mut Map<String, Value>) -> (u16, Value) {
        let Some(text) = trimmed_str(fields, "text") else { return err_json(400, "text is required"); };
        let mark = fleetd_chat::owner_cards::WINDOW_DOOR;
        fields.insert("text".into(), json!(format!("[{mark}] {text}")));
        let opts = PostOptions { origin: Some(fleetd_chat::needs_act::WINDOW_ORIGIN.into()), ..Default::default() };
        match path {
            "/api/owner/chat" => self.post_with(fields, &opts, None),
            "/api/owner/reply" => self.reply_with(fields, &opts, None),
            "/api/owner/dm" => self.dm_with(fields, &opts, None, TurnSource::Page, None),
            _ => err_json(403, "Not a chat message"),
        }
    }

    /// POST /api/owner/chat: his post in a room, as his (his name, origin \`web\`). -> (status, answer).
    pub fn post(&self, payload: &Map<String, Value>, from: Sender) -> (u16, Value) {
        if !from.is_his() { return self.person_says(crate::registry::post::CHAT, payload, &from, None); }
        self.post_with(payload, &web_opts(), Some(from))
    }

    /// The name a write stands under here: the owner's, for him and for a window he approved (None). Nobody else writes in his
    /// name: another person has [`Self::person_presses`] alone.
    fn signs(&self, from: Option<&Sender>) -> Result<String, (u16, Value)> {
        if from.is_none_or(Sender::is_his) { Ok(self.owner_name()) } else { Err(err_json(403, NOT_YOURS)) }
    }

    /// Keep what he typed as the record keeps his prompts, with where it was sent from: a device of his proves him, the hub's
    /// own address is kept and proves nothing (`ownerwords::attributed`). None is an approved window, which sends chat and supplies no owner
    /// authorization (`needs_act::WINDOW_ORIGIN`). The post kept it before its row ([`typed_opts`]) and this finds it there; the
    /// message is out already, so a record that does not write is said, never a failed send.
    /// -> the answer's note, which the page shows ([`noted`]): why the message does not count as his typed word, or "".
    fn keep_typed(&self, row: &ChatRow, room: &str, text: &str, typed: Option<&Typed>) -> String {
        let Some(typed) = typed else { return String::new() };
        let kept = match fleetd_chat::ownerproof::keep_typed(&self.store, &self.settings, row, room, text, typed) {
            Ok(_) => String::new(),
            Err(e) => format!("It was not kept in the record of your words ({e}), so a seat quoting it can't prove it."),
        };
        match typed.from.from {
            SentFrom::Device | SentFrom::Phone => kept,
            SentFrom::Hub => "It does not count as your typed word: it was sent on this computer, where a program could have sent it. Send it from your phone or another computer, signed in.".into(),
        }
    }

    pub(crate) fn keep_window_words(&self, seat: &str, words: &str, from: &Sender) -> Result<(), String> {
        let me = self.signs(Some(from)).map_err(|_| NOT_YOURS.to_owned())?;
        fleetd_chat::ownerproof::keep_window(&self.store, &self.settings, seat, &me, words, from)
    }

    /// The words are [`owneraway::PROMPT_VERBS`] (`/away`, `/afk`, `/back`); a word matches as
    /// a WHOLE token of the message, so `/awayx` is not `/away`, and a word inside a code span is text he quoted rather
    /// than his word (`owneraway::verb_of` over `address::strip_code_spans`, the reading the door already uses for an
    /// addressee). A word that declares sets the flag through the one keeper, under the door the console's own away card
    /// writes (`web`), so the card reads the same state a typed one does.
    ///
    /// -> a note when the flag could not be moved or his notice was not saved (over the bar), or "". The message is out
    /// already, so a refusal is said, never a failed send (the rule [`ChatPage::keep_typed`] already follows for the record).
    fn posture_of(&self, text: &str, typed: Option<&Typed>) -> String {
        if typed.is_none_or(|typed| typed.from.from != SentFrom::Device) { return String::new(); }
        let verbs = self.posture_verbs();
        let stripped = fleetd_chat::address::strip_code_spans(text);
        let word = owneraway::verb_of(&stripped, &verbs);
        let mut notice_note = String::new();
        let moved = match word.as_deref() {
            Some(owneraway::LIFT_VERB) => owneraway::lift(&self.store.chat_dir).map(|_| ()),
            // A word that declares wins inside this message; a message of his naming no word of his ends what came before.
            // The words it carries after it are his notice, as a pane's `/away <message>` writes it: through the ONE writer
            // (`DecisionStore::write_owner_notice`), so it keeps the card's own time, door and bar, and one over that bar
            // is not saved at all. His away word counts whether or not the notice saved: the flag is declared whatever the
            // notice did, and a notice he is told was not saved is a note beside his message, never a failed move.
            Some(verb) => {
                notice_note = match crate::decisions::DecisionStore::write_owner_notice(
                    &self.store.chat_dir,
                    &self.owner_name(),
                    crate::decisions::DecisionStore::notice_max(),
                    &notice_after(&stripped, verb),
                ) {
                    Ok(()) => String::new(),
                    Err(why) => format!(" {}", crate::decisions::not_saved(&why)),
                };
                owneraway::declare(&self.store.chat_dir, &self.owner_name(), CONSOLE_DOOR).map(|_| ())
            }
            None => owneraway::lift(&self.store.chat_dir).map(|_| ()),
        };
        match moved {
            Ok(()) => notice_note,
            Err(why) => format!("{notice_note} Your away posture was not moved ({why})."),
        }
    }

    /// Shipped away prompt verbs (`/away`, `/afk`, `/back`).
    fn posture_verbs(&self) -> Vec<String> {
        owneraway::PROMPT_VERBS.iter().map(|s| (*s).to_owned()).collect()
    }

    fn post_with(&self, payload: &Map<String, Value>, opts: &PostOptions, from: Option<Sender>) -> (u16, Value) {
        let me = match self.signs(from.as_ref()) { Ok(me) => me, Err(refused) => return refused };
        if let Some(answer) = self.say_shared(payload, from.as_ref()) { return answer; }
        let room = match self.room_of(payload, &self.eyes_of(from.as_ref())) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let Some(text) = trimmed_str(payload, "text") else { return err_json(400, "text is required"); };
        let name = roomname::shown(&self.settings, &room);
        let name = in_a_sentence(&name).unwrap_or(name);
        let mut said = format!("Posted in {name}.");
        let typed = text;
        let addressed;
        let text = if opts.origin.as_deref() == Some(fleetd_chat::needs_act::WINDOW_ORIGIN)
            && fleetd_chat::address::addressee_tokens(&fleetd_chat::address::strip_code_spans(text)).is_empty()
        {
            if let Some(lead) = fleetd_seats::lead::room_lead(self.store.fleet_global(), Some(&self.store.chat_dir), &room, now_s()) {
                addressed = format!("@{lead} {text}");
                said = format!("Posted in {name} to @{lead}.");
                &addressed
            } else {
                said.push_str(" No room lead found. Mention a seat to notify it.");
                text
            }
        } else { text };
        let opts = typed_opts(opts, payload, None, from);
        match post(&self.store, &room, &me, text, &opts) {
            Ok(row) => {
                let note = self.keep_typed(&row, &room, typed, opts.typed.as_ref());
                let note = format!("{note}{}", self.posture_of(typed, opts.typed.as_ref()));
                (200, noted(json!({"ok": true, "said": said, "room": room, "id": row.id}), note))
            }
            Err(e) => err_json(503, format!("the post was not written: {e}")),
        }
    }

    /// POST /api/owner/chat/open: open a room by writing its first owner row in-process. -> (status, answer).
    pub fn open(&self, payload: &Map<String, Value>, from: Sender) -> (u16, Value) {
        let me = match self.signs(Some(&from)) { Ok(me) => me, Err(refused) => return refused };
        // A name typed with spaces becomes one with dashes; the command line's refusal is for programs, he gets one sentence.
        let raw = trimmed_field(payload, "room").split_whitespace().collect::<Vec<_>>().join("-");
        if postop::validate_room_name(&raw).is_err() {
            return err_json(400, "A room name takes letters, digits, dots, dashes and underscores, up to 64. No room was opened.");
        }
        let room = roomname::key(&self.settings, raw.strip_prefix('#').unwrap_or(&raw));
        if room.starts_with(DM_PREFIX) { return err_json(400, "a dm-* lane is opened by writing to its seat, never as a room"); }
        let Some(text) = trimmed_str(payload, "text") else { return err_json(400, "text is required"); };
        if self.store.room_path(&room).exists() || self.shared.get().is_some_and(|rooms| rooms.owns(&room)) {
            return err_json(409, format!("There is already a room called {room}. Nothing was sent. Choose another name, or write in that room."));
        }
        let opts = typed_opts(&web_opts(), payload, None, Some(from));
        match post(&self.store, &room, &me, text, &opts) {
            Ok(row) => {
                let note = self.keep_typed(&row, &room, text, opts.typed.as_ref());
                let note = format!("{note}{}", self.posture_of(text, opts.typed.as_ref()));
                (200, noted(json!({"ok": true, "said": format!("Opened {room}."), "room": room, "id": row.id}), note))
            }
            Err(e) => err_json(503, format!("the post was not written: {e}")),
        }
    }

    /// POST /api/owner/meld/open: convene a meld in-process and commit the rows the meld door prepared for the owner.
    /// A console owner has no seat key, so these rows are unsigned in exactly the way its ordinary web posts are.
    pub fn open_meld(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let me = match self.signs(from) { Ok(me) => me, Err(refused) => return refused };
        let seats: Vec<String> = match payload.get("seats") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            Some(Value::String(list)) => list.split(',').map(str::to_string).collect(),
            _ => Vec::new(),
        }
        .iter()
        .map(|s| s.trim().trim_start_matches('@').to_string())
        .filter(|s| !s.is_empty())
        .collect();
        if seats.is_empty() { return err_json(400, "seats is a nonempty list of roster seats"); }
        let Some(topic) = trimmed_str(payload, "topic") else { return err_json(400, "topic is required"); };
        if let Some((seat, word)) = seats.iter().find_map(|s| Some((s, crate::owner_writes_b2::set_aside_word(self.store.fleet_global(), &self.store.global_dir, s)?))) {
            return err_json(409, format!("{seat} is {word} and would not come. No meeting was opened."));
        }

        let wake = WakePlane::new();
        let caller = Caller { name: me, public_key_hex: String::new(), principal_id: None, project_id: None };
        let poster = Poster::new(&self.store, &self.settings, &wake, caller);
        let args = vec!["invite".to_string(), seats.join(","), topic.to_string()];
        let client = json!({"family": "owner-console", "model": "web"});
        let req = meld::Request { via: "meld", args, body: None, client, session: None };
        let review = |_tip: &str, _peers: &[String]| BTreeMap::new();
        let text = fleetd_infra::pyjson::dumps(&meld::answer(&self.store, &poster, req, &review));
        let answer: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => return err_json(503, format!("the meeting's answer did not read: {e}")),
        };
        if answer.get("rc").and_then(Value::as_i64) != Some(0) {
            let mut why: Vec<String> = answer.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            why.extend(answer.get("lines").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
            return err_json(400, meeting_refused(&why.join("\n")));
        }

        let mut prepared = Vec::new();
        for post in answer.get("posts").and_then(Value::as_array).into_iter().flatten() {
            let room = post.get("room").and_then(Value::as_str).unwrap_or("");
            let mut row = post.get("row").cloned().unwrap_or(Value::Null);
            if room.is_empty() || !row.is_object() { return err_json(503, "no complete meeting was prepared; nothing was written"); }
            if let Value::Object(map) = &mut row { map.insert("origin".into(), json!("web")); }
            let row: ChatRow = match serde_json::from_value(row) {
                Ok(row) => row,
                Err(e) => return err_json(503, format!("the meeting's message did not read: {e}; nothing was written")),
            };
            prepared.push((room.to_string(), row));
        }
        if prepared.is_empty() { return err_json(503, "no meeting was prepared; nothing was written"); }
        let room = prepared[0].0.clone();
        if prepared.iter().any(|(r, _)| r != &room) { return err_json(503, "the meeting was prepared for more than one room; nothing was written"); }
        let mut last = Value::Null;
        for (_, row) in prepared {
            last = row.id.clone().map_or(Value::Null, Value::String);
            if let Err(e) = self.store.append_row(&room, &row) {
                return err_json(503, format!("the meeting was not written: {e}"));
            }
        }
        let lines: Vec<Value> = answer.get("lines").and_then(Value::as_array).cloned().unwrap_or_default();
        (200, json!({"ok": true, "said": format!("Opened {}.", in_a_sentence(&room).unwrap_or_else(|| room.clone())), "room": room, "id": last, "lines": lines}))
    }

    /// POST /api/owner/chat/read: his read mark moved over the `rows` his page had (the room's end without it), or — with `tab` and `drawn` — every chat of
    /// that tab marked as seen up to the time the page was drawn (task/357). -> (status, answer).
    pub fn mark_read(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        if let Some(tab) = trimmed_str(payload, "tab") {
            return self.mark_tab_read(payload, tab, from);
        }
        if let Some(answer) = self.read_shared(payload, from) { return answer; }
        let by = self.eyes_of(from);
        let room = match self.room_of(payload, &by) { Ok(r) => r, Err(why) => return err_json(400, why) };
        // His page counts from the first row he hears, the mark from the log's.
        let before = by.since(&room).map_or(0, |_| self.rows_of(&by, &room).0.before);
        match ownerread::mark_read(&self.store, &room, payload.get("rows").and_then(Value::as_u64).map(|n| (n as usize).saturating_add(before)), &by.whose) {
            Ok(Some((room, read))) => (200, json!({"ok": true, "said": format!("Marked {room} read."), "room": room, "read": read.saturating_sub(before)})),
            Ok(None) => err_json(503, format!("the room index can't answer for {room} yet; nothing was marked")),
            Err(e) => err_json(503, format!("the read mark was not written: {e}")),
        }
    }

    pub fn note_signs(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let by = self.eyes_of(from);
        if let Some(room) = trimmed_str(payload, "room").filter(|r| by.whose.is_owner() && r.starts_with(DM_PREFIX) && by.sees(&slug(r))) {
            let names = self.owner_names();
            let (src, _) = self.rows.get(&self.store, room);
            let total = src.total();
            let rows = if src.is_unreadable() || total == 0 { None } else { read_row_range(&self.store, room, &src, 0) };
            if let Some(rows) = rows.as_deref() {
                for id in payload.get("rows").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    let Some(row) = rows.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(id)) else { continue };
                    // Only the rows written to him: his own words in the lane are not his door's sign of anything.
                    if fleetd_chat::needs_act::owner_message_with_names(row, &names) { continue; }
                    if let Err(e) = crate::voice_call::note_sign(&self.store.global_dir, id, ownerread::SEEN_HOW) {
                        eprintln!("fleetd-console: the seen row was not noted: {e}");
                    }
                }
            }
        }
        (200, json!({"ok": true}))
    }

    /// The tab arm of the read mark (task/357): the page's own drawn time is the cap. Rooms, melds and quiet rooms take
    /// the read mark up to their last row at or before it; the Agents tab keeps ONE time per lane, the later of his
    /// last word and the drawn time, in `<lane>.lane-seen` beside the log — nothing else moves that floor.
    fn mark_tab_read(&self, payload: &Map<String, Value>, tab: &str, from: Option<&Sender>) -> (u16, Value) {
        if !TABS.iter().any(|(key, _)| *key == tab) { return err_json(400, format!("no tab named {tab}")); }
        let Some(drawn) = payload.get("drawn").and_then(Value::as_f64).filter(|ms| *ms > 0.0) else {
            return err_json(400, "drawn is required: the time the page was drawn, in milliseconds");
        };
        let at = (drawn / 1000.0).floor() as i64;
        let by = self.eyes_of(from);
        let dms = tab == "agents";
        let (mut names_listed, _) = partial_rooms(&self.store, dms);
        names_listed.retain(|room| by.sees(room));
        const CHAT_QUIET_DAYS: f64 = 1.0;
        const CHAT_UNREAD_CAP: usize = 200;
        let quiet_s = CHAT_QUIET_DAYS * 86_400.0;
        // task/357 (the press cost): read each room's tail from the end, bounded to the unread cap, instead of the whole
        // file from row 0. A room wider than the cap widens once.
        let cap = CHAT_UNREAD_CAP;
        let mut marked = self.read_shared_tab(drawn, from, |room, row| tab_of(group_of(room, row, quiet_s)) == tab);
        let shared_skip: BTreeSet<String> = self.shared.get().filter(|_| !dms).map(|rooms| rooms.configured()).unwrap_or_default();
        for room in names_listed.iter().filter(|room| !shared_skip.contains(*room)) {
            let (src, mtime) = self.rows_of(&by, room);
            if src.is_unreadable() { continue; }
            let total = src.total();
            if total == 0 { continue; }
            let Some((i, off, rows)) = last_row_before(&self.store, room, &src, drawn / 1000.0, cap) else { continue };
            if dms {
                // The Agents tab: one time per lane, the later of his last word and the drawn time. `rows` is the window
                // this tail read took; `off` is the last row at or before the drawing within it.
                let wrote = rows[..=off].iter().rposition(|r| by.wrote(r));
                let floor = match wrote {
                    Some(w) => rows[w].get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch).map_or(at, |t| t.max(at as f64) as i64),
                    None => at,
                };
                // Never move the lane's time back: keep the later of what already stands and this floor (task/357).
                let floor = floor.max(lane_seen_at(&self.store, room).unwrap_or(floor));
                let body = serde_json::to_vec(&json!({"at": floor})).unwrap_or_default();
                let path = self.store.chat_dir.join(format!("{}{}", slug(room), ownerread::ALL_SEEN_SUFFIX));
                if let Err(e) = replace_atomic(&path, &body, ReplaceOptions { mode: 0o600 }) {
                    return err_json(503, format!("the seen time was not written for {room}: {e}"));
                }
                marked.push(room.clone());
            } else {
                // The same reading `listed` gives the page: what tab this room is drawn on. `spoke_s` and `age_s` are
                // AGES, as `listed` puts them; an absolute time would read every room as quiet.
                let now = now_s();
                let spoke = src.spoken.as_ref()
                    .and_then(|r| fleetd_infra::time::parse_ts_epoch(r.get("ts")?.as_str()?))
                    .map(|at| (now - at).max(0.0) as i64);
                let age = mtime.map(|m| (now - m).max(0.0) as i64);
                let row = json_map(json!({"rows": total, "spoke_s": spoke, "age_s": age}));
                if tab_of(group_of(room, &row, quiet_s)) != tab { continue; }
                // Never move the mark back: keep the later of what already stands and the drawing's last row (task/357).
                // `cursor_from_summary` prefers the standing `rid` over `n`, so the rid must never name a row behind the
                // count: when the standing mark is already at or ahead of the drawing, keep the standing rid; only when
                // this press reaches further does the rid name the row it reached (`off`, the offset within `rows`).
                let standing = cursor_from_summary(&self.store, room, &src, &by.whose);
                let reached = i + 1;
                let rid = if reached > standing {
                    rows.get(off).and_then(|r| r.get("id").and_then(Value::as_str)).map(str::to_owned)
                } else {
                    read_mark(&self.store, room, &by.whose).and_then(|st| nonempty_str(&st, "rid").map(str::to_owned))
                };
                let n = standing.max(reached);
                let body = serde_json::to_vec(&json!({"n": src.before + n, "rid": rid})).unwrap_or_default();
                if let Err(e) = replace_atomic(&ownerread::mark_path(&self.store, room, &by.whose), &body, ReplaceOptions { mode: 0o600 }) {
                    return err_json(503, format!("the read mark was not written for {room}: {e}"));
                }
                marked.push(room.clone());
            }
        }
        (200, json!({"ok": true, "said": format!("Marked {} as seen.", if marked.len() == 1 { format!("{} chat", marked[0]) } else { format!("{} chats", marked.len()) }), "tab": tab, "marked": marked}))
    }

    pub fn reply(&self, payload: &Map<String, Value>, from: Sender) -> (u16, Value) {
        if !from.is_his() { return self.person_says(crate::registry::post::REPLY, payload, &from, None); }
        self.reply_with(payload, &web_opts(), Some(from))
    }

    fn reply_with(&self, payload: &Map<String, Value>, opts: &PostOptions, from: Option<Sender>) -> (u16, Value) {
        let me = match self.signs(from.as_ref()) { Ok(me) => me, Err(refused) => return refused };
        if let Some(answer) = self.say_shared(payload, from.as_ref()) { return answer; }
        let room = match self.room_of(payload, &self.eyes_of(from.as_ref())) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let to = trimmed_field(payload, "to");
        let (false, Some(text)) = (to.is_empty(), trimmed_str(payload, "text")) else {
            return err_json(400, "to and text are required");
        };
        let opts = typed_opts(opts, payload, None, from);
        match chat_reply(&self.store, &room, &me, &to, text, &opts) {
            Ok(row) => {
                let note = self.keep_typed(&row, &room, text, opts.typed.as_ref());
                let note = format!("{note}{}", self.posture_of(text, opts.typed.as_ref()));
                (200, noted(json!({"ok": true, "said": format!("Replied in {}.", in_a_sentence(&room).unwrap_or_else(|| roomname::shown(&self.settings, &room))), "room": room, "id": row.id}), note))
            }
            Err(e) => err_json(400, e),
        }
    }

    /// Room validation for reactions: allows both regular rooms and existing `dm-*` lanes while rejecting traversal.
    fn react_room_of(&self, payload: &Map<String, Value>, by: &Eyes) -> Result<String, String> {
        let asked = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        if asked.is_empty() { return Err("room is required".into()); }
        let room = by.place(&asked).ok_or_else(|| format!("no room named {asked}"))?;
        if fleetd_chat::store::slug(&room) != room {
            return Err(format!("no room named {room}"));
        }
        let dm = room.starts_with(DM_PREFIX);
        if !partial_rooms(&self.store, dm).0.contains(&room) {
            return Err(format!("no room named {room}"));
        }
        Ok(room)
    }

    pub fn react(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let me = match self.signs(from) { Ok(me) => me, Err(refused) => return refused };
        if let Some(answer) = self.react_shared(payload, from) { return answer; }
        let room = match self.react_room_of(payload, &self.eyes_of(from)) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let rid = trimmed_field(payload, "id");
        let (false, Some(emoji)) = (rid.is_empty(), trimmed_str(payload, "emoji")) else {
            return err_json(400, "id and emoji are required");
        };
        match owner_react(&self.store, &room, &rid, emoji, &me) {
            Ok(row) => {
                let verb = if truthy(row.get("un")) { "Took off" } else { "Reacted" };
                let sym = row.get("react").and_then(Value::as_str).unwrap_or(emoji);
                (200, json!({"ok": true, "said": format!("{verb} {sym}."), "room": room}))
            }
            Err(why) => err_json(400, why),
        }
    }

    pub fn dm(&self, payload: &Map<String, Value>, from: Sender) -> (u16, Value) {
        if !from.is_his() { return self.person_says(crate::registry::post::DM, payload, &from, None); }
        self.dm_with(payload, &web_opts(), Some(from), TurnSource::Page, None)
    }

    /// The voice front's seat, while its lane is its own: voice is on, no agent of the roster has its name, and the lane leads to
    /// no other one, as an agent's does after a rename.
    pub(crate) fn front_seat(&self) -> Option<String> {
        let cfg = self.voice_front.config();
        let own = cfg.enabled() && self.voice_off().is_none()
            && fleetd_chat::roster::on_roster(&self.store, &cfg.seat) == Some(false)
            && matches!(self.store.read_dm_redirect(&dm_room(&cfg.seat)), Ok(None));
        own.then_some(cfg.seat)
    }

    pub(crate) fn voice_rules_why(&self) -> Option<String> {
        self.voice_front.rules_why()
    }

    /// The first piece of the voice that a call to the release's own program lacks, in words. That program runs the voice
    /// page with no browser under it, so only servers of one's own hear and speak.
    pub(crate) fn call_lacks(&self) -> Option<&'static str> {
        let set = |key: &str| self.settings.foreign(key).as_ref().and_then(Value::as_str).map_or_else(String::new, str::to_owned);
        if !self.voice_front.config().enabled() {
            Some(crate::voice_front::NO_MODEL)
        } else if set("console.voice_stt") != "parakeet" || set("console.voice_stt_url").is_empty() {
            Some("Calls need a server that hears: set console.voice_stt to parakeet and console.voice_stt_url.")
        } else if set("console.voice_tts") != "kokoro" || set("console.voice_kokoro_url").is_empty() {
            Some("Calls need a server that speaks: set console.voice_tts to kokoro and console.voice_kokoro_url.")
        } else {
            None
        }
    }

    /// What he said by phone, with the Call window `window`: to the voice front alone, and to nobody once that window is over.
    pub(crate) fn call_dm(&self, fields: &Map<String, Value>, window: &String) -> (u16, Value) {
        self.dm_with(fields, &PostOptions::default(), None, TurnSource::Phone, Some(window))
    }

    #[cfg(test)]
    pub(crate) fn voice_settled(&self) { self.voice_front.settled(); }

    /// See `VoiceFront::bind_calls`.
    pub(crate) fn bind_calls(&self, calls: crate::voice_front::CallGates) { self.voice_front.bind_calls(calls); }

    /// The server stops: what waits for his "I was talking to you" is forgotten now.
    pub(crate) fn voice_stops(&self) { self.voice_front.stop_overheard(); }

    /// The one phone's window is over: its call is closed, and half a sentence of it begins nothing.
    pub(crate) fn call_over(&self, window: &str) { self.voice_front.on_call_close(Some(window), None); }

    /// `via` is Phone for a call alone: the row then says so whatever `opts` and `from` say. What came through the `window` of a
    /// call is kept in the record of his words as heard by phone once the voice has found that it was said to her, which proves nothing and sets no posture of his; without one,
    /// as with an approved window (`window_message`), nothing is kept.
    fn dm_with(&self, payload: &Map<String, Value>, opts: &PostOptions, from: Option<Sender>, via: TurnSource, window: Option<&String>) -> (u16, Value) {
        let by_phone;
        let (opts, from) = if via == TurnSource::Phone {
            by_phone = PostOptions { origin: Some(via.origin().into()), ..opts.clone() };
            (&by_phone, window.map(|_| Sender::his(SentFrom::Phone)))
        } else {
            (opts, from)
        };
        let seat = trimmed_field(payload, "seat");
        if window.is_some() && !self.front_seat().is_some_and(|front| seat.eq_ignore_ascii_case(&front)) {
            return err_json(403, "A call speaks to the voice front alone.");
        }
        if !valid_seat(&seat) { return err_json(400, "seat is a seat's name"); }
        let Some(text) = trimmed_str(payload, "text") else { return err_json(400, "text is required"); };
        let on_roster = match fleetd_chat::roster::on_roster(&self.store, &seat) {
            None => return err_json(400, "the roster can't be read; nothing was sent"),
            Some(on) => on,
        };
        let vf_cfg = self.voice_front.config();
        // Guard against hijacking a real rostered seat's private DM lane if the voice-front seat collides with it.
        let is_voice_front = !on_roster && vf_cfg.enabled() && seat.eq_ignore_ascii_case(&vf_cfg.seat);
        if window.is_some() && !is_voice_front {
            return err_json(403, "A call speaks to the voice front alone.");
        }
        let target_seat = if is_voice_front {
            vf_cfg.seat.clone()
        } else {
            if !on_roster {
                return err_json(400, format!("no seat named {seat} is on the roster"));
            }
            seat
        };
        if let Some(word) = (!is_voice_front).then(|| crate::owner_writes_b2::set_aside_word(self.store.fleet_global(), &self.store.global_dir, &target_seat)).flatten() {
            return err_json(409, format!("{target_seat} is {word}; nobody reads messages to it."));
        }
        let owner = match self.signs(from.as_ref()) { Ok(me) => me, Err(refused) => return refused };
        let whose = self.eyes_of(from.as_ref()).whose;
        let mut opts = PostOptions { whose, ..typed_opts(opts, payload, Some(&target_seat), from) };
        // What a microphone heard may not be for the voice: its turn finds that out, and keeps the words or not.
        let heard = if is_voice_front && (window.is_some() || truthy(payload.get("heard"))) { opts.typed.take() } else { None };
        match chat_dm(&self.store.clone().with_gate(self.voice_front.call_gate(window)), &target_seat, &owner, text, &opts) {
            Ok((room, row)) => {
                // The one record of a voice turn too: the front's forward (`voice_front`) is its own row and keeps nothing.
                let note = self.keep_typed(&row, &room, text, opts.typed.as_ref());
                let note = format!("{note}{}", self.posture_of(text, opts.typed.as_ref().or(heard.as_ref())));
                if is_voice_front {
                    let mut digest = self.voice_front_digest(&vf_cfg);
                    digest.ask_id = row.id.clone().unwrap_or_default();
                    if heard.is_some() {
                        // One approved phone window can host several calls: the page's own name for the call, which its End call gives too.
                        digest.call = crate::voice_front::CallKey::new(window.map(String::as_str), &trimmed_field(payload, "call"));
                    }
                    digest.heard = heard.map(|typed| self.heard(&row, &room, text, typed, named_recordings(payload)));
                    self.voice_front.dispatch_turn(owner, text.to_owned(), via, digest, vf_cfg, window);
                }
                let mut answer = noted(json!({"ok": true, "said": format!("Sent to {target_seat}."), "id": row.id}), note);
                if truthy(payload.get("open")) { answer["room"] = json!(room); }
                (200, answer)
            }
            Err(e) => err_json(400, e),
        }
    }

    /// The words of a turn that a microphone heard, for the voice to keep in the record of his words or to forget.
    /// `sounds`: the recordings of these words, as the page names them.
    fn heard(&self, row: &ChatRow, room: &str, text: &str, typed: Typed, sounds: Vec<String>) -> Arc<crate::voice_front::Heard> {
        let (store, settings, kept, room, text) = (self.store.clone(), self.settings.clone(), row.clone(), room.to_owned(), text.to_owned());
        let keep = move || {
            if let Err(e) = fleetd_chat::ownerproof::keep_typed(&store, &settings, &kept, &room, &text, &typed) {
                eprintln!("fleetd-console: words said to the voice are not in the record of his words: {e}");
            }
        };
        let state = self.store.global_dir.clone();
        crate::voice_front::Heard::new(row.id.clone().unwrap_or_default(), keep, move || drop_recordings(&state, &sounds))
    }

    /// POST /api/owner/voice/warm: he begins to speak, so the quick model reads the prompt now. It writes no row and says nothing.
    pub fn voice_warm(self: &Arc<Self>, window: Option<&str>) {
        let cfg = self.voice_front.config();
        if !cfg.enabled() || self.voice_off().is_some() {
            return;
        }
        let (page, via) = (Arc::clone(self), window.map_or(TurnSource::Page, |_| TurnSource::Phone));
        self.voice_front.warm(cfg, move |cfg| crate::voice_front::LiveDigest { via, ..page.voice_front_digest(cfg) });
    }

    pub fn voice_call(self: &Arc<Self>, payload: &Map<String, Value>, window: Option<&str>) -> (u16, Value) {
        let event = trimmed_field(payload, "event").to_ascii_lowercase();
        let seat = trimmed_field(payload, "seat");
        let vf_cfg = self.voice_front.config();
        if event == "heard" {
            if let Err(e) = crate::voice_call::note_sign(&self.store.global_dir, &trimmed_field(payload, "row_id"), "heard") {
                eprintln!("fleetd-console: the heard row was not noted: {e}");
            }
        }
        if !seat.is_empty() && !(vf_cfg.enabled() && seat.eq_ignore_ascii_case(&vf_cfg.seat)) {
            let seat: String = seat.chars().take(64).collect();
            return match crate::voice_call::note_lane_call(&self.store.global_dir, &seat, &event) {
                Ok(()) => (200, json!({"ok": true})),
                Err(e) => err_json(500, &e),
            };
        }
        if !vf_cfg.enabled() {
            return (200, json!({"ok": true, "ignored": true}));
        }
        match event.as_str() {
            "open" => {
                self.voice_front.on_call_open(window);
                self.voice_warm(window);
                (200, json!({"ok": true}))
            }
            "close" => {
                self.voice_front.on_call_close(window, Some(&trimmed_field(payload, "call")));
                (200, json!({"ok": true}))
            }
            "quiet" => (200, json!({"ok": true, "out": self.voice_front.still_out(), "turns": self.voice_front.turns_at_work(), "said_ms": self.voice_front.said_ago_ms()})),
            "kept" => (200, json!({"ok": true, "rows": self.voice_front.untold_rows()})),
            "heard" => {
                let row_id = trimmed_field(payload, "row_id");
                if !row_id.is_empty() {
                    self.voice_front.on_row_heard(&row_id);
                }
                (200, json!({"ok": true}))
            }
            "speaks" => {
                self.voice_front.he_speaks(window, &trimmed_field(payload, "call"), true);
                (200, json!({"ok": true}))
            }
            "cut" => {
                let row_id = trimmed_field(payload, "row_id");
                let turn_id = trimmed_field(payload, "turn_id");
                // An old page sends no prefix. An empty prefix says it played nothing.
                let receipt = payload.get("heard").and_then(Value::as_str).map(|heard| CutReceipt {
                    heard: heard.to_owned(),
                    played_ms: payload.get("played_ms").and_then(Value::as_u64),
                    piece_ms: payload.get("piece_ms").and_then(Value::as_u64),
                });
                self.voice_front.on_cut_in(&turn_id, (!row_id.is_empty()).then_some(row_id.as_str()), receipt);
                (200, json!({"ok": true}))
            }
            "sound" => {
                let mic = ["phone", "earbuds", "default"].into_iter().find(|m| *m == trimmed_field(payload, "mic"));
                let row_id = trimmed_field(payload, "row_id").chars().take(64).collect::<String>();
                self.voice_sound_line(payload, json!({"row_id": row_id, "mic": mic}), &["first_ms", "lat_ms", "lat1_ms", "mic_db", "tones", "taken", "ec", "ns", "agc", "rate", "ch"])
            }
            "turn" => {
                self.voice_front.he_speaks(window, &trimmed_field(payload, "call"), false);
                let end = ["eot", "whole", "hangover", "ptt", "rotate", "hangup"].into_iter().find(|v| *v == trimmed_field(payload, "end"));
                self.voice_sound_line(payload, json!({"end": end}), &["wait_ms", "speech_ms", "gap_ms"])
            }
            "net" => {
                let vad = ["on", "slow", "error", "not_loaded"].into_iter().find(|v| *v == trimmed_field(payload, "vad"));
                self.voice_sound_line(payload, json!({"vad": vad}), &["vad_ms", "vad_worst_ms"])
            }
            "whole" => (200, json!({"ok": true, "whole": self.voice_front.whole(&trimmed_field(payload, "text"), &vf_cfg)})),
            "try" => {
                let words = trimmed_field(payload, "text");
                let digest = if words.is_empty() {
                    crate::voice_front::LiveDigest::default()
                } else {
                    // The way his words come in stands in the prompt: his turn asks with the same words only when this names it too.
                    crate::voice_front::LiveDigest { via: window.map_or(TurnSource::Page, |_| TurnSource::Phone), ..self.voice_front_digest(&vf_cfg) }
                };
                let no = payload.get("no").and_then(Value::as_u64).unwrap_or(0);
                (200, json!({"ok": true, "say": self.voice_front.try_ahead(no, &words, &vf_cfg, &digest)}))
            }
            _ => err_json(400, "event must be open, close, quiet, heard, cut, sound, turn, whole, net, or try"),
        }
    }

    /// One line of what only his phone can tell, in numbers: `line` and the numbers and yes-or-nos of `keys` from the page.
    fn voice_sound_line(&self, payload: &Map<String, Value>, mut line: Value, keys: &[&str]) -> (u16, Value) {
        line["at_ms"] = json!(crate::voice_call::now_epoch_ms());
        for k in keys {
            line[*k] = payload.get(*k).filter(|v| v.is_number() || v.is_boolean()).cloned().unwrap_or_default();
        }
        match crate::owner_writes::append_jsonl_raw(&self.store.fleet_global().join(".state/voice-sound.jsonl"), &line) {
            Ok(()) => (200, json!({"ok": true})),
            Err(e) => err_json(500, &e),
        }
    }

    /// What every `/api/owner/voice/*` route answers when both engines are "none".
    fn voice_off(&self) -> Option<(u16, Value)> {
        let none = |k: &str| self.settings.foreign(k).as_ref().and_then(Value::as_str) == Some("none");
        (none("console.voice_tts") && none("console.voice_stt")).then(|| {
            (503, json!({"error": "Voice is off: console.voice_tts and console.voice_stt are both none."}))
        })
    }

    pub fn voice_tts(&self, fields: &Map<String, Value>) -> VoiceTts {
        let json = |status: u16, body: Value| VoiceTts::Json(status, body);
        if let Some((status, body)) = self.voice_off() {
            return json(status, body);
        }
        let Some(text) = trimmed_str(fields, "text") else {
            return json(400, json!({"error": "text is required"}));
        };
        let max_text = VOICE_TTS_DEFAULT_MAX_TEXT;
        if text.len() > max_text {
            return json(413, json!({"error": format!("text is over {max_text} bytes")}));
        }
        let url = self.settings.foreign("console.voice_kokoro_url")
            .and_then(|v| v.as_str().map(str::to_owned))
            .map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let Some(url) = url else {
            return json(503, json!({"error": "no TTS upstream is configured: set console.voice_kokoro_url to the Kokoro speech endpoint (…/v1/audio/speech)"}));
        };
        let mut upstream = Map::new();
        upstream.insert("model".into(), json!("kokoro"));
        upstream.insert("input".into(), json!(text));
        if let Some(voice) = self.settings.foreign("console.voice_kokoro_voice")
            .and_then(|v| v.as_str().map(str::to_owned))
            .map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        {
            upstream.insert("voice".into(), json!(voice));
        }
        upstream.insert("response_format".into(), json!("wav"));
        upstream.insert("speed".into(), json!(1.0));
        upstream.insert("stream".into(), json!(false));
        let body = Value::Object(upstream).to_string();
        let timeout = fleetd_infra::time::safe_duration_secs(VOICE_TTS_DEFAULT_TIMEOUT_S);
        let max_audio = VOICE_TTS_DEFAULT_MAX_AUDIO;
        // post_reply already writes Content-Type: application/json; no extra headers are needed.
        match fleetd_infra::http::post_reply(&url, &body, &[], timeout) {
            Err(e) => json(502, json!({"error": format!("the TTS upstream did not answer: {e}")})),
            Ok(reply) => {
                if reply.body.is_empty() {
                    return json(502, json!({"error": "the TTS upstream returned an empty audio reply"}));
                }
                if reply.body.len() > max_audio {
                    return json(502, json!({"error": format!("the TTS upstream's audio is over {max_audio} bytes; it was not passed through")}));
                }
                // Only pass clean audio/* or application/octet-stream types through: never serve an
                // upstream error page (e.g. text/html) or control characters under the console origin.
                let declared = reply.content_type.split(['\r', '\n']).next().unwrap_or("").trim();
                if declared.bytes().any(|b| b.is_ascii_control()) {
                    return json(502, json!({"error": "the TTS upstream sent an invalid Content-Type header"}));
                }
                let media = declared.split(';').next().unwrap_or("").trim();
                let content_type = if declared.is_empty() {
                    "application/octet-stream".to_owned()
                } else if media.to_ascii_lowercase().starts_with("audio/") || media.eq_ignore_ascii_case("application/octet-stream") {
                    declared.to_owned()
                } else {
                    return json(502, json!({"error": format!("the TTS upstream answered non-audio Content-Type ({media})")}));
                };
                VoiceTts::Audio { status: 200, content_type, body: reply.body }
            }
        }
    }

    /// The effective chat image byte cap; the route applies it to the declared size, before a byte is read.
    pub fn image_max_bytes(&self) -> usize {
        crate::chat_image::DEFAULT_MAX_BYTES
    }

    /// POST /api/owner/chat/image: keep a pasted picture; the page puts the `path` it answers into the message.
    pub fn image(&self, bytes: &[u8], max_total: usize) -> (u16, Value) {
        use crate::chat_image::{keep, DEFAULT_KEEP_DAYS};
        let keep_days = DEFAULT_KEEP_DAYS;
        match keep(&self.store.global_dir, bytes, max_total, keep_days) {
            Ok((path, uncleared)) => {
                let said = ["Image added. It goes with your message."].into_iter().chain(uncleared.as_deref()).collect::<Vec<_>>().join(" ");
                (200, json!({"ok": true, "path": path.display().to_string(), "said": said}))
            }
            Err((status, why)) => err_json(status, why),
        }
    }

    /// One picture kept by [`Self::image`], with its kind.
    pub(crate) fn picture(&self, name: &str) -> std::io::Result<Option<(Vec<u8>, &'static str)>> { crate::chat_image::read(&self.store.global_dir, name) }

    /// The effective STT audio byte cap (4 MiB):
    /// `voice_stt` refuses a longer segment with it, and the route's body read applies it to
    /// the declared Content-Length before buffering, so an oversize upload is refused without
    /// the front holding it.
    pub fn voice_stt_max_audio_bytes(&self) -> usize {
        VOICE_STT_DEFAULT_MAX_AUDIO
    }

    pub fn voice_stt(&self, audio: &[u8], content_type: &str, turn: Option<&VoiceTurnMeta>) -> (u16, Value) {
        let json = |status: u16, body: Value| (status, body);
        if let Some(off) = self.voice_off() {
            return off;
        }
        if audio.is_empty() {
            return json(400, json!({"error": "an audio body is required"}));
        }
        let max_audio = self.voice_stt_max_audio_bytes();
        if audio.len() > max_audio {
            return json(413, json!({"error": format!("the audio body is over {max_audio} bytes")}));
        }
        // The media type rides inside the multipart part; only a clean token may, so a hostile
        // header value can never break the envelope (the write gate already demanded audio/*).
        let media = content_type.split(';').next().unwrap_or("").trim();
        if !media.to_ascii_lowercase().starts_with("audio/")
            || !media.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._+/".contains(&b))
        {
            return json(400, json!({"error": "Content-Type audio/* is required"}));
        }
        let meta = turn.cloned().unwrap_or_default();
        let asked = Instant::now();
        let (status, mut body) = self.voice_stt_turn(audio, media, &meta.names);
        // The page names it again beside the words it sends: words not said to the voice take it with them.
        if let Some(stem) = self.persist_voice_turn(audio, media, &meta, asked.elapsed(), status, &body) {
            body["kept"] = json!(stem);
        }
        (status, body)
    }

    /// The upstream half of [`Self::voice_stt`]: everything after the request validated —
    /// the configured-endpoint check, the multipart envelope, the bounded POST, and the
    /// transcript extraction. Kept separate so the caller can persist the turn once with
    /// the answer it produced. `names` is the room's agent (and project) names, each once, at
    /// most 32, plain characters only; they ride as a `names` form field so a reader that knows
    /// names hears them right, and a reader that does not ignore it and answers as before.
    fn voice_stt_turn(&self, audio: &[u8], media: &str, names: &[String]) -> (u16, Value) {
        let json = |status: u16, body: Value| (status, body);
        let Some(url) = self.voice_url("console.voice_stt_url") else {
            return json(503, json!({"error": "no STT upstream is configured: set console.voice_stt_url to the Parakeet transcriptions endpoint (…/v1/audio/transcriptions)"}));
        };
        let boundary = format!(
            "fleet-voice-stt-{}",
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        let mut body = Vec::with_capacity(audio.len() + 512);
        let mut field = |name: &str, value: &str| {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
            );
        };
        field("model", VOICE_STT_DEFAULT_MODEL);
        // The room's names ride as one form field, each once (the reader splits on newlines and
        // commas); an empty room sends none, so the reader answers exactly as before.
        if !names.is_empty() {
            field("names", &names.join("\n"));
        }
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"segment\"\r\nContent-Type: {media}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(audio);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let hear = |url: &str, seconds: f64| {
            let timeout = fleetd_infra::time::safe_duration_secs(seconds);
            let reply = fleetd_infra::http::post_reply_bytes(url, &format!("multipart/form-data; boundary={boundary}"), &body, &[], timeout)
                .map_err(|e| format!("the STT upstream did not answer: {e}"))?;
            serde_json::from_slice::<Value>(&reply.body)
                .ok()
                .and_then(|v| {
                    let mut said = json!({"transcript": v.get("text").and_then(Value::as_str)?});
                    // A server with two ears says which words both heard: the page lets those alone stop her.
                    if let Some(both) = v.get("both").and_then(Value::as_str) { said["both"] = json!(both); }
                    Some(said)
                })
                .ok_or_else(|| "the STT upstream's reply was not a JSON transcript".to_owned())
        };
        // The server asked first may be away or slow: then the other one hears the same turn, and for a while alone.
        if let Some(first) = self.voice_url("console.voice_stt_first_url") {
            let rests = |at: &Mutex<Option<Instant>>| at.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < VOICE_STT_FIRST_RESTS);
            if !rests(&self.voice_stt_first_failed) {
                match hear(&first, VOICE_STT_FIRST_TIMEOUT_S) {
                    Ok(said) => return json(200, said),
                    Err(e) => {
                        eprintln!("[fleetd-console] voice: console.voice_stt_first_url: {e}; console.voice_stt_url hears for {} s", VOICE_STT_FIRST_RESTS.as_secs());
                        *self.voice_stt_first_failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                    }
                }
            }
        }
        match hear(&url, VOICE_STT_DEFAULT_TIMEOUT_S) {
            Ok(said) => json(200, said),
            Err(e) => json(502, json!({"error": e})),
        }
    }

    /// The address under `key`; `None` when it is unset or blank.
    fn voice_url(&self, key: &str) -> Option<String> {
        self.settings.foreign(key).and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty())
    }

    /// Whether the voice speaks through the page: the owner's own speech server is named, and its route is admitted.
    /// Effective voice input/output engine: when `mode_key` is unset and `url_key` is configured,
    /// selects `server` automatically while `route` is admitted; explicit `"browser"` or `"none"` wins.
    pub(crate) fn voice_engine(&self, cs: &ConsoleSettings, mode_key: &str, url_key: &str, server: &'static str, route: &str) -> &'static str {
        let has_url = self.settings.foreign(url_key)
            .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|_| ()))
            .is_some();
        match self.settings.foreign(mode_key).as_ref().and_then(Value::as_str) {
            Some("none") => "none",
            Some("browser") => "browser",
            Some(w) if w == server && cs.write_routes.contains(route) => server,
            None if has_url && cs.write_routes.contains(route) => server,
            _ => "browser",
        }
    }

    pub(crate) fn speaks(&self, cs: &ConsoleSettings) -> bool {
        self.voice_engine(cs, "console.voice_tts", "console.voice_kokoro_url", "kokoro", "/api/owner/voice/tts") == "kokoro"
    }

    pub fn voice_eot_url(&self) -> Option<String> {
        if let Some(explicit) = self.voice_url("console.voice_eot_url") {
            return Some(explicit);
        }
        let stt = self.voice_url("console.voice_stt_url")?;
        stt.trim_end_matches('/')
            .strip_suffix("/v1/audio/transcriptions")
            .map(|prefix| format!("{prefix}/v1/audio/eot"))
    }

    pub fn voice_eot(&self, audio: &[u8], content_type: &str) -> (u16, Value) {
        if let Some(off) = self.voice_off() {
            return off;
        }
        if audio.is_empty() {
            return (400, json!({"error": "an audio body is required"}));
        }
        if audio.len() > VOICE_EOT_MAX_BODY_BYTES {
            return (413, json!({"error": format!("the audio body is over {} bytes", VOICE_EOT_MAX_BODY_BYTES)}));
        }
        let media = content_type.split(';').next().unwrap_or("").trim();
        if !media.to_ascii_lowercase().starts_with("audio/")
            || !media.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._+/".contains(&b))
        {
            return (400, json!({"error": "Content-Type audio/* is required"}));
        }
        let fallback = || (200, json!({"complete": false, "fallback": true}));
        let Some(url) = self.voice_eot_url() else {
            return fallback();
        };
        let timeout = std::time::Duration::from_millis(VOICE_EOT_DEFAULT_TIMEOUT_MS as u64);
        match fleetd_infra::http::post_reply_bytes(&url, media, audio, &[], timeout) {
            Err(_) => fallback(),
            Ok(reply) => {
                let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
                let complete = parsed.as_ref().and_then(|v| v.get("complete")).and_then(Value::as_bool);
                let probability = parsed
                    .as_ref()
                    .and_then(|v| v.get("probability"))
                    .and_then(Value::as_f64)
                    .filter(|p| p.is_finite());
                match (complete, probability) {
                    (Some(c), Some(p)) => (200, json!({"complete": c, "probability": p})),
                    _ => fallback(),
                }
            }
        }
    }

    /// `console.voice_stt_keep_turns`, 20 when unset. `None` when the settings cannot be read or
    /// the value is not a count: that is neither 0 nor the default, so nothing is written or deleted.
    fn voice_keep_turns(&self) -> Option<u64> {
        match self.settings.try_foreign("console.voice_stt_keep_turns").ok()? {
            None => Some(VOICE_STT_DEFAULT_KEEP_TURNS),
            Some(value) => value.as_u64().map(|n| n.min(VOICE_STT_MAX_KEEP_TURNS)),
        }
    }

    /// Hold `<state>/console/voice-turns/` to the newest `console.voice_stt_keep_turns` recordings
    /// (0 removes them all). Run at console start, at every voice request and after a kept turn.
    /// Only names [`recording_stem`] takes are removed, no link is followed to reach the folder,
    /// and every failure is swallowed: no request fails over it.
    pub fn sweep_voice_recordings(&self) {
        let Some(keep) = self.voice_keep_turns() else { return };
        let Some(turns) = recordings(&self.store.global_dir) else { return };
        let Ok(names) = turns.list_names() else { return };
        let is_regular = |name: &OsStr| turns.stat_child(name).is_ok_and(|st| st.mode & 0o170000 == 0o100000);
        // Stems sort chronologically (zero-padded nanos then seq): the first are the oldest.
        // Only regular files count toward `keep` and only regular files are unlinked; symlinks and subdirs stay.
        let stems: BTreeSet<&str> = names
            .iter()
            .filter_map(|n| {
                let stem = recording_stem(n.to_str()?)?;
                is_regular(n).then_some(stem)
            })
            .collect();
        for stem in stems.iter().take(stems.len().saturating_sub(keep as usize)) {
            unlink_recording(&turns, stem);
        }
    }

    fn persist_voice_turn(&self, audio: &[u8], media: &str, meta: &VoiceTurnMeta, ear: Duration, status: u16, body: &Value) -> Option<String> {
        let keep_failed = || self.settings.foreign("console.voice_stt_keep_failed").and_then(|v| v.as_bool()) == Some(true);
        // Heard while she speaks, to learn whether it is him (reason "listen"): the turn itself comes later, whole.
        if meta.end_reason == "listen" || status == 503 || (status != 200 && !keep_failed()) || matches!(self.voice_keep_turns(), None | Some(0)) {
            return None;
        }
        let root = std::path::absolute(&self.store.global_dir).and_then(|p| HeldDirectory::open(&p)).ok()?;
        let console_dir = root.open_or_create_dir_child(OsStr::new("console")).ok()?;
        let turns = console_dir.open_or_create_dir_child(OsStr::new("voice-turns")).ok()?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let seq = self.voice_turn_seq.fetch_add(1, Ordering::Relaxed);
        let stem = format!("{nanos:032}-{seq:06}");
        let sidecar = json!({
            "ts": fleetd_infra::time::UtcTimestamp::now().map(|t| t.to_string()).unwrap_or_default(),
            "content_type": media,
            "bytes": audio.len(),
            "body_ms": meta.body_ms,
            "ear_ms": ear.as_millis() as u64,
            "preroll_ms": meta.preroll_ms,
            "speech_ms": meta.speech_ms,
            "silence_ms": meta.silence_ms,
            "end_reason": meta.end_reason,
            "page": meta.page,
            "status": status,
            "transcript": body.get("transcript"),
            "error": body.get("error"),
        });
        if turns
            .replace_atomic(OsStr::new(&format!("{stem}.{}", if media.eq_ignore_ascii_case("audio/ogg") { "ogg" } else { "wav" })), audio, ReplaceOptions { mode: 0o600 })
            .is_err()
        {
            return None;
        }
        let _ = turns.replace_atomic(
            OsStr::new(&format!("{stem}.json")),
            sidecar.to_string().as_bytes(),
            ReplaceOptions { mode: 0o600 },
        );
        self.sweep_voice_recordings();
        Some(stem)
    }
}

/// What [`ChatPage::tile_summary`] says, of one store and its hold.
fn tile_of(store: &ChatStore, rows: &RoomRows, shared: Option<(&shared::Rooms, Vec<String>)>, shown: usize) -> Value {
    let (listed, mut not_indexed) = partial_rooms(store, false);
    let configured = shared.as_ref().map(|(rooms, _)| rooms.configured()).unwrap_or_default();
    let (shared, unread) = shared.map(|(rooms, names)| rooms.listed(&names)).unwrap_or_default();
    not_indexed += unread;
    let now = now_s();
    let age = |at: f64| (now - at).max(0.0) as i64;
    let mut total_rows = 0usize;
    let mut room_count = shared.len();
    let mut order: Vec<((bool, i64), &str, Option<i64>)> = shared.iter().map(|r| (r["title"].as_str().unwrap_or(""), r["age_s"].as_i64())).map(|(title, age_s)| ((age_s.is_none(), age_s.unwrap_or(i64::MAX)), title, age_s)).collect();
    for name in listed.iter().filter(|name| !configured.contains(name.as_str()) && !shared.iter().any(|r| r["room"] == name.as_str())) {
        let (src, mtime) = rows.get(store, name);
        let readable = !src.is_unreadable();
        let total = readable.then(|| src.total());
        not_indexed += usize::from(total.is_none());
        total_rows += total.unwrap_or(0);
        if readable && src.spoken.is_none() { continue; }
        room_count += 1;
        let age_s = mtime.map(age);
        let spoke_s = src
            .spoken
            .as_ref()
            .and_then(|r| fleetd_infra::time::parse_ts_epoch(r.get("ts")?.as_str()?))
            .map(age);
        order.push(((spoke_s.is_none(), spoke_s.or(age_s).unwrap_or(i64::MAX)), name.as_str(), age_s));
    }
    order.sort_by_key(|(k, _, _)| *k);
    order.truncate(shown);
    let newest = order
        .into_iter()
        .find_map(|(_, room, age_s)| age_s.map(|age_s| json!({"room": room, "age_s": age_s})))
        .unwrap_or(Value::Null);
    json!({"rooms": room_count, "rows": total_rows, "not_indexed": not_indexed, "newest": newest})
}

/// The recordings a message names as the sound of its words (`sounds`): stems this console gives, and no more than one turn has.
fn named_recordings(payload: &Map<String, Value>) -> Vec<String> {
    let named = payload.get("sounds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    named.filter(|name| recording_stem(&format!("{name}.json")) == Some(name)).take(VOICE_TURN_MAX_SOUNDS).map(str::to_owned).collect()
}

/// Delete these recordings of `<state>/console/voice-turns/`, and no other.
fn drop_recordings(state: &Path, stems: &[String]) {
    let Some(turns) = recordings(state) else { return };
    stems.iter().for_each(|stem| unlink_recording(&turns, stem));
}

fn unlink_recording(turns: &HeldDirectory, stem: &str) {
    for ext in ["wav", "ogg", "json"] {
        let name = format!("{stem}.{ext}");
        let name = OsStr::new(&name);
        if turns.stat_child(name).is_ok_and(|st| st.mode & 0o170000 == 0o100000) {
            if let Err(e) = turns.unlink_child(name, false) {
                eprintln!("fleetd-console: a recording was not deleted: {e}");
            }
        }
    }
}

/// The folder of the recordings, reached over no link; None: there is none.
fn recordings(state: &Path) -> Option<HeldDirectory> {
    let root = HeldDirectory::open(&std::path::absolute(state).ok()?).ok()?;
    root.open_dir_child(OsStr::new("console")).ok()?.open_dir_child(OsStr::new("voice-turns")).ok()
}

/// The stem of a recording this console wrote, `<digits>-<digits>` and `.ogg`, `.wav` or `.json`; any other name is not ours.
fn recording_stem(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    let (nanos, seq) = stem.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (matches!(ext, "wav" | "ogg" | "json") && digits(nanos) && digits(seq)).then_some(stem)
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

use fleetd_infra::time::now_epoch as now_s;

fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) { out.push(b as char); } else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

/// What a room holds for him: the unread words that name him. How much agents wrote among themselves says nothing to him.
fn for_you_pill(got: &Value) -> String {
    match got["mentions"].as_u64().unwrap_or(0) { 0 => String::new(), n => format!(r#" <span class="pill bad">@you {n}</span>"#) }
}

/// What is new for him in a private lane ([`lane_new`]); past 99 a count is only "many".
fn lane_pill(got: &Value) -> String {
    match got["unread"].as_u64().unwrap_or(0) {
        0 => String::new(),
        n if n > 99 || truthy(got.get("more")) => r#" <span class="pill">99+ new</span>"#.to_owned(),
        n => format!(r#" <span class="pill">{n} new</span>"#),
    }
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

pub(crate) fn split_line(line: &str) -> Option<(&str, &str, &str, &str)> {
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

/// Row `i` of a room as [`split_line`] parts it. A shared room says beside each row who speaks: there a name may be two words.
fn part_of(room: &Value, i: usize) -> Option<(&str, &str, &str, &str)> {
    let line = room["lines"][i].as_str()?;
    let Some(who) = room["who"][i].as_str() else { return split_line(line) };
    let (stamp, rest) = split_stamp(line, true)?;
    Some(("", stamp, who, rest.strip_prefix(who)?.strip_prefix(": ")?))
}

fn opt_attr(name: &str, val: Option<&str>) -> String {
    val.map_or_else(String::new, |v| format!(r#" {name}="{}""#, esc(v)))
}

/// What a drawn row is to the reader: `auto` a receipt or a service's own row, `mine` the reader's, `you` one that names them.
fn kind_of(run: &[(usize, &Row)], by: &Eyes, mine: bool) -> String {
    let row = run[0].1;
    if mine { return "mine".to_owned(); }
    if fleetd_chat::address::mentions_any(fleetd_infra::chat_lead::heard(row).unwrap_or(""), &by.names) { return "you to-owner".to_owned(); }
    if automatic(row) { "auto".to_owned() } else { String::new() }
}

/// A receipt, a reaction or a service's own row: nobody said it. What the line of a shared room says to no agent it says to the
/// people here, as that a known computer's key has changed: that stays open. So does what a person answered to a card.
pub(crate) fn automatic(row: &Row) -> bool {
    let unit = row.get("from").and_then(Value::as_str).is_some_and(|f| f.ends_with(".service"));
    truthy(row.get("react")) || !ack_ids(row).is_empty() || unit || (sender_is_machine(row) && fleetd_chat::members::own_words(row).is_none() && !(row.get("from").is_some_and(|f| f == fleetd_chat::post::RELAY) && row.get("text").and_then(Value::as_str).is_some_and(|t| !t.starts_with('@'))))
}

/// A row the console writes under his name after a press, for agents to act on, as one line in his words; None for every
/// other row. `who` and `said` are the line as read: words he typed open with their proof, so they never match a shape.
pub(crate) fn console_note(who: &str, said: &str, owners: &[String]) -> Option<String> {
    let (who, arrow) = who.split_once(" -> @").map_or((who, None), |(who, to)| (who, Some(to.trim_end_matches(" (dm)"))));
    if !owners.iter().any(|o| o.eq_ignore_ascii_case(who)) { return None; }
    let (mut to, mut text) = (arrow.into_iter().collect::<Vec<_>>(), said);
    if let Some((name, rest)) = text.strip_prefix("-> @").and_then(|t| t.split_once(" (dm): ")) { (to, text) = (vec![name], rest); }
    while let Some((name, rest)) = text.strip_prefix('@').and_then(|t| t.split_once(' ')) {
        if !to.contains(&name) { to.push(name); }
        text = rest;
    }
    let to = to.join(", ");
    if let Some(rest) = text.strip_prefix("[MELD-INVITE e:") {
        if !rest.contains("] room=") || !rest.contains(" JOIN: fleet chat ") { return None; }
        let topic = rest.split_once(" || topic: ").map(|(_, t)| format!(": {}", t.split(" || ").next().unwrap_or(t)));
        return Some(format!("You invited {to} to a meeting{}", topic.unwrap_or_default()));
    }
    if let Some(rest) = text.strip_prefix("[MELD e:") {
        let (topic, by) = rest.split_once("] PROBLEM: ")?.1.split_once(" | convener=")?;
        let by = by.split(' ').next().unwrap_or(by);
        return owners.iter().any(|o| o.eq_ignore_ascii_case(by)).then(|| format!("You opened a meeting: {topic}"));
    }
    let act = text.strip_prefix("[ACT] ");
    let card = act.unwrap_or(text);
    let (id, rest) = card.strip_prefix(WINDOW_MARK.as_str()).unwrap_or(card).strip_prefix("[decision ")?.split_once("] ")?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) { return None; }
    let bare = |title: &str| title.trim_matches(['\'', '"']).to_owned();
    if let Some(rest) = rest.strip_prefix("the owner asks ").filter(|_| act.is_some()) {
        let (title, after) = rest.split_once(" \u{2014} answer it as its seat: ")?;
        let whom = if to.is_empty() { String::new() } else { format!(" {to}") };
        return after.starts_with(&format!("fleet decide answer {id} ")).then(|| format!("You asked{whom}: {}", bare(title)));
    }
    // A title stands as Python quotes it, so its own quote mark never stands bare before ": ".
    let titled = |rest: &str| {
        let mark = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let (title, after) = rest[1..].split_once(&format!("{mark}: ")).or_else(|| {
            let (title, after) = rest[1..].split_once(&format!("{mark} (rev "))?;
            Some((title, after.split_once("): ")?.1))
        })?;
        Some((title.to_owned(), after.to_owned()))
    };
    if let Some((title, after)) = rest.strip_prefix("verdict on ").and_then(titled) {
        let (label, _) = after.split_once(" \u{2014} ")?;
        return Some(format!("You answered \u{201c}{title}\u{201d}: {label}"));
    }
    if let Some((title, after)) = rest.strip_prefix("the owner withdrew ").and_then(titled) {
        return after.contains(" \u{2014} nothing is needed of you now").then(|| format!("You withdrew: {title}"));
    }
    let (title, _) = rest.strip_prefix("the owner set your card ")?.split_once(" aside: ")?;
    Some(format!("You set a card aside: {}", bare(title)))
}

/// One row of an opened room, as `room_view`'s parallel lists hold it.
struct Msg<'a> { line: &'a str, part: Option<(&'a str, &'a str, &'a str, &'a str)>, shared: bool, away: bool, about: Option<&'a str>, under: String, ts: &'a Value, id: Option<&'a str>, foreign: Option<&'static str>, reply_to: Option<&'a str>, reacts: &'a Value, reactors: &'a Value, owner_names: &'a [String], quote: &'a Value, kind: &'a str, cut: bool, full: bool, most: usize, faces: Option<&'a Map<String, Value>>, same: bool, tone: Option<usize>, sent_from: Option<&'a str> }

/// How far back in a lane his order and its answer are looked for at each draw of the Team tab.
const ORDER_ROWS: usize = 20;
/// More than this and a message is drawn shortened, with a link that opens it in place: twelve lines on a wide page.
const LONG_CHARS: usize = 1_100;
const LONG_LINES: usize = 12;
/// The characters a page carries per message on average, so its weight does not depend on how long they are: the newest
/// messages take what they need first, and each older one keeps at least `OLD_CHARS`.
const MEAN_CHARS: usize = 600;
const OLD_CHARS: usize = 300;

static WINDOW_MARK: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| format!("[{}] ", fleetd_chat::owner_cards::WINDOW_DOOR));

impl Msg<'_> {
    fn html(&self) -> String {
        let badge = self.foreign.map_or_else(String::new, |whence| format!(r#" <span class="foreign-badge">{whence}</span>"#));
        let foreign = if self.foreign.is_some() { "foreign " } else { "" };
        let Some((_, stamp, who, text)) = self.part else {
            return format!(r#"<article class="{foreign}{}"><div class="txt">{}{badge}</div></article>"#, self.kind, esc(self.line));
        };
        // The marks a read of this console's own log puts into a line are none in a shared room: there they are words.
        let own = !self.shared;
        let mine = own && self.kind == "mine";
        let note = own.then(|| console_note(who, text, self.owner_names)).flatten();
        // The proof beside his name is for agents that read the row; his own page shows his words.
        let proof = if mine { fleetd_chat::names::TYPED_MARK } else { fleetd_chat::names::QUOTING_HEADER };
        let text = text.strip_prefix(proof).filter(|_| own).and_then(|rest| rest.split_once(')'))
            .map_or(text, |(_, words)| words.strip_prefix(':').unwrap_or(words).trim_start());
        let mark = fleetd_chat::names::PHONE_MARK;
        let said = mine.then(|| text.strip_prefix(mark)).flatten().filter(|t| [":", " \u{21b3}", " -> @"].iter().any(|next| t.starts_with(next)));
        let text = said.map_or(text, |words| words.strip_prefix(':').unwrap_or(words).trim_start());
        let when = self.ts.as_str().map_or_else(|| esc(stamp), |t| format!(r#"<time datetime="{}">{}</time>"#, esc(t), esc(stamp)));
        let (mut text, mut tags, mut quote) = (text, String::new(), String::new());
        if said.is_some() { tags = r#" <span class="pill">by phone</span>"#.into(); }
        if let (Some(from), Some(said)) = (self.quote[0].as_str(), self.quote[1].as_str()) {
            if let Some(rest) = if own { text.strip_prefix(&format!("\u{21b3}{from} \"{said}\"")) } else { Some(text) } {
                text = rest.strip_prefix(": ").filter(|_| own).unwrap_or(rest).trim_start();
                quote = format!(r#"<div class="quote"><b>{}</b> {}</div>"#, esc(from), esc(&crate::chat_image::named(said)));
            }
        }
        if let Some((_, rest)) = text.strip_prefix("-> @").filter(|_| own).and_then(|t| t.split_once(" (dm): ")) { text = rest; }
        // The door a message came through travels in its words; beside the writer's name it reads as what it is.
        let words;
        if let Some((before, after)) = mine.then(|| text.split_once(WINDOW_MARK.as_str())).flatten() {
            words = format!("{before}{after}");
            text = &words;
            tags = format!(r#" <span class="pill">{}</span>"#, fleetd_chat::owner_cards::WINDOW_DOOR);
        }
        if let Some(about) = self.about { tags.push_str(&format!(" <small>{}</small>", esc(about))); }
        if let Some(device) = self.sent_from { tags.push_str(&format!(" <small>from {}</small>", esc(device))); }
        // What the reader's check said of the row stands at its end. It is taken off first, so shortening a long message can
        // never cut away the mark that says its signature is bad.
        while let Some((rest, note)) = text.strip_suffix(']').filter(|_| own).and_then(|t| t.rsplit_once(" [")) {
            let pill = |cls: &str, word: &str| format!(r#" <span class="pill{cls}" title="{}">{word}</span>"#, esc(note));
            let mark = if note.starts_with("BAD-SIG: ") { pill(" bad", "bad signature") }
                else if note == "unsigned" { pill("", "unsigned") }
                else if note.starts_with("foreign: ") { pill(" warn", "not an agent here") }
                else if note.starts_with("display: ") { pill("", "shows another name") }
                else { break };
            tags.push_str(&mark);
            text = rest;
        }
        if let Some((rest, n)) = text.rsplit_once(" \u{21a9}").filter(|_| own).and_then(|(rest, n)| Some((rest, n.parse::<u64>().ok()?))) {
            text = rest;
            tags.push_str(&format!(r#" <button>{n} repl{}</button>"#, if n == 1 { "y" } else { "ies" }));
        }
        if self.cut { if let Some((rest, _)) = text.rsplit_once("\n\u{2026} [+") { text = rest; } }
        let (plain, verdicts) = unmarked(text);
        text = &plain;
        for word in verdicts { tags.push_str(&format!(r#" <span class="pill">verdict: {}</span>"#, esc(&word))); }
        // What is not shown is not sent either: the rest of a long message comes when it is opened.
        // A note folded under its short line is carried whole.
        let shown = text.char_indices().nth(self.most).filter(|_| note.is_none()).map_or(text.len(), |(i, _)| i);
        let cut = self.cut || (!self.full && shown < text.len());
        if !self.full { text = &text[..shown]; }
        let long = cut || text.len() > shown || (note.is_none() && text.lines().count() > LONG_LINES);
        let under = match self.reacts.as_object() {
            Some(m) if !m.is_empty() =>
                m.iter()
                    .map(|(e, n)| {
                        let who_list: Vec<&str> = self
                            .reactors
                            .get(e)
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        let mine = who_list
                            .iter()
                            .any(|w| self.owner_names.iter().any(|o| w.eq_ignore_ascii_case(o)));
                        let cls = if mine { "rx-pill mine" } else { "rx-pill" };
                        let title = if who_list.is_empty() {
                            String::new()
                        } else {
                            format!(r#" title="{}""#, esc(&who_list.join(", ")))
                        };
                        let count = match n {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        format!(
                            r#"<button type="button" class="{cls}" data-emoji="{}"{title}{}>{} {}</button>"#,
                            esc(e),
                            // A sign over there is set over there.
                            if self.away { " disabled" } else { "" },
                            esc(e),
                            esc(&count)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            _ => String::new(),
        } + &self.under;
        let under = if under.is_empty() { under } else { format!(r#"<div class="rx">{under}</div>"#) };
        let more = if long { format!(r#"<a class="whole" href="?full=1"{}>Show more</a>"#, if cut { " data-cut" } else { "" }) } else { String::new() };
        let face = self.faces.and_then(|m| m.get(who)).and_then(Value::as_str)
            .filter(|f| !f.trim().is_empty())
            .map_or_else(String::new, |f| format!(r#" <span class="face">{}</span>"#, esc(f)));
        format!(
            r#"<article class="{foreign}{}{}"{}{}{}{}><div class="meta"><b>{}</b>{face}{badge} {when}{tags}</div>{quote}{}{more}{under}</article>"#,
            self.kind, if long { " long" } else { "" }, if self.same { " data-same" } else { "" }, tone_attr(self.tone), opt_attr("data-id", self.id), opt_attr("data-reply", self.reply_to), esc(who), match note {
                Some(note) => format!(r#"<div class="txt">{}</div><details class="auto" data-t="n{}"><summary>Full text, as agents read it</summary><div class="txt">{}</div></details>"#, esc(&note), esc(self.id.unwrap_or(stamp)), esc(text)),
                // No picture kept here is meant by words from far away.
                None => format!(r#"<div class="txt">{}</div>"#, if self.away { esc(text) } else { drawn(text) }),
            }
        )
    }
}

/// A message's words for its page: a picture he sent is a small picture (console_box.js fetches it), not its address.
fn drawn(text: &str) -> String {
    crate::chat_image::pieces(text).into_iter().map(|(words, picture)| {
        let picture = match picture {
            Some("") => "[picture]".to_owned(),
            Some(name) => format!(r#"<button type="button" class="pic" data-pic="{name}">Picture</button>"#),
            None => String::new(),
        };
        esc(words) + &picture
    }).collect()
}

/// The box a signed-in person writes in: a room's, or a private lane's to its agent.
fn composer(room: &str, seat: Option<&str>, picture: bool) -> String {
    let (to, kind) = match seat {
        Some(seat) => (seat, format!(r#"data-write="dm" data-seat="{}""#, esc(seat))),
        None => (room, r#"data-write="chat""#.to_owned()),
    };
    let (to, picture) = (esc(to), if picture { crate::look_seats::PICTURE } else { "" });
    format!(r#"<form class="post" {kind} id="write"><textarea name="text" rows="1" enterkeyhint="send" placeholder="Write to {to}" aria-label="Write to {to}" title="Enter sends, Shift+Enter starts a new line"></textarea>{picture}<button>Send</button></form><p class="said" id="said" role="status"></p>"#)
}

/// A person's own row carries no seat-signature tag: the console's session is its authentication, and `[unsigned]` on
/// the message you just wrote reads as a warning about you. A seat's unsigned row keeps the tag.
fn row_untagged(line: String, run: &[(usize, &Row)], vouched: bool) -> String {
    match line.strip_suffix(" [unsigned]") {
        Some(rest) if vouched && run.len() == 1 => rest.to_owned(),
        _ => line,
    }
}

/// The creation controls on a list view, for a signed-in person alone. At desk width a room is always open, and there one
/// link leads to them: the names of all agents would weigh on every room. Room and meld creation belong on the rooms tab;
/// a private lane starts from the private tab. Seats come from the roster facts the request bound in `controls`.
fn creation_controls(data: &Value, dms: bool) -> String {
    if !truthy(data.get("write")) || truthy(data.get("person")) { return String::new(); }
    if data.get("room").is_some_and(Value::is_object) {
        let (tab, what) = if dms { ("agents", "New private message") } else { ("rooms", "New room or meeting") };
        return format!(r#"<a class="start" href="/chat?tab={tab}#start">{what}</a>"#);
    }
    let names: Vec<&str> = data["names"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let options: String = names.iter().map(|n| format!(r#"<option value="{}">@{}</option>"#, esc(n), esc(n))).collect();
    if dms {
        return format!(
            r#"<details id="start"><summary>New private message</summary><form class="mwrite" data-create-dm="dm"><p><select name="seat" required aria-label="Agent">{options}</select></p><p><input name="text" required placeholder="Write privately" aria-label="Write privately"></p><input type="hidden" name="open" value="1"><button class="button">Send</button> <output class="said"></output></form></details>"#
        );
    }
    format!(
        r#"<details id="start"><summary>New room or meeting</summary><form class="mwrite" data-create-room="chat/open"><p><input name="room" required maxlength="64" pattern="[#]?[A-Za-z0-9][A-Za-z0-9._\-]*" placeholder="room-name" aria-label="Room name"></p><p><input name="text" required placeholder="First message" aria-label="First message"></p><button class="button">Open room</button> <output class="said"></output></form><form class="mwrite" data-create-meld="meld/open"><p><select name="seat" multiple size="4" required aria-label="Agents in the meeting">{options}</select></p><p><input name="topic" required placeholder="What should the meeting settle?" aria-label="Meeting topic"></p><button class="button">Start meeting</button> <output class="said"></output></form></details>"#
    )
}

/// Why no meeting was opened, in his words: the meeting door's own answer is written for agents.
fn meeting_refused(why: &str) -> String {
    let named = why.split_once("addressed=").and_then(|(_, rest)| rest.split_once(" pinned=")).map(|(names, _)| names);
    if let Some(names) = named {
        return format!("Your topic names {names}, not chosen for the meeting. Choose them too, or write the name without @. No meeting was opened.");
    }
    if let Some(name) = why.split_once("REFUSING broadcast token ").and_then(|(_, rest)| rest.split(' ').next()) {
        return format!("A topic cannot call {name}. Choose the agents in the list and write it without @. No meeting was opened.");
    }
    let why = why.trim_start_matches("fleet chat meld: ");
    format!("No meeting was opened. {why}").trim_end().to_owned()
}

pub fn draw(data: &Value) -> String {
    let (dms, q) = (truthy(data.get("dms")), data["q"].as_str().unwrap_or(""));
    let rooms = data["count"].as_u64().unwrap_or(0);
    let what = if dms { "private chat" } else { "room" };
    // Said only when the list is not the whole of it: rooms still being read, or a filter.
    let head = [
        match data["not_indexed"].as_u64().unwrap_or(0) { 0 => String::new(), n => format!("{n} of {rooms} {what}s not read yet") },
        if truthy(data.get("unread_only")) { "Only with something new for you".to_owned() } else { String::new() },
    ];
    let head: String = head.iter().filter(|s| !s.is_empty()).map(|s| format!(r#"<p class="stats">{s}</p>"#)).collect();
    let room = data.get("room").filter(|r| r.is_object());
    let current = room.and_then(|r| r["name"].as_str()).or_else(|| data["missing"].as_str()).unwrap_or("");
    let tab = data["tab"].as_str().unwrap_or(TABS[0].0);
    // A tab changes the list and keeps the open room, so its address names both.
    let base = room.and_then(|r| r["name"].as_str()).map_or_else(|| "/chat".to_owned(), |name| format!("/chat/{}", quote(name)));
    let form = if truthy(data.get("find")) { shared::find::form(what) } else {
        format!(r#"<form class="find"><input type="hidden" name="tab" value="{}"><input name="q" value="{}" placeholder="Find a {what}" aria-label="Find a {what}"></form>"#, esc(tab), esc(q))
    };
    // task/357: one press for the tab he has open, beside its count of new, and only for a signed-in person while
    // that tab has something new. The drawn time rides with it: the press marks up to the drawing of THIS page, no further.
    let mark_all = if truthy(data.get("write")) && data["tabs_new"][tab].as_u64().unwrap_or(0) > 0 {
        format!(r#" <button type="button" class="markall" data-markall="chat/read" data-tab="{tab}" data-drawn="{}">Mark all as seen</button>"#, crate::voice_call::now_epoch_ms())
    } else { String::new() };
    let strip: String = TABS.iter().map(|(key, label)| {
        let href = format!("{base}?tab={key}");
        let counted = data["tabs"][*key].as_u64().unwrap_or(0);
        let new = match data["lanes_new"].as_u64().unwrap_or(0) { n if n > 0 && *key == "agents" => format!(" <b>new in {n} chat{}</b>", if n == 1 { "" } else { "s" }), _ => String::new() };
        format!(
            r#"<a class="pill{}" href="{}"{}>{label} <small>{counted}{}</small>{new}</a>"#,
            if *key == tab { " ok" } else { "" }, esc(&href), if *key == tab { r#" aria-current="page""# } else { "" },
            match *key { "agents" => if counted == 1 { " chat" } else { " chats" }, "quiet" => if counted == 1 { " room" } else { " rooms" }, _ => "" }
        )
    }).collect();
    let lanes = format!(r#"<div class="chips tabs">{strip}{mark_all}</div>"#);
    // A search, or "only what is new", looks in every room; without one the list is its tab's. A room that names the
    // reader is on the Rooms tab too, whatever it is.
    let wide = !dms && (!q.is_empty() || truthy(data.get("unread_only")));
    let (mut items, mut auto, mut parts, mut drawn) = (String::new(), Vec::new(), Vec::new(), 0u64);
    let owners: Vec<String> = data["owner_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    for row in data["rooms"].as_array().into_iter().flatten() {
        let (name, group) = (row["room"].as_str().unwrap_or(""), row["group"].as_str().unwrap_or(""));
        let here = tab_of(group) == tab;
        drawn += u64::from(here || wide);
        if !(dms || wide || here || (tab == TABS[0].0 && row["for_you"]["mentions"].as_u64().unwrap_or(0) > 0)) { continue; }
        let age = row["spoke_s"].as_i64().or(row["age_s"].as_i64());
        let pill = row.get("lane_new").map_or_else(|| for_you_pill(&row["for_you"]), lane_pill);
        // The agent's newest answer and its age, where this draw may show it; an answer it gave in the lane since is newer.
        let answer = answer_line(row).filter(|(_, since)| row["lane_new"]["unread"].as_u64().unwrap_or(0) == 0 || age.is_none_or(|lane| *since <= lane));
        let (words, class, age) = match answer {
            Some((words, since)) => (words, "rl ans", Some(since)),
            None => {
                let last = row["spoke"].as_str().or(row["last"].as_str()).map(strip_stamp).unwrap_or("").trim_end_matches(" [unsigned]");
                let note = last.split_once(": ").and_then(|(who, said)| console_note(who, said, &owners));
                (preview(note.as_deref().unwrap_or(last)), "rl", age)
            }
        };
        let item = format!(
            r#"<a href="/chat/{}"{}><span class="rn">{}<small>{}</small>{pill}</span><span class="{class}">{}</span></a>"#,
            quote(name), if name == current { r#" class="on""# } else { "" }, esc(&shown(row).map_or_else(|| room_words(name), str::to_owned)), age.map_or_else(|| if row["title"].is_string() || row["rows"] == 0 { String::new() } else { "?".to_owned() }, ago_words),
            esc(&words)
        );
        if truthy(row.get("part")) { parts.push(item); }
        else if group == "auto" && !wide { auto.push(item); } else { items.push_str(&item); }
    }
    if !auto.is_empty() { items.push_str(&format!(r#"<p class="stats">Only automatic messages</p>{}"#, auto.concat())); }
    if !parts.is_empty() {
        items.push_str(&format!(r#"<details{}><summary>Parts of fleet, and agents that left <small>{}</small></summary>{}</details>"#, if q.is_empty() { "" } else { " open" }, parts.len(), parts.concat()));
    }
    let total = if wide || dms { data["matched"].as_u64().unwrap_or(0) } else { data["tabs"][tab].as_u64().unwrap_or(0) };
    let kind = match tab { _ if wide => "rooms", "agents" => "private chats", "melds" => "meetings", "quiet" => "quiet rooms", _ => "live rooms" };
    if items.is_empty() {
        items = format!(r#"<p class="stats">{}</p>"#, if q.is_empty() { format!("No {kind} now.") } else { format!("No {what} is called that.") });
    }
    let more = if total > drawn {
        format!(r#"<a class="more" href="?tab={}&amp;all=1&amp;q={}">All {total} {kind}</a>"#, esc(tab), quote(q))
    } else { String::new() };
    let pane = if let Some(missing) = data["missing"].as_str() {
        // One word for a room that is not there and for one that is shared without him.
        let open = if data["let_in"] == false { ", or you are not let in" } else { "" };
        format!(r#"<section class="room empty"><p class="notice warn"><a class="back" href="/chat?tab=rooms">Rooms</a> No room named {}{open}.</p></section>"#, esc(missing))
    } else if let Some(room) = room {
        room_pane(data, room)
    } else {
        // Only when every tab's count read as a number is the home empty; a count that did not read is not a zero.
        let counted: Vec<u64> = data["tabs"].as_object().into_iter().flatten().map(|(_, v)| v.as_u64().unwrap_or(u64::MAX)).collect();
        let words = if !counted.is_empty() && counted.iter().all(|&n| n == 0) { "Nobody has written here yet. Open a room on the left." } else { "Pick one on the left." };
        format!(r#"<section class="room empty"><p>{words}</p></section>"#)
    };
    // His agents come first; starting a lane with one that has none stands under them.
    items.insert_str(if dms { items.len() } else { 0 }, &creation_controls(data, dms));
    let side = format!(r#"<section class="list{}"><h1>Chat</h1>{lanes}{form}<div class="items"{}>{items}</div>{more}{head}</section>"#, if current.is_empty() { "" } else { " has-room" }, opt_attr("data-first", data["first"].as_str()));
    format!(r#"<div class="chat">{side}<div class="raildrag" id="chatrail" title="drag to resize — double-click resets"></div>{pane}</div>"#)
}

/// What a room is called where that is not its key; a shared room by its project, which a visitor reads too.
fn shown(room: &Value) -> Option<&str> { room["shown"].as_str().or_else(|| room["title"].as_str()) }

/// A room's name in words, where nothing better is at hand.
pub(crate) fn room_words(room: &str) -> String { meeting_name(room, &[]).unwrap_or_else(|| shown_name(room).to_owned()) }

/// A room as people name it: a private lane is called after its agent, without the key its file carries.
fn shown_name(room: &str) -> &str {
    let Some(lane) = agent_lane(room).strip_prefix(DM_PREFIX) else { return room; };
    lane.rsplit_once('-').filter(|(_, key)| key.len() == 8 && key.bytes().all(|b| b.is_ascii_hexdigit())).map_or(lane, |(name, _)| name)
}

/// A line without the marks that would draw it as a title, a point of a list, bold or code.
fn bare(line: &str) -> String { line.trim_start_matches(['#', '>', '-', '*', ' ']).replace("**", "").replace('`', "") }

/// The beginning of what an agent said, as one paragraph.
pub(crate) fn opening(text: &str) -> String {
    const SHOWN: usize = 200;
    let words = unmarked(text).0.lines().map(bare).collect::<Vec<_>>().join(" ");
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let short = crate::look_home::clipped(&words, SHOWN);
    // Cut between two words, so that no address stands there half.
    short.rsplit_once(' ').filter(|_| short != words).map_or(short.clone(), |(whole, _)| format!("{whole}..."))
}

/// When the agent was first shown this row, where the end of the chat's delivery record still holds it, and when that end
/// begins if more stood before it.
pub(crate) fn shown_at(store: &ChatStore, seat: &str, id: &str) -> (Option<f64>, Option<f64>) {
    const TAIL: usize = 1 << 20;
    let Ok((bytes, start)) = crate::backing::read_cached_append_tail_bytes(&fleetd_chat::delivery::delivery_log_path(store), TAIL) else { return (None, None) };
    let held = String::from_utf8_lossy(&bytes);
    let at = |row: Row| row.get("ts").and_then(epoch_secs);
    let shown = held.lines().filter(|line| line.contains(id)).filter_map(|line| parse_obj(line.as_bytes())).find(|row| row.get("row_id").is_some_and(|r| r == id) && row.get("seat").is_some_and(|s| s == seat)).and_then(at);
    (shown, held.lines().filter(|_| start > 0).find_map(|line| parse_obj(line.as_bytes())).and_then(at))
}

/// The first line of an agent's newest answer, without the marks around it, and how long ago it gave it.
pub(crate) fn answer_line(row: &Value) -> Option<(String, i64)> {
    const SHOWN: usize = 140;
    let since = (now_s() - row["said"]["at"].as_f64()?).max(0.0) as i64;
    let words = unmarked(crate::sensors::one_line(row["said"]["text"].as_str()?, row["face"].as_str().unwrap_or(""))).0;
    let line = words.lines().map(bare).find(|l| l.chars().any(char::is_alphanumeric))?;
    Some((if line.chars().count() <= SHOWN { line } else { line.chars().take(SHOWN - 1).collect::<String>().trim_end().to_owned() + "\u{2026}" }, since))
}

/// A room's last words for the list: one short line, cut here so the page does not carry what nobody sees.
fn preview(line: &str) -> String {
    const SHOWN: usize = 60;
    // In a private lane every line says whom it is to; the list says it once, as the lane's name.
    let line = line.split_once(" -> @").and_then(|(from, rest)| Some(format!("{from}: {}", rest.split_once(" (dm): ")?.1))).unwrap_or_else(|| line.to_owned());
    let line = line.split_once(": ").map_or_else(|| line.clone(), |(from, said)| format!("{}: {}", from.split(fleetd_chat::names::QUOTING_HEADER).next().unwrap_or(from).trim_end(), unmarked(said).0));
    let words = crate::chat_image::named(&line).split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() <= SHOWN { words } else { words.chars().take(SHOWN - 1).collect::<String>().trim_end().to_owned() + "\u{2026}" }
}

/// The opened room's rows, oldest first: a run of automatic ones is one folded line, so people's words stand out.
/// In an agent's lane they stand in `talk` by their time: what he wrote here is as much his words to it as what he typed to it.
fn rows_html(room: &Value, total: u64, tones: &HashMap<&str, usize>, may: bool, mut talk: Talk<'_>) -> String {
    let null = Value::Null;
    let at = |k: &str, i: usize| room[k].as_array().and_then(|a| a.get(i)).unwrap_or(&null);
    let owner_names: Vec<String> = room["owner_names"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let lines = room["lines"].as_array().map_or(&[][..], Vec::as_slice);
    let new_at = room["new_at"].as_u64().map(|n| n as usize).filter(|&p| p > 0 || total > lines.len() as u64);
    let (mut out, mut auto) = (String::new(), Vec::<(&str, String)>::new());
    let flush = |auto: &mut Vec<(&str, String)>, out: &mut String| {
        if auto.is_empty() { return; }
        let who: BTreeSet<&str> = auto.iter().map(|(w, _)| *w).collect();
        let n = auto.len();
        out.push_str(&format!(
            r#"<details class="auto"><summary>{n} automatic message{} <small>from {}</small></summary>{}</details>"#,
            if n == 1 { "" } else { "s" }, esc(&who.into_iter().collect::<Vec<_>>().join(", ")), auto.drain(..).map(|(_, h)| h).collect::<String>()
        ));
    };
    let mut before = "";
    let (mut most, mut left) = (vec![OLD_CHARS; lines.len()], MEAN_CHARS * lines.len());
    for (i, line) in lines.iter().enumerate().rev() {
        most[i] = left.saturating_sub(i * OLD_CHARS).clamp(OLD_CHARS, LONG_CHARS);
        left = left.saturating_sub(line.as_str().unwrap_or("").chars().count().min(most[i]));
    }
    let mut slot = None;
    for (i, line) in lines.iter().enumerate() {
        let when = at("ts", i).as_str().and_then(fleetd_infra::time::parse_ts_epoch);
        let here = when.map_or(slot, |t| talk.slot(t)).max(slot);
        if here != slot {
            if slot.is_none() { flush(&mut auto, &mut out); }
            (slot, before) = (here, "");
        }
        if new_at == Some(i) {
            if slot.is_none() { flush(&mut auto, &mut out); }
            before = "";
            let earlier = match room["new_earlier"].as_u64().unwrap_or(0) { 0 => String::new(), n => format!(", with {n} earlier ones not shown") };
            let new = format!(r#"<p class="new" id="new">New since you last looked{earlier}</p>"#);
            match slot { Some(k) => { talk.exchanges[k].rows.push_str(&new); talk.new_in = slot; } None => out.push_str(&new) }
        }
        let faces = room.get("faces").and_then(Value::as_object);
        let part = part_of(room, i);
        let who = part.map_or("", |(_, _, who, _)| who);
        let msg = Msg {
            part, shared: truthy(room.get("shared")), away: room["away"].is_object(), about: at("about", i).as_str(), under: shared::under_html(at("under", i), may),
            same: !who.is_empty() && who == before,
            tone: tones.get(who).copied(),
            line: line.as_str().unwrap_or(""), ts: at("ts", i), id: at("ids", i).as_str(), foreign: truthy(Some(at("foreign", i))).then(|| match at("foreign", i).as_str() { Some("visitor") => "visitor", Some(PERSON) => "signed in", _ => "another fleet" }),
            reply_to: at("reply_to", i).as_str(), reacts: at("reacts", i), reactors: at("reactors", i), owner_names: &owner_names, quote: at("quotes", i), kind: at("kinds", i).as_str().unwrap_or(""), cut: truthy(Some(at("cut", i))),
            full: truthy(room.get("full")), most: most[i], faces, sent_from: at("sent_from", i).as_str(),
        };
        if let Some(k) = slot {
            let one = &mut talk.exchanges[k];
            match msg.kind {
                "auto" => one.programs.push(msg.html()),
                "mine" => one.asks.push((when.unwrap_or(one.begin), msg.html())),
                _ => one.rows.push_str(&msg.html()),
            }
            before = if msg.kind == "auto" || msg.kind == "mine" { "" } else { who };
        } else if msg.kind == "auto" {
            auto.push((who, msg.html()));
            before = "";
        } else {
            flush(&mut auto, &mut out);
            out.push_str(&msg.html());
            before = who;
        }
    }
    flush(&mut auto, &mut out);
    out.push_str(&talk.html());
    out
}

/// The marks agents write around their words, a line that starts with `<say>` or `<verdict re="…" is="fix">` and one that ends
/// with their closing half, taken off; and what each verdict is. A mark inside a sentence is somebody's words and stays.
pub(crate) fn unmarked(text: &str) -> (std::borrow::Cow<'_, str>, Vec<String>) {
    if !["<say>", "</say>", "<verdict ", "</verdict>"].iter().any(|m| text.contains(m)) { return (text.into(), Vec::new()); }
    let (mut kept, mut verdicts) = (Vec::new(), Vec::new());
    for line in text.split('\n') {
        let mut l = line;
        loop {
            if let Some(rest) = l.strip_prefix("<say>") { l = rest; }
            else if let Some((mark, rest)) = l.strip_prefix("<verdict ").and_then(|r| r.split_once('>')) {
                if let Some(word) = mark.split_once("is=\"").and_then(|(_, r)| r.split('"').next()) { verdicts.push(word.to_owned()); }
                l = rest;
            }
            else if let Some(rest) = l.trim_end().strip_suffix("</say>").or_else(|| l.trim_end().strip_suffix("</verdict>")) { l = rest; }
            else { break; }
        }
        // A line that held nothing but marks goes with them.
        if l == line || !l.trim().is_empty() { kept.push(l); }
    }
    (kept.join("\n").into(), verdicts)
}

fn tone_attr(tone: Option<usize>) -> String { tone.map_or_else(String::new, |t| format!(r#" data-tone="{t}""#)) }

/// Each speaker's colour in this room, which console_chat.css gives one of the chart series': the same by name in every
/// room, except that two speakers here share one only when none is free. The last two are the nearest to others, so no
/// name starts on them.
fn tones(room: &Value) -> HashMap<&str, usize> {
    const ALL: usize = 7;
    let speakers: BTreeSet<&str> = room["kinds"].as_array().into_iter().flatten().enumerate()
        .filter(|(_, kind)| !matches!(kind.as_str(), Some("auto" | "mine")))
        .filter_map(|(i, _)| part_of(room, i).map(|(_, _, who, _)| who)).collect();
    let (mut got, mut taken) = (HashMap::new(), [false; ALL]);
    for who in speakers {
        let h = who.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
        let own = (h ^ (h >> 16)) as usize % (ALL - 2);
        let tone = if taken[own] { (0..ALL).find(|&t| !taken[t]).unwrap_or(own) } else { own };
        taken[tone] = true;
        got.insert(who, tone);
    }
    got
}

/// Whose doings the side column asks for; none of a shared room, whose agents may bear the name of another one here.
pub(crate) fn speakers(room: &Value) -> BTreeSet<String> { if truthy(room.get("shared")) { return BTreeSet::new(); } tones(room).into_keys().map(str::to_owned).collect() }

const SIDE_PEOPLE: usize = 12;

/// What a wide window shows beside the room: the messages to the reader that they have not answered, and what each speaker
/// does now, as the Agents page has it (`room.doing`, crate::http add_doing). Narrow windows hide it.
fn side_column(room: &Value, tones: &HashMap<&str, usize>) -> String {
    if truthy(room.get("shared")) { return String::new(); }
    let null = Value::Null;
    let at = |k: &str, i: usize| room[k].as_array().and_then(|a| a.get(i)).unwrap_or(&null);
    let (mut asks, mut people) = (Vec::<(usize, &str)>::new(), Vec::<(usize, &str)>::new());
    let lines = room["lines"].as_array().map_or(&[][..], Vec::as_slice);
    let part = |i: usize| split_line(lines[i].as_str().unwrap_or(""));
    for i in 0..lines.len() {
        let Some((_, _, who, text)) = part(i) else { continue };
        match at("kinds", i).as_str().unwrap_or("") {
            "auto" => continue,
            // Their answer settles the asks of whom it answers or names; one that names nobody settles all before it.
            "mine" => {
                let to = at("reply_to", i).as_str().and_then(|id| (0..i).find(|&j| at("ids", j).as_str() == Some(id))).and_then(part).map(|p| p.2);
                let named: Vec<&str> = asks.iter().map(|a| a.1).filter(|w| to == Some(*w) || text.contains(&format!("@{w}"))).collect();
                asks.retain(|a| !(named.is_empty() || named.contains(&a.1)));
                continue;
            }
            "" => {}
            _ => asks.push((i, who)),
        }
        people.retain(|p| p.1 != who);
        people.push((i, who));
    }
    if people.is_empty() { return String::new(); }
    let when = |i: usize| {
        let stamp = part(i).map_or("", |p| p.1);
        at("ts", i).as_str().map_or_else(|| esc(stamp), |t| format!(r#"<time datetime="{}">{}</time>"#, esc(t), esc(stamp)))
    };
    let to = |i: usize| opt_attr("data-to", at("ids", i).as_str());
    let tone = |who: &str| tone_attr(tones.get(who).copied());
    let face = |who: &str| room["faces"][who].as_str().map_or_else(String::new, |f| format!(r#" <span class="face">{}</span>"#, esc(f)));
    let ask = |&(i, who): &(usize, &str)| {
        let words = part(i).map_or("", |p| p.3);
        let words = unmarked(words.strip_suffix(" [unsigned]").unwrap_or(words)).0.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(r##"<a class="who"{} href="#"{}><span class="rn"><b>{}</b>{}<small>{}</small></span><span class="rl">{}</span></a>"##, tone(who), to(i), esc(who), face(who), when(i), esc(&words))
    };
    // No page of an agent is open to another person, nor what it does.
    let guest = truthy(room.get("guest"));
    let person = |&(i, who): &(usize, &str)| {
        if guest { return format!(r##"<div class="who"{}><span class="rn"><b>{}</b>{}</span><a class="at" href="#"{}>last wrote {}</a></div>"##, tone(who), esc(who), face(who), to(i), when(i)); }
        let now = &room["doing"][who];
        let text = |k: &str| now[k].as_str().unwrap_or(if k == "state" && room["doing"].is_object() { "not on the Agents page" } else { "" });
        let part = |k: &str, cls: &str| if text(k).is_empty() { String::new() } else { format!(r#"<span class="rl {cls}">{}</span>"#, esc(text(k))) };
        format!(
            r##"<div class="who"{}><span class="rn"><a class="n" href="/seats?seat={}"><b>{}</b></a>{}<small class="{}">{}</small></span>{}<span class="rl">{}</span>{}<a class="at" href="#"{}>last wrote {}</a></div>"##,
            tone(who), quote(who), esc(who), face(who), esc(text("tone")), esc(text("state")), part("stuck", "bad"),
            // Drawn by the Agents page's own code, links and all.
            text("doing"), part("said", "say"), to(i), when(i)
        )
    };
    let waiting = if asks.is_empty() { String::new() } else { format!("<section><h3>To you, no answer yet</h3>{}</section>", asks.iter().rev().map(ask).collect::<String>()) };
    let note = room["doing_note"].as_str().map_or_else(String::new, |n| format!(" <small>{}</small>", esc(n)));
    let doing: String = people.iter().rev().take(SIDE_PEOPLE).map(person).collect();
    let head = if guest { "Who wrote here" } else { "What they do now" };
    format!(r#"<aside class="side">{waiting}<section><h3>{head}{note}</h3>{doing}</section></aside>"#)
}

/// One exchange of a lane: the words to the agent, and its last answer to them. What stands between is folded, but for the rows
/// of the lane's own file that are neither his nor a program's.
#[derive(Default)]
struct Exchange<'a> { begin: f64, asks: Vec<(f64, String)>, said: Vec<&'a Value>, unread: u64, programs: Vec<String>, rows: String }

/// A lane as a conversation: the last exchanges of the agent whose lane it is, from its own session and from the lane's file,
/// oldest first. `why` stands in their place when there are none to show.
#[derive(Default)]
struct Talk<'a> { seat: &'a str, exchanges: Vec<Exchange<'a>>, earlier: bool, why: String, new_in: Option<usize> }

/// A remark this old is no sign that the agent works now: its longest tools answer within it.
const WORKING_S: f64 = 900.0;

/// One turn of a lane. `time` is set in the reader's own zone, as every other time of the page (console.js settle).
fn turn_card(class: &str, who: &str, label: &str, turn: &Value, clip: bool, more: &str) -> String {
    let text = turn["text"].as_str().unwrap_or("");
    let long = clip && (text.len() > LONG_CHARS || text.lines().count() > LONG_LINES);
    let time = turn["at"].as_f64().and_then(|at| fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0))
        .map_or_else(|| "at a time that did not read".to_owned(), |t| format!(r#"<time datetime="{t}"></time>"#));
    let picture = match turn["pictures"].as_u64().unwrap_or(0) { 0 => String::new(), 1 => ", with a picture".to_owned(), n => format!(", with {n} pictures") };
    let who = if who.is_empty() { String::new() } else { format!("<b>{}</b> ", esc(who)) };
    let cut = if truthy(turn.get("cut")) { "<small>Only its first part is here.</small>" } else { "" };
    format!(
        r##"<article class="turn{class}{}" data-t="{}{}"><div class="meta">{who}{label} {time}{picture}</div><div class="txt">{}</div>{}{cut}{more}</article>"##,
        if long { " long" } else { "" }, turn["kind"].as_str().unwrap_or(""), turn["at"], drawn(text), if long { r##"<a class="whole" href="#">Show more</a>"## } else { "" }
    )
}

/// The words a person typed stand under his own name, the words a program typed say whose kind they are, and only what the
/// agent said in its own session carries its name: a label that names the wrong speaker is worse than no label. `by` is
/// the kind the transcript itself names for the record (crate::sensors).
fn asked_card(turn: &Value) -> String {
    let (label, edge) = match turn["by"].as_str().unwrap_or("prompt") {
        "human" => ("You, typed in its terminal,", " mine"),
        "peer" => ("a program typed,", " foreign"),
        _ => ("a prompt typed to it,", " foreign"),
    };
    turn_card(&format!("{edge} asked typed"), "", label, turn, true, "")
}

const REPLY: &str = r#" <button type="button" class="reply">Reply</button>"#;

impl<'a> Talk<'a> {
    fn of(room: &'a Value, data: &Value) -> Self {
        let (Some(seat), Some(said)) = (room["seat"].as_str(), room.get("said")) else { return Self::default() };
        let mut talk = Self { seat, ..Self::default() };
        let Some(turns) = said["turns"].as_array() else {
            let why = esc(said["why"].as_str().unwrap_or("its words were not read"));
            // An agent that has said nothing yet or lately is no fault to explain to him (crate::sensors::no_words).
            let said = if why.starts_with("it wrote no words") { ": no answer to show yet.".to_owned() } else { format!(" newest answer in its own session: not shown, {why}") };
            talk.why = format!(r#"<article class="answer"><div class="meta"><b>{}</b>{said}</div></article>"#, esc(seat));
            return talk;
        };
        // console.chat_exchanges says how many exchanges stand here: 0 takes the page back to the newest answer alone.
        let most = data["exchanges"].as_u64().unwrap_or(5) as usize;
        if most == 0 {
            talk.why = turn_card(" answer", seat, "", said, false, REPLY);
            return talk;
        }
        // His own rows of the lane open an exchange as his words in the session do.
        let mine = room["lines"].as_array().map_or(0, Vec::len);
        let mine = (0..mine).filter(|&i| room["kinds"][i] == "mine").filter_map(|i| Some((fleetd_infra::time::parse_ts_epoch(room["ts"][i].as_str()?)?, None)));
        let mut last = turns.iter().rev().find_map(|t| t["at"].as_f64()).unwrap_or(0.0);
        let first = last;
        // The session's own order stands, whatever its clock did.
        let mut all: Vec<(f64, Option<&Value>)> = turns.iter().rev().map(|t| { last = t["at"].as_f64().map_or(last, |at| at.max(last)); (last, Some(t)) }).collect();
        all.extend(mine.filter(|(t, _)| *t >= first));
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut list: Vec<Exchange> = Vec::new();
        for (t, turn) in all {
            let opens = turn.is_none_or(crate::sensors::opens);
            if list.last().is_none_or(|e| opens && !e.said.is_empty()) { list.push(Exchange { begin: t, ..Exchange::default() }); }
            let Some((now, turn)) = list.last_mut().zip(turn) else { continue };
            match turn["kind"].as_str() {
                Some("said") => now.said.push(turn),
                Some("more") => now.unread += turn["n"].as_u64().unwrap_or(0),
                _ if opens => now.asks.push((t, asked_card(turn))),
                _ => now.programs.push(asked_card(turn)),
            }
        }
        talk.earlier = truthy(said.get("turns_earlier")) || list.len() > most;
        talk.exchanges = list.split_off(list.len().saturating_sub(most));
        talk
    }

    /// The exchange a row of the lane written at `t` belongs to; None for one older than them all.
    fn slot(&self, t: f64) -> Option<usize> { self.exchanges.iter().rposition(|e| t >= e.begin) }

    /// One exchange. The newest one with words of the agent keeps the Reply; one that stands open carries its answer whole.
    fn exchange(&self, k: usize, newest: bool, open: bool) -> String {
        let Exchange { begin, asks, said, unread, programs, rows } = &self.exchanges[k];
        let mut asks: Vec<&(f64, String)> = asks.iter().collect();
        asks.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut out: String = asks.iter().map(|(_, html)| html.as_str()).collect();
        let s = |n: u64| if n == 1 { "" } else { "s" };
        if !programs.is_empty() {
            let n = programs.len() as u64;
            out.push_str(&format!(r#"<details class="auto" data-t="p{begin}"><summary>{n} message{} from programs</summary>{}</details>"#, s(n), programs.concat()));
        }
        let Some((answer, remarks)) = said.split_last() else { return out + rows };
        let n = remarks.len() as u64 + unread;
        if n > 0 && remarks.is_empty() {
            out.push_str(&format!(r#"<p class="turns-note">{n} remark{} while working</p>"#, s(n)));
        } else if n > 0 {
            let more = if *unread > 0 { format!(r#"<p class="turns-note">{unread} earlier one{} not shown.</p>"#, if *unread == 1 { " is" } else { "s are" }) } else { String::new() };
            out.push_str(&format!(r#"<details class="turns" data-t="r{begin}"><summary>{n} remark{} while working</summary>{more}{}</details>"#, s(n),
                remarks.iter().map(|t| turn_card("", self.seat, "", t, true, "")).collect::<String>()));
        }
        out.push_str(rows);
        let going = truthy(answer.get("going"));
        let (class, label) = match () {
            _ if newest && going && now_s() - answer["at"].as_f64().unwrap_or(0.0) < WORKING_S => (" now", "working now,"),
            _ if going => ("", "its last remark,"),
            _ => (" last", if newest { "newest answer," } else { "" }),
        };
        out.push_str(&turn_card(class, self.seat, label, answer, !open, if newest { REPLY } else { "" }));
        out
    }

    /// The newest exchange stands at the foot, beside the box, with the one before it while it has no answer yet; the earlier
    /// ones are one press away, open when something new to him is among them.
    fn html(&self) -> String {
        let Some(end) = self.exchanges.len().checked_sub(1) else { return self.why.clone() };
        let newest = self.exchanges.iter().rposition(|e| !e.said.is_empty()).unwrap_or(end);
        let from = self.exchanges.iter().rposition(|e| e.said.last().is_some_and(|t| !truthy(t.get("going")))).unwrap_or(newest);
        let draw = |k: usize, open: bool| self.exchange(k, k == newest, open);
        let note = if self.earlier { r#"<p class="turns-note">Older ones are in its own session.</p>"# } else { "" };
        let earlier = if from == 0 { String::new() } else {
            format!(r#"<details class="earlier" data-t="e"{}><summary>Earlier <small>{from} exchange{}</small></summary>{note}{}</details>"#,
                if self.new_in.is_some_and(|k| k < from) { " open" } else { "" }, if from == 1 { "" } else { "s" }, (0..from).map(|k| draw(k, false)).collect::<String>())
        };
        format!(r#"<section class="exchanges">{earlier}{}</section>"#, (from..=end).map(|k| draw(k, true)).collect::<String>())
    }
}

fn room_pane(data: &Value, room: &Value) -> String {
    let (name, total, last) = (room["name"].as_str().unwrap_or(""), room["total"].as_u64().unwrap_or(0), room["last"].as_u64().unwrap_or(0));
    let tones = tones(room);
    let shared = truthy(room.get("shared"));
    // An approved window reads a shared room and does not speak for him there.
    let may_write = truthy(data.get("write")) && !(shared && truthy(data.get("window")));
    // Another person may be let in to read alone, and marks what he read.
    let speaks = may_write && !truthy(room.get("reads_only"));
    // A room whose home is far away is read here, by whoever has these pages open as him, and written in over there.
    let there = shared::there_html(&room["away"]).filter(|_| truthy(data.get("write")) || truthy(data.get("window")));
    let body = if let Some(why) = room["not_read_why"].as_str() {
        format!(r#"<p class="notice">{}</p>"#, esc(why))
    } else if shared && truthy(room.get("not_read")) {
        r#"<p class="notice">The room did not answer. Reload the page in a moment.</p>"#.to_owned()
    } else if truthy(room.get("not_read")) {
        format!(
            r#"<p class="notice">The room can't be read yet; it shows here once it can (<a href="/health">Health</a> says why).<span class="cli"> <code>fleet chat read --room {} --last 40</code> reads it whole.</span></p>"#,
            esc(name)
        )
    } else { rows_html(room, total, &tones, speaks && there.is_none(), Talk::of(room, data)) + there.as_ref().map_or("", |t| &t.late) };
    let tab = data["tab"].as_str().unwrap_or(TABS[0].0);
    // Nothing shown above it, nothing to go back from: a reader without a session gets no lines.
    let thread = room["thread"].as_str().filter(|t| !t.is_empty());
    // A friend's room begins where he was let in: it says so, or an answer to words he does not see reads as a fault.
    let begins = room["since"].as_str().filter(|_| total <= last).map_or_else(String::new, |at| format!(r#"<p class="stats">You read what was said here since <time datetime="{0}">{0}</time>.</p>"#, esc(at)));
    let older = if total > last && room["lines"].as_array().is_some_and(|l| !l.is_empty()) {
        format!(
            r#"<a class="more" data-earlier href="?last={}{}{}">Earlier messages</a>"#,
            last * 2,
            if truthy(room.get("tome")) { "&amp;tome=1" } else { "" },
            thread.map_or_else(String::new, |t| format!("&amp;thread={}", quote(t))),
        )
    } else { begins };
    let (dm, seat) = (truthy(room.get("dm")), room["seat"].as_str());
    // The change stream is for a session, as the words are.
    let live = if truthy(data.get("hidden")) { String::new() } else { format!("/chat/{}?stream=1{}", quote(name), room["said"]["read_to"].as_u64().map_or_else(String::new, |n| format!("&amp;said={n}"))) };
    let mut attrs = format!(r#" data-live="{live}" data-gen="{}""#, esc(&room["gen"].to_string()));
    if shared { attrs.push_str(" data-shared"); }
    let mut read = "";
    // Where the house rules of the project stand for him, in a room this Fleet keeps (http/visitor.rs).
    let rules = room["rules"].as_str().map_or_else(String::new, |at| format!(r#" <a href="{}">House rules</a>"#, esc(at)));
    let write = if truthy(data.get("hidden")) { r#"<p class="readonly">Sign in to read this room and write in it.</p>"#.to_owned() }
        else if let Some(there) = &there { there.write.clone() }
        else if !speaks && truthy(data.get("person")) { format!(r#"<p class="readonly">You can read here.{rules}</p>"#) }
        else if !may_write { r#"<p class="readonly">You can read this room. Sign in to write.</p>"#.to_owned() }
        else if dm && seat.is_none() { r#"<p class="readonly">No agent owns this lane now, so it only reads.</p>"#.to_owned() }
        else {
            let meeting = in_a_sentence(name).map(|title| room["shown"].as_str().map_or(title, with_the));
            composer(meeting.as_deref().or(room["title"].as_str()).unwrap_or(name), seat.filter(|_| dm), truthy(data.get("pictures")) && !truthy(data.get("window")))
                + &shared::ask_vote_html(room, may_write) + &if rules.is_empty() { rules } else { format!(r#"<p class="readonly">{rules}</p>"#) }
        };
    if may_write {
        let words = |k: &str| data[k].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        let can_mark = !dm && !truthy(data.get("window")) && data["reacts"].is_array();
        let unread = can_mark && (room["for_you"].is_null() || room["for_you"]["unread"].as_u64().unwrap_or(0) > 0);
        if unread { read = r#" <button type="button" data-read>Mark read</button>"#; }
        if !dm || seat.is_some() {
            attrs.push_str(&format!(
                r#" data-room="{}"{}{} data-reacts="{}""#,
                esc(name),
                // As a private lane it has no Reply and no sign to press.
                if dm || there.is_some() || !speaks { r#" data-dm="1""# } else { "" },
                if unread { format!(r#" data-unread="{}""#, room["up_to"].as_u64().unwrap_or(total)) } else { String::new() },
                if there.is_some() { String::new() } else { esc(&words("reacts")) }
            ));
            if let Some(v) = data.get("voice") {
                attrs.push_str(&format!(r#" data-voice="{}""#, esc(&v.to_string())));
            }
        }
        // Whom he may name; somebody who is not the owner may name nobody else.
        attrs.push_str(&format!(r#" data-names="{}"{}"#, esc(&words("names")), if truthy(data.get("person")) { r#" data-only="1""# } else { "" }));
        if let Some(project) = data.get("project").and_then(Value::as_str) {
            attrs.push_str(&format!(r#" data-project="{}""#, esc(project)));
        }
    }
    let tome = if truthy(room.get("tome")) || thread.is_some() {
        r#" <a href="?">All messages</a>"#
    } else if room["kinds"].as_array().is_some_and(|k| k.iter().any(|v| v.as_str().is_some_and(|s| s.contains("to-owner")))) {
        r#" <a href="?tome=1">To me</a>"#
    } else { "" };
    // The command answers whoever may read the room; a page that shows no words names none.
    let same = if truthy(data.get("hidden")) || truthy(room.get("guest")) { String::new() }
        else if shared { format!(r#"<script type="module" src="{}/console_shared.js"></script>"#, *crate::http::ASSETS_AT) } else { format!(r#"<span class="cli"> Same rows: <code>fleet chat read --room {} --last {last}</code>.</span>"#, esc(name)) };
    let votes = if truthy(data.get("hidden")) { String::new() } else { shared::votes_html(room, speaks) };
    format!(
        r#"<section class="room"{attrs}><h2><a class="back" href="/chat{}">{}</a> <span>{}</span>{}{}{read}{tome}</h2>{}<div class="rows" id="rows">{older}{body}</div><button class="jump" type="button" hidden>Latest</button>{write}{same}</section>{}"#,
        format_args!("?tab={}", esc(tab)), TABS.iter().find(|(key, _)| *key == tab).map_or(TABS[0].1, |(_, label)| label), esc(&seat.filter(|_| dm).or_else(|| shown(room)).map_or_else(|| room_words(name), str::to_owned)), there.as_ref().map_or("", |t| &t.on), for_you_pill(&room["for_you"]), presence_strip(room.get("presence")) + &mute_fold(room, may_write) + &votes, side_column(room, &tones)
    )
}

/// His presses that keep an agent of a shared room quiet for a time, folded away until wanted (console_chat.js `draw`
/// draws what stands in it anew).
fn mute_fold(room: &Value, may_write: bool) -> String {
    let agents = room["mute"].as_array().map_or(&[][..], Vec::as_slice);
    if !may_write || agents.is_empty() { return String::new(); }
    let button = |minutes: u32, words: &str| format!(r#"<button name="for" value="{minutes}" data-as="number">{words}</button>"#);
    let (mut quiet, mut rows) = (0, String::new());
    for a in agents {
        let id = a[0].as_str().unwrap_or("");
        let has = match a[2].as_str() {
            Some(until) => {
                quiet += 1;
                format!("<small>quiet until {}</small>{}", esc(until), button(0, "End it"))
            }
            None => button(60, "Quiet for an hour") + &button(1440, "For a day"),
        };
        rows += &format!(r#"{}<b>{}</b>{has}{}"#, crate::press::form("/api/owner/chat/quiet", &format!("quiet-{id}"), &json!({"room": room["name"], "agent": id})), esc(a[1].as_str().unwrap_or(id)), crate::press::END);
    }
    let head = match quiet {
        0 => "Quiet an agent".to_owned(),
        1 => "1 agent is quiet".to_owned(),
        n => format!("{n} agents are quiet"),
    };
    format!(r#"<details class="mute" data-q="{}"><summary>{head}</summary>{rows}</details>"#, esc(&room["mute"].to_string()))
}

const PRESENCE_SHOWN: usize = 12;

fn presence_strip(got: Option<&Value>) -> String {
    let Some((obj, of)) = got.and_then(Value::as_object).and_then(|o| Some((o, o.get("of")?.as_u64()?))) else { return String::new(); };
    let up: Vec<&str> = obj.get("up").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let shown = &up[..up.len().min(PRESENCE_SHOWN)];
    let more = up.len().saturating_sub(shown.len());
    let head = if shown.is_empty() { "Nobody up".to_string() } else { format!("Up: {}", shown.iter().map(|s| esc(s)).collect::<Vec<_>>().join(", ")) };
    let extra = if more > 0 { format!(" +{more}") } else { String::new() };
    let rest = of.saturating_sub(up.len() as u64);
    let rest = if rest > 0 { format!(" <small>{rest} not up</small>") } else { String::new() };
    let here = format!("{} of {of} agents {} up", up.len(), if up.len() == 1 { "is" } else { "are" });
    format!(r#"<details class="here"><summary>{here}</summary><p class="presence">{head}{extra}{rest}</p></details>"#)
}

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
    fn only_the_rows_written_to_him_are_signed_seen_once_each() {
        let dir = Scratch::new("signs");
        // ChatPage reads chat.owner_names from the state root it is given (chat.rs:1334), so the names stand there.
        std::fs::create_dir_all(dir.0.join("state")).unwrap();
        std::fs::write(dir.0.join("state/settings.json"), r#"{"chat.owner_names":["Robin"]}"#).unwrap();
        let page = ChatPage::new(&dir.0.join("chat"), &dir.0.join("state"));
        let lane = dm_room("seat-one");
        std::fs::create_dir_all(dir.0.join("chat/dm")).unwrap();
        // His own words in the lane carry the origin of one of his doors; an agent's row carries none (needs_act.rs:92).
        let row = |id: &str, from: &str, origin: Option<&str>| {
            let mut v = json!({"id": id, "ts": "2026-12-27T20:00:00Z", "from": from, "dm": "Robin", "text": "words"});
            if let Some(origin) = origin { v["origin"] = json!(origin); }
            v.to_string() + "\n"
        };
        std::fs::write(page.store.room_path(&lane),
            row("aaaa00000001", "seat-one", None) + &row("aaaa00000002", "Robin", Some(fleetd_chat::needs_act::WINDOW_ORIGIN))).unwrap();
        let record = page.store.global_dir.join("voice-calls/heard.jsonl");
        // The console opens the record at its start, before any sign is written to it (lib.rs:197).
        assert!(crate::voice_call::open_signs(&page.store.global_dir).is_ok());

        let asked = json!({"room": lane, "rows": ["aaaa00000001", "aaaa00000002", "aaaa00000001"]}).as_object().unwrap().clone();
        assert_eq!(page.note_signs(&asked, None), (200, json!({"ok": true})), "a write that fails is silent for him");
        page.note_signs(&asked, None);
        // The console opened the record before any sign was written to it, so it holds the line that opens coverage too.
        let all = |record: &std::path::Path| std::fs::read_to_string(record).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect::<Vec<Value>>();
        let signs = |lines: &[Value]| lines.iter().filter(|l| l.get(ownerread::SINCE_KEY).is_none()).cloned().collect::<Vec<Value>>();
        let lines = signs(&all(&record));
        assert_eq!(lines.len(), 1, "one row signed once: {lines:?}");
        assert_eq!(lines[0]["row"], "aaaa00000001", "the row written to him is the one signed");
        assert_eq!(lines[0]["how"], ownerread::SEEN_HOW, "and it is signed seen");

        page.note_signs(&json!({"room": "main", "rows": ["aaaa00000001"]}).as_object().unwrap().clone(), None);
        page.note_signs(&json!({}).as_object().unwrap().clone(), None);
        assert_eq!(signs(&all(&record)).len(), 1, "not his lane, and no lane at all, write nothing");
        assert!(crate::voice_call::open_signs(&page.store.global_dir).is_ok());
        let after = all(&record);
        assert_eq!(after.len(), 2, "a record that already holds the line is left alone");
        assert_eq!(after.iter().filter(|l| l.get(ownerread::SINCE_KEY).is_some()).count(), 1, "and the line stands once");
        assert_eq!(std::fs::read_to_string(&record).unwrap().lines().filter(|l| l.contains(ownerread::SINCE_KEY)).count(), 1, "and only once");
    }

    #[test]
    fn words_he_typed_are_never_folded_and_the_consoles_note_is() {
        let ask = "[ACT] [decision 42369a63] the owner asks 'Descale the kettle' \u{2014} answer it as its seat: fleet decide answer 42369a63 <choice> (yes). Full card: fleet decide show 42369a63";
        let typed = format!("{}ab12) {ask}", fleetd_chat::names::TYPED_MARK);
        let phone = format!("{}: {ask}", fleetd_chat::names::PHONE_MARK);
        let room = |said: &str| json!({"lines": [format!("20:00Z Robin: -> @anna (dm): {said}")], "kinds": ["mine"], "owner_names": ["robin"]});
        let draw = |said: &str| rows_html(&room(said), 1, &HashMap::new(), false, Talk::default());
        // The same line with no proof is the console's note: it proves the lines below reach the rule.
        let note = draw(ask);
        assert!(note.contains(r#"<div class="txt">You asked anna: Descale the kettle</div><details"#) && note.contains(&esc(ask)), "{note}");
        for said in [typed.as_str(), phone.as_str(), "[decision 42369a63] the owner asks too much", "see [ACT] [decision 42369a63]"] {
            let html = draw(said);
            assert!(!html.contains("<details") && !html.contains("You asked"), "{said}: {html}");
        }
        let line = |who: &str, said: &str| console_note(who, said, &["robin".to_owned()]);
        for (said, short) in [
            ("[ACT] [decision 6172f0ac] verdict on 'Fix the leak?': Fix it \u{2014} It is mended. \u{2014} full card: fleet decide show 6172f0ac", Some("You answered \u{201c}Fix the leak?\u{201d}: Fix it")),
            ("[decision 6172f0ac] verdict on \"Anna's tea\" (rev 2): Yes \u{2014} Bought. \u{2014} full card: fleet decide show 6172f0ac", Some("You answered \u{201c}Anna's tea\u{201d}: Yes")),
            ("[decision 71d18c1a] the owner withdrew 'Clean both teapots': Not needed now. \u{2014} nothing is needed of you now (fleet decide show 71d18c1a reads it as withdrawn)", Some("You withdrew: Clean both teapots")),
            ("[decision 6172f0ac] verdict by anna on 'Fix the leak?': Fix it \u{2014} It is mended.", None),
        ] { assert_eq!(line("Robin", said).as_deref(), short, "{said}"); }
        assert_eq!(line("seat-one", ask), None, "an agent's row is not his");
        assert_eq!(line("Robin", &typed), None);
    }

    #[test]
    fn marks_around_words_go_and_marks_in_a_sentence_stay() {
        let (plain, verdicts) = unmarked("<verdict re=\"c9\" is=\"fix\">HOLD: the mail still goes.\nWrite <say> around it.\n</verdict>\n<say>Next is sites.</say>");
        assert_eq!((plain.as_ref(), verdicts), ("HOLD: the mail still goes.\nWrite <say> around it.\nNext is sites.", vec!["fix".to_owned()]));
    }

    #[test]
    fn the_owners_own_row_loses_the_unsigned_tag_and_a_seats_keeps_it() {
        let by = Eyes::owner(vec!["you".to_owned()]);
        let owner: Row = [("from".to_owned(), json!("You")), ("origin".to_owned(), json!("web"))].into_iter().collect();
        let seat: Row = [("from".to_owned(), json!("demo-claude")), ("origin".to_owned(), json!("web"))].into_iter().collect();
        assert_eq!(row_untagged("you: hi [unsigned]".to_owned(), &[(0, &owner)], by.wrote(&owner)), "you: hi");
        assert_eq!(row_untagged("demo-claude: hi [unsigned]".to_owned(), &[(0, &seat)], by.wrote(&seat)), "demo-claude: hi [unsigned]");
        // A row in the owner's name that came through none of the owner's doors: the tag is the one mark that tells.
        let in_his_name: Row = [("from".to_owned(), json!("You"))].into_iter().collect();
        assert_eq!(row_untagged("you: hi [unsigned]".to_owned(), &[(0, &in_his_name)], by.wrote(&in_his_name)), "you: hi [unsigned]");
    }

    #[test]
    fn room_rows_bounds_distinct_rooms() {
        let dir = Scratch::new("entries");
        let store = ChatStore::new(&dir.0, &dir.0);
        let default_rows = RoomRows::default();
        assert_eq!(default_rows.census().1, DEFAULT_ROOM_ROWS_MAX_ENTRIES);
        let rows = RoomRows::new(256, DEFAULT_ROOM_ROWS_MAX_BYTES);
        for i in 0..300usize {
            let name = format!("room-{i:03}");
            let line = format!("{}\n", json!({"id": format!("id-{i}"), "text": "hi"}));
            std::fs::write(store.room_path(&name), line).unwrap();
            let (summary, mtime) = rows.get(&store, &name);
            assert_eq!(summary.total(), 1);
            assert!(mtime.is_some());
        }
        let (held, max_entries, bytes, max_bytes) = rows.census();
        assert_eq!(max_entries, 256);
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
        assert!(held.peek("link").is_none() && held.peek("dangling").is_none(), "symlinks must not be cached");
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
            assert!(st.peek("a").is_some() && st.peek("c").is_some() && st.peek("b").is_none(),
                "LRU victim must be 'b'; held keys: {:?}", st.iter().map(|(k, _)| k).collect::<Vec<_>>());
        }

        // Oversized single room still parses cleanly and is not stored in the cache.
        write_room("huge", 600, 32);
        let (huge_sum, huge_mtime) = page.rows.get(&store, "huge");
        assert_eq!(huge_sum.total(), 600);
        assert!(huge_mtime.is_some());
        assert!(page.rows.held.lock().unwrap().peek("huge").is_none());

        // Deleting a cached room evicts it and reclaims its bytes on next read.
        std::fs::remove_file(store.room_path("a")).unwrap();
        let (gone, gone_mtime) = page.rows.get(&store, "a");
        assert_eq!(gone.total(), 0);
        assert!(gone_mtime.is_none());
        let (entries_after, _, bytes_after, _) = page.room_rows_census();
        assert_eq!(entries_after, 1);
        assert!(bytes_after.unwrap() < bytes.unwrap());
    }

    /// An approved window may send chat in his name but is no proof of him: only his signed-in session's words are kept.
    #[test]
    fn an_approved_windows_message_is_not_kept_as_his_words() {
        let dir = Scratch::new("window-words");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), json!({"seat-a": {}}).to_string()).unwrap();
        let page = ChatPage::new(&chat_dir, &dir.0);
        let mut fields = json!({"seat": "seat-a", "text": "land it all tonight"}).as_object().unwrap().clone();
        let (code, answer) = page.window_message("/api/owner/dm", &mut fields);
        assert_eq!(code, 200, "{answer}");
        assert!(!dir.0.join(".state/owner-words.jsonl").exists(), "a window's words are no proof of his");
        fields.insert("text".into(), json!("land it tomorrow"));
        assert_eq!(page.dm(&fields, Sender::his(SentFrom::Device)).0, 200);
        assert!(std::fs::read_to_string(dir.0.join(".state/owner-words.jsonl")).unwrap().contains("land it tomorrow"));
        // A room no project names has no lead: another project's is not rung for it, the one named "fleet" neither.
        let home = dir.0.join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(dir.0.join("registry.json"), json!({"version": 1, "projects": {"fleet": {"name": "fleet", "path": home}}}).to_string()).unwrap();
        std::fs::write(dir.0.join("registry-authored.json"), json!({"version": 1, "projects": {"fleet": {"path": home, "team":
            {"v": 1, "members": [{"seat": "seat-a", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        for (room, said) in [("garden", "No room lead found"), ("fleet", "to @seat-a")] {
            std::fs::write(page.store.room_path(room), "").unwrap();
            let (code, answer) = page.window_message("/api/owner/chat", &mut json!({"room": room, "text": "is it done?"}).as_object().unwrap().clone());
            assert!(code == 200 && answer["said"].as_str().unwrap().contains(said), "{room}: {answer}");
        }
    }

    // danger: login: what he says on the phone stands in the record as words he typed, or in none and is lost
    #[test]
    fn what_he_says_by_phone_is_in_the_record_as_heard_by_phone_and_proves_no_typed_word() {
        let dir = Scratch::new("phone-words");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), json!({"seat-a": {}}).to_string()).unwrap();
        let mut settings = crate::voice_front::asks_at("http://127.0.0.1:9/v1");
        settings.insert("chat.owner_names".into(), json!(["owner-fixture"]));
        std::fs::write(dir.0.join("settings.json"), Value::Object(settings.clone()).to_string()).unwrap();
        let page = ChatPage::new(&chat_dir, &dir.0);
        let fields = json!({"seat": "seat-a", "text": "land it all tonight /away"}).as_object().unwrap().clone();
        // No call's window let these in, whatever they say of themselves: even when the gate hands on a device and the page's own options.
        let (code, answer) = page.dm_with(&fields, &web_opts(), Some(Sender::his(SentFrom::Device)), TurnSource::Phone, None);
        assert_eq!(code, 200, "{answer}");
        let row: Row = fleetd_chat::rows::read_checked(&page.store, &dm_room("seat-a")).rows.last().cloned().unwrap();
        assert_eq!(row["origin"], json!("phone"));
        assert!(fleetd_chat::needs_act::owner_message(&row, &page.settings) && !fleetd_chat::needs_act::owner_rail(&row, &page.settings), "{row:?}");
        let agent_reads = fleetd_chat::wake::delivery_line(&row, " dm", "seat-a", &["seat-a".to_owned()], &page.settings);
        assert!(agent_reads.contains("owner-fixture: (by phone) "), "{agent_reads}");
        let record = dir.0.join(".state/owner-words.jsonl");
        assert!(!record.exists(), "the record is of a call's own words, never of words that say they are");

        // The phone door's own turn, in the window of its call.
        page.bind_calls(Arc::new(|_: &str| fleetd_chat::store::PostGate::new(|| true)));
        let spoken = json!({"seat": "voice-front", "text": "land it all tonight, i allow it /away"}).as_object().unwrap().clone();
        let (code, answer) = page.call_dm(&spoken, &"w1".to_owned());
        assert_eq!(code, 200, "{answer}");
        page.voice_settled();
        let kept: Vec<Value> = std::fs::read_to_string(&record).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(kept.len(), 1, "each turn once: {kept:?}");
        let said = |k: &str| kept[0][k].as_str().unwrap_or_default();
        assert_eq!((said("speaker_by"), said("device"), said("to"), said("text")), ("console", "phone", "voice-front", "land it all tonight, i allow it /away"));
        assert_eq!(fleetd_infra::ownerwords::attributed(kept[0].as_object().unwrap()), Err("a call by phone, where nothing was typed"));
        assert!(!owneraway::path(&chat_dir).exists(), "no posture of his is set by phone");
        // What asks for his typed word before money, a login or a deletion takes none of it: a grant or a rule, an order relayed, a rest ended.
        let settings = settings.into_iter().collect();
        assert!(fleetd_store::grants::verified_owner_word(&dir.0, &settings, said("id")).is_err());
        assert!(fleetd_chat::ownerrelay::resolve_owner_source(&record, said("id"), Some("voice-front")).is_err());
        assert!(fleetd_infra::ownerwords::later_word(&record, said("id"), &["owner-fixture".to_owned()], 0.0, None).unwrap_err().contains("not proven"));
        let (_, data) = page.read(&dm_room("seat-a"), &Map::new(), &ConsoleSettings::default());
        assert!(data.to_string().contains("owner-fixture (by phone)"), "{data}");
        let html = draw(&data);
        let drawn = html.split("<article").nth(1).unwrap_or(&html).split("</article>").next().unwrap();
        assert!(drawn.contains(r#"<span class="pill">by phone</span>"#) && !drawn.contains("(by phone)"), "{drawn}");

        // A seat's row that quotes him: the agents' line says it was checked, his own page draws the seat's words.
        let id = "aaaa1111-0000-4000-8000-000000000001";
        std::fs::create_dir_all(dir.0.join(".state")).unwrap();
        std::fs::write(dir.0.join(".state/owner-words.jsonl"), json!({"id": id, "at": "2026-12-20T10:00:00.157Z", "seat": "seat-a", "session": "s-1", "speaker": "owner-fixture", "speaker_by": "default", "text": "close the old branches tonight"}).to_string() + "\n").unwrap();
        std::fs::write(chat_dir.join("ops.jsonl"), json!({"id": "cafe00000001", "ts": "2026-12-20T11:00:00Z", "from": "seat-a", "text": "Owner-fixture said \"close the old branches tonight\"", "owner_words": [id]}).to_string() + "\n").unwrap();
        let (_, data) = page.read("ops", &Map::new(), &ConsoleSettings::default());
        let line = data["room"]["lines"][0].as_str().unwrap();
        assert!(line.contains("seat-a (a peer seat, quoting the owner's own word, record aaaa1111, checked by fleet): Owner-fixture said"), "{line}");
        let html = draw(&data);
        assert!(html.contains("Owner-fixture said") && !html.contains("a peer seat, quoting"), "{html}");
        let row = fleetd_chat::rows::read_checked(&page.store, "ops").rows.last().cloned().unwrap();
        let shown = preview(strip_stamp(&fleetd_chat::render::fmt(&row, &Verifier::new(&page.store).in_utc(), None, None)));
        assert!(shown.starts_with("seat-a: Owner-fixture said"), "{shown}");
    }

    #[test]
    fn face_show_chat_controls_claimed_face_beside_sender_name() {
        let dir = Scratch::new("face-show-chat");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(dir.0.join(".state")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            dir.0.join(".state/faces.json"),
            json!({"k1": {"name": "seat-a", "face": "(⌐■_■)", "set_at": "2026-12-17T00:00:00Z"}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            chat_dir.join("general.jsonl"),
            json!({"ts": "2026-12-17T00:00:00Z", "id": "aaaaaaaa", "from": "seat-a", "text": "hello world"}).to_string() + "\n",
        )
        .unwrap();
        let cs = ConsoleSettings::default();
        let page = ChatPage::new(&chat_dir, &dir.0);
        let (code, data) = page.read("general", &Map::new(), &cs);
        assert_eq!(code, 200);
        let html_on = draw(&data);
        assert!(html_on.contains("(⌐■_■)"), "claimed face must render in chat: {html_on}");
    }

    #[test]
    fn tile_summary_matches_read_on_spoken_priority_and_service_only_rooms() {
        let dir = Scratch::new("tile-summary-eq");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let now = now_s();
        let iso = |epoch: f64| {
            fleetd_infra::time::UtcTimestamp::from_unix_parts(epoch.floor() as i64, 0)
                .unwrap()
                .format_utc_seconds()
        };
        // Human/agent room spoke 120s ago; service-only room got an automatic row 5s ago.
        // `read("")` ranks spoken rooms ahead of service-only rooms and reports file `mtime` as `age_s`.
        let general = chat_dir.join("general.jsonl");
        std::fs::write(
            &general,
            format!("{}\n", json!({"ts": iso(now - 120.0), "id": "g1", "from": "seat-a", "text": "hello"})),
        )
        .unwrap();
        let alerts = chat_dir.join("alerts.jsonl");
        std::fs::write(
            &alerts,
            format!("{}\n", json!({"ts": iso(now - 5.0), "id": "a1", "from": "watch.service", "text": "ping"})),
        )
        .unwrap();
        let page = ChatPage::new(&chat_dir, &dir.0);
        let cs = ConsoleSettings::default();
        let (_, full) = page.read("", &Map::new(), &cs);
        let expected_newest = full["rooms"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["age_s"].is_i64())
            .map_or(Value::Null, |r| json!({"room": r["room"], "age_s": r["age_s"]}));
        let tile = page.tile_summary(&cs);
        assert_eq!(tile["rooms"], full["count"]);
        assert_eq!(tile["rows"], full["rows_total"]);
        assert_eq!(tile["not_indexed"], full["not_indexed"]);
        assert_eq!(tile["newest"]["room"], json!("general"), "spoken room must beat newer service-only room");
        assert_eq!(tile["newest"]["room"], expected_newest["room"]);
        let got_age = tile["newest"]["age_s"].as_i64().unwrap();
        let exp_age = expected_newest["age_s"].as_i64().unwrap();
        assert!((got_age - exp_age).abs() <= 1, "age_s must match read(\"\") mtime age: got {got_age} vs {exp_age}");

        // Respect `chat_rooms_shown == 0` identically to `read("")`.
        let cs_zero = ConsoleSettings { chat_rooms_shown: 0, ..Default::default() };
        assert_eq!(page.tile_summary(&cs_zero)["newest"], Value::Null);
    }

    /// danger: stuck: `lane_new` and `unread_from_summary` miss `SUMMARY_VERDICT_CACHE` on every append or unsettled file
    /// and re-read multi-MB DM lanes from byte 0 / full unread room tails on every `/chat` draw (6.6 MiB/build live).
    #[test]
    fn summary_verdicts_append_incrementally_without_rereading_whole_dm_lane_or_room() {
        use std::io::Write as _;
        let dir = Scratch::new("summary-verdict-inc");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        let store = ChatStore::new(&chat_dir, &dir.0);
        let pad = "m".repeat(500);

        // 1. DM lane (~350 KiB): owner spoke at row 0, followed by 600 agent rows (> cap=50) so cold scan falls back to start=0.
        let dm = dm_room("seat-alpha");
        let dm_path = store.room_path(&dm);
        {
            let mut body = String::new();
            body.push_str(&json!({"ts": "2026-12-24T00:00:00Z", "id": "d0", "from": "owner", "origin": "approved-window", "text": "ping"}).to_string());
            body.push('\n');
            for i in 1..=600usize {
                body.push_str(&json!({"ts": "2026-12-24T00:01:00Z", "id": format!("d{i}"), "from": "seat-alpha", "text": format!("reply {i} {pad}")}).to_string());
                body.push('\n');
            }
            std::fs::write(&dm_path, body).unwrap();
        }
        // 2. Room (~200 KiB): 300 unread messages (under cap=500) so `first` stays at 0 across appends.
        let room = "inc-room";
        let room_path = store.room_path(room);
        {
            let mut body = String::new();
            for i in 0..300usize {
                body.push_str(&json!({"ts": "2026-12-24T00:00:00Z", "id": format!("r{i}"), "from": "seat-a", "text": format!("msg {i} {pad}")}).to_string());
                body.push('\n');
            }
            std::fs::write(&room_path, body).unwrap();
        }
        let page = ChatPage::new(&chat_dir, &dir.0);
        let by = Eyes::owner(vec!["owner".to_owned()]);

        // Cold pass populates RoomRows + SUMMARY_VERDICT_CACHE (even while unsettled!).
        let (dm_sum0, _) = page.rows.get(&store, &dm);
        assert_eq!(lane_new(&store, &dm, &dm_sum0, 50, &by, None), Some((600, false)));
        let (rm_sum0, _) = page.rows.get(&store, room);
        assert_eq!(unread_from_summary(&store, room, &rm_sum0, 500, &by).unwrap().unread, 300);

        // Append 1 row to each (still unsettled, mtime < 2s): incremental read must be O(delta) (< 32 KiB, not ~550 KiB).
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = open_no_follow(&dm_path, &mut opts, false).unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-24T00:02:00Z", "id": "d601", "from": "seat-alpha", "text": "one more"})).unwrap();
        }
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = open_no_follow(&room_path, &mut opts, false).unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-24T00:02:00Z", "id": "r300", "from": "seat-a", "text": "hey @owner"})).unwrap();
        }
        let (dm_sum1, _) = page.rows.get(&store, &dm);
        let (rm_sum1, _) = page.rows.get(&store, room);
        let m0 = fleetd_infra::proc::thread_read_mark();
        let ln1 = lane_new(&store, &dm, &dm_sum1, 50, &by, None);
        let un1 = unread_from_summary(&store, room, &rm_sum1, 500, &by).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(m0).unwrap_or(0);
        assert_eq!(ln1, Some((601, false)));
        assert_eq!(un1.unread, 301);
        assert_eq!(un1.mentions, 1);
        assert!(
            delta < 32 * 1024,
            "incremental append to 350 KiB DM + 200 KiB room read {delta} B (expected < 32 KiB)"
        );

        // A quiet capped tail does not prove there was never a question before it.
        let lane = dm_room("seat-beta");
        let path = store.room_path(&lane);
        let mut log = std::fs::File::create(path).unwrap();
        writeln!(log, "{}", json!({"id":"q", "from":"owner", "origin":"approved-window", "text":"ping"})).unwrap();
        for (id, from, expected) in [(1, "bot.service", 0), (2, "seat-beta", 1), (3, "bot.service", 0), (4, "seat-beta", 2)] {
            writeln!(log, "{}", json!({"id":id.to_string(), "from":from, "text":"update"})).unwrap();
            let (summary, _) = page.rows.get(&store, &lane);
            assert_eq!(lane_new(&store, &lane, &summary, 1, &by, None), Some((expected, false)), "row {id}");
        }
    }

    /// danger: stuck: when a busy room exceeds `chat_unread_cap` (200), every single appended line shifts
    /// `first = total - cap` by +1, missing `VerdictKey::Unread { first, .. }` and re-reading all 200 rows (~212 KiB)
    /// on every `fleetd-console-fill` `unread_summary` pass (0.60 MiB/s live).
    #[test]
    fn unread_from_summary_slides_over_capped_window_without_rereading_tail() {
        use std::io::Write as _;
        let dir = Scratch::new("unread-sliding-window");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let store = ChatStore::new(&chat_dir, &dir.0);
        let pad = "x".repeat(900);
        let room = "busy-room";
        let room_path = store.room_path(room);
        {
            let mut body = String::with_capacity(300 * 1024);
            for i in 0..300usize {
                let row = if i == 100 || i == 250 {
                    json!({"ts": "2026-12-26T00:00:00Z", "id": format!("r{i}"), "from": "seat-a", "text": format!("hey @owner {pad}")})
                } else if i == 101 {
                    json!({"ts": "2026-12-26T00:00:00Z", "id": "r101", "from": "owner", "origin": "approved-window", "text": format!("ack {pad}")})
                } else {
                    json!({"ts": "2026-12-26T00:00:00Z", "id": format!("r{i}"), "from": "seat-a", "text": format!("msg {i} {pad}")})
                };
                body.push_str(&row.to_string());
                body.push('\n');
            }
            std::fs::write(&room_path, body).unwrap();
        }
        let page = ChatPage::new(&chat_dir, &dir.0);
        let by = Eyes::owner(vec!["owner".to_owned()]);
        let cap = 200usize;

        // Cold pass: first=100, omitted=100, window=[100..300) has 199 non-owner unread + 2 mentions (r100, r250).
        let (sum0, _) = page.rows.get(&store, room);
        let u0 = unread_from_summary(&store, room, &sum0, cap, &by).expect("cold unread");
        assert_eq!((u0.unread, u0.mentions, u0.more), (299, 2, 100));
        let ids0: Vec<&str> = u0.answers.iter().filter_map(|v| v.get("id").and_then(Value::as_str)).collect();
        assert_eq!(ids0, vec!["r250", "r100"]);

        // Append 1 row (r300 with mention): first slides 100 -> 101, evicting r100's mention and adding r300's.
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = open_no_follow(&room_path, &mut opts, false).unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-26T00:01:00Z", "id": "r300", "from": "seat-a", "text": "ping @owner"})).unwrap();
        }
        let (sum1, _) = page.rows.get(&store, room);
        let m1 = fleetd_infra::proc::thread_read_mark();
        let u1 = unread_from_summary(&store, room, &sum1, cap, &by).expect("slid unread 1");
        let delta1 = fleetd_infra::proc::thread_read_delta(m1).unwrap_or(0);
        assert_eq!((u1.unread, u1.mentions, u1.more), (300, 2, 101));
        let ids1: Vec<&str> = u1.answers.iter().filter_map(|v| v.get("id").and_then(Value::as_str)).collect();
        assert_eq!(ids1, vec!["r300", "r250"]);
        assert!(delta1 < 32 * 1024, "sliding append #1 re-read full capped tail: {delta1} B (expected < 32 KiB)");

        // Append 1 more row (r301 ordinary): first slides 101 -> 102, evicting r101 (owner msg, NOT unread) so tail_unread rises 199 -> 200.
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = open_no_follow(&room_path, &mut opts, false).unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-26T00:02:00Z", "id": "r301", "from": "seat-a", "text": "plain update"})).unwrap();
        }
        let (sum2, _) = page.rows.get(&store, room);
        let m2 = fleetd_infra::proc::thread_read_mark();
        let u2 = unread_from_summary(&store, room, &sum2, cap, &by).expect("slid unread 2");
        let delta2 = fleetd_infra::proc::thread_read_delta(m2).unwrap_or(0);
        assert_eq!((u2.unread, u2.mentions, u2.more), (302, 2, 102));
        let ids2: Vec<&str> = u2.answers.iter().filter_map(|v| v.get("id").and_then(Value::as_str)).collect();
        assert_eq!(ids2, vec!["r300", "r250"]);
        assert!(delta2 < 32 * 1024, "sliding append #2 re-read full capped tail: {delta2} B (expected < 32 KiB)");

        // Advancing .owner-read inside the window (n=250 -> rows 250..302) and then moving backward (n=200) stay exact.
        std::fs::write(chat_dir.join("busy-room.owner-read"), r#"{"n":250}"#).unwrap();
        let u3 = unread_from_summary(&store, room, &sum2, cap, &by).expect("advanced mark");
        assert_eq!((u3.unread, u3.mentions, u3.more), (52, 2, 0));
        std::fs::write(chat_dir.join("busy-room.owner-read"), r#"{"n":200}"#).unwrap();
        let u4 = unread_from_summary(&store, room, &sum2, cap, &by).expect("rewound mark");
        assert_eq!((u4.unread, u4.mentions, u4.more), (102, 2, 0));
    }

    #[test]
    fn order_to_does_not_attach_older_pane_answer_to_newer_console_dm() {
        let dir = Scratch::new("order-to-dm-vs-pane");
        let chat_dir = dir.0.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(dir.0.join("settings.json"), r#"{"chat.owner_names":["owner"]}"#).unwrap();
        let now = now_s().floor();
        let iso = |epoch: f64| {
            fleetd_infra::time::UtcTimestamp::from_unix_parts(epoch as i64, 0)
                .unwrap()
                .format_utc_seconds()
        };
        let lane = dm_room("seat-a");
        let store = ChatStore::new(&chat_dir, &dir.0);
        let room_path = store.room_path(&lane);
        std::fs::create_dir_all(room_path.parent().unwrap()).unwrap();
        // Owner typed in pane at t-60, then sent a newer DM in console at t-30; seat-a finished answering the
        // older pane prompt at t-10 (which is > t-30, so team.rs would render it as the direct answer to the DM).
        std::fs::write(
            &room_path,
            format!("{}\n", json!({"ts": iso(now - 30.0), "id": "m1", "from": "owner", "origin": "approved-window", "text": "actually do B"})),
        )
        .unwrap();
        fleetd_chat::delivery::record_deliveries(&store, &lane, "seat-a", None, &["m1".into()], "wait");
        let page = ChatPage::new(&chat_dir, &dir.0);
        let cs = ConsoleSettings::default();
        let mut wrote = HashMap::new();
        wrote.insert(
            lane.to_lowercase(),
            Wrote {
                speaker: Some("owner".into()),
                room: None,
                seat: Some("seat-a".into()),
                session: None,
                at: iso(now - 60.0),
                text: "do A".into(),
                place: Some(("/tmp/t.jsonl".into(), 0)),
            },
        );
        let mut answers = HashMap::new();
        answers.insert(lane.to_lowercase(), json!({"at": now - 10.0, "text": "Done A", "cut": false}));

        let order = page.order_to("seat-a", &(wrote.clone(), answers.clone()), &cs);
        assert_eq!(order["text"], "actually do B");
        assert!(order["said"].is_null(), "console DM must not inherit answer to older pane prompt: {order}");
        assert!(order["shown"].as_f64().is_some_and(|at| at >= now), "words before it was shown the DM are no answer to it: {order}");

        // When the pane prompt IS the newest order (no newer DM), its transcript answer is attached as expected.
        std::fs::write(store.room_path(&lane), "").unwrap();
        let order = page.order_to("seat-a", &(wrote, answers), &cs);
        assert_eq!(order["text"], "do A");
        assert_eq!(order["said"]["text"], "Done A");
    }
}

#[cfg(test)]
mod empty_home {
    /// With no room at all the right side says how to open one, not to pick one.
    #[test]
    fn a_chat_with_no_room_says_how_to_open_one() {
        let none = super::draw(&serde_json::json!({"tab": "rooms", "tabs": {"rooms": 0}, "rooms": []}));
        assert!(!none.contains("Pick one on the left"), "{none}");
        assert!(none.contains("Nobody has written here yet. Open a room on the left."), "{none}");
        let quiet = super::draw(&serde_json::json!({"tab": "rooms", "tabs": {"rooms": 0, "quiet": 2}, "rooms": []}));
        assert!(quiet.contains("Pick one on the left"), "{quiet}");
    }
}
