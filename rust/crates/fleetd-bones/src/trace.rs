
use crate::clock::{hold, Body, Ctx, Event, Outcome, Shared};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

const US: f64 = 1_000_000.0;
const HOUR: f64 = 3600.0;
const TRACE_SHAPE_RETAIN_S: f64 = 24.0 * HOUR;
const PID_BASE: i64 = 1;
const LEAD: &str = "";
const SYNTHETIC: &str = "<synthetic>";
const SPAWN_TOOLS: [&str; 2] = ["Agent", "Task"];
const GRAIN: u64 = 1 << 20;
/// Minimum seek size and bisection stop span for transcript seeks (64 KiB caps cold overshoot without excessive probes).
const SEEK_STOP_SPAN: u64 = 64 << 10;
/// Initial backward step for chat/delivery tail scans, doubling up to `GRAIN` (1 MiB) so short recent tails avoid reading 1 MiB.
const TAIL_STEP_START: u64 = 64 << 10;
const TRACE_TAIL_HASH_BYTES: usize = 4096;
/// Fixed chunk size for bounded transcript seek probes so giant snapshot lines never pull tens of MiB per midpoint.
const SEEK_PROBE_CHUNK: usize = 16 * 1024;
/// Exponentially spaced offsets within a probe when a midpoint lands inside a multi-MiB snapshot/flow line.
const SEEK_PROBE_STRIDES: [u64; 10] = [
    0,
    16 << 10,
    64 << 10,
    256 << 10,
    1 << 20,
    2 << 20,
    4 << 20,
    8 << 20,
    16 << 20,
    32 << 20,
];
/// Shrink a cached shape vec after pruning once allocated capacity exceeds this multiple of live length
/// (with at least `TRACE_CACHE_SHRINK_MIN_CAP` slots), reclaiming heap without thrashing small vecs.
const TRACE_CACHE_SHRINK_FACTOR: usize = 4;
const TRACE_CACHE_SHRINK_MIN_CAP: usize = 64;
/// Default maximum non-metadata trace events returned by `fleet q trace --json` when `--limit` is omitted.
const DEFAULT_JSON_MAX_ROWS: usize = 20_000;
/// Hard serialized JSON byte ceiling for `fleet q trace --json` so the wire frame stays well below
/// `fleetd.max_response_bytes` (16 MiB, including JSON string escaping of quotes on the wire).
const TRACE_JSON_MAX_BYTES: usize = 8 << 20;
pub const DOC: &str = "a period as one Chrome Trace Event JSON document, from records that already exist, no text \
--since T [--until T] [--seat S ...] [--session SEAT=ID ...] [--limit N] [--json]";
const USAGE: &str = "usage: fleet q trace --since T [--until T] [--seat S ...] [--session SEAT=ID ...] [--limit N] [--json]";
/// Relative path under `chat_dir` where `fleetd-chat` appends one compact JSONL record per delivered chat row
/// (`fleetd_chat::delivery::delivery_log_path`).
const DELIVERY_REL: [&str; 3] = ["state", "delivery", "deliveries.jsonl"];
const DELIVERY_TAIL_MARGIN_S: f64 = 60.0;

/// {seat: [Claude session ids]}, read per call.
pub type Seats = Arc<dyn Fn() -> BTreeMap<String, Vec<String>> + Send + Sync>;
/// The Claude config homes, read per call.
pub type Homes = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

/// What the resident binds; a source it does not bind is left out and the document's notes say so.
pub struct Sources {
    pub seats: Option<Seats>,
    pub homes: Option<Homes>,
    pub chat_dir: Option<PathBuf>,
    /// A seat's DM lane key (`dm-<key>`), duty 9's `seat_key`.
    pub lane: fn(&str) -> String,
}

/// The mounted view: the sources and this kernel's ring.
pub(crate) struct View {
    sources: Sources,
    shared: Arc<Shared>,
    /// Where the held shapes are kept over a restart ([`keep_shapes`]).
    kept: PathBuf,
}

/// The held shapes' checkpoint under the state root, beside the other folds'.
pub(crate) const KEPT_REL: &str = "folds/trace-shapes.ckpt";
/// The checkpoint is written again once this many transcript bytes were read since the last: what a restart may read twice.
const KEEP_EVERY_BYTES: u64 = 64 << 20;
/// How long one trace reads transcripts: half the front's 30 s for a call, so it always ends while its caller waits. A
/// seven-day ask of 27 seats lost its caller at 30 s and read on for minutes, 33 GB and 5 GB of memory for nobody.
const READ_FOR: Duration = Duration::from_secs(15);

impl View {
    pub(crate) fn new(sources: Sources, shared: Arc<Shared>, root: &Path) -> View {
        View { sources, shared, kept: root.join(KEPT_REL) }
    }
}

impl Body for View {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        self.answer(args)?.ok()
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        let ring: Vec<Event> = hold(&self.shared.book).ring.iter().cloned().collect();
        let limits = TraceCacheLimits {
            max_files: self.shared.settings.trace_cache_max_files,
            max_bytes: self.shared.settings.trace_cache_max_bytes,
        };
        load_shapes(&self.kept, limits);
        let served = serve(&self.sources, &ring, args, now(), limits, Instant::now() + READ_FOR);
        keep_shapes(&self.kept, limits, KEEP_EVERY_BYTES);
        Some(served.map(|(lines, _rc)| lines))
    }
}

use fleetd_infra::time::now_epoch as now;
use fleetd_infra::transcript;

/// A record opened for reading through duty 0's no-follow open.
fn open(path: &Path) -> std::io::Result<File> {
    fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false)
}

fn us(at: f64) -> i64 {
    (at * US).round() as i64
}

fn epoch(stamp: &str) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).map(|t| t.as_unix_f64())
}

fn epoch_ts(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default()
}

fn parse_since(word: &str, now: f64) -> Option<f64> {
    let unit = match word.chars().last()? { 's' => 1.0, 'm' => 60.0, 'h' => HOUR, 'd' => 86400.0, _ => 0.0 };
    let head = &word[..word.len() - 1];
    if unit > 0.0 && !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        if let Ok(n) = head.parse::<f64>() {
            return Some(now - n * unit);
        }
    }
    word.parse::<f64>().ok().or_else(|| epoch(word))
}

fn count(v: &Value) -> u64 {
    v.as_f64().filter(|f| *f > 0.0).map_or(0, |f| f as u64)
}

/// One request extracted from an assistant transcript record: (mid, model, [uncached, cached_read, w5, w1, output]).
fn request_of_parts(rec: &Value) -> Option<(&str, &str, [u64; 5])> {
    if rec["type"] != "assistant" {
        return None;
    }
    let msg = rec.get("message")?.as_object()?;
    let usage = msg.get("usage")?.as_object()?;
    let mid = msg.get("id")?.as_str().filter(|m| !m.is_empty())?;
    let model = msg.get("model")?.as_str().filter(|m| !m.is_empty() && *m != SYNTHETIC)?;
    epoch(rec["timestamp"].as_str()?)?;
    let write = count(&usage.get("cache_creation_input_tokens").cloned().unwrap_or_default());
    let w1 = usage.get("cache_creation").and_then(Value::as_object).map_or(0, |s| write.min(count(&s.get("ephemeral_1h_input_tokens").cloned().unwrap_or_default())));
    let num = |k: &str| count(usage.get(k).unwrap_or(&Value::Null));
    Some((mid, model, [num("input_tokens"), num("cache_read_input_tokens"), write - w1, w1, num("output_tokens")]))
}

/// The record types a line is drawn from.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    User = 0,
    Attachment = 1,
    System = 2,
    Queue = 3,
    Other = 4,
}

impl Kind {
    fn of(word: &str) -> Kind {
        match word {
            "user" => Kind::User,
            "attachment" => Kind::Attachment,
            "system" => Kind::System,
            "queue-operation" => Kind::Queue,
            _ => Kind::Other,
        }
    }

    fn from_u8(v: u8) -> Kind {
        match v {
            0 => Kind::User,
            1 => Kind::Attachment,
            2 => Kind::System,
            3 => Kind::Queue,
            _ => Kind::Other,
        }
    }

    /// What a request answers: the newest one before it is where its slice starts.
    fn is_input(self) -> bool {
        matches!(self, Kind::User | Kind::Attachment | Kind::System)
    }
}

/// Sentinel for an absent interned string inside the 28-bit `CompactOp` payload fields.
const NO_SYM: u32 = (1 << 28) - 1;
const PAYLOAD_MASK: u64 = (1 << 28) - 1;
const TAG_BARE: u8 = 0;
const TAG_NOTE: u8 = 1;
const TAG_TURN_MS: u8 = 2;
const TAG_REQ: u8 = 3;
const TAG_TOOL: u8 = 4;
const TAG_RESULT: u8 = 5;
const FLAG_IS_ERROR: u8 = 1 << 3;

/// One deduplicated assistant request stored once per unique `mid` in [`ShapeStore::reqs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CompactReq {
    mid: u32,
    model: u32,
    n: [u64; 5],
}

/// One atomic trace event at timestamp `at` — 16 bytes inline, zero per-event heap allocations.
/// `packed`: `[63..60: tag (4b)] [59..56: flags (4b)] [55..28: a (28b)] [27..0: b (28b)]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct CompactOp {
    at: f64,
    packed: u64,
}

const _: () = assert!(std::mem::size_of::<CompactOp>() == 16);

impl CompactOp {
    #[inline]
    fn new(at: f64, tag: u8, flags: u8, a: u32, b: u32) -> Self {
        let packed = ((u64::from(tag) & 0xF) << 60)
            | ((u64::from(flags) & 0xF) << 56)
            | ((u64::from(a) & PAYLOAD_MASK) << 28)
            | (u64::from(b) & PAYLOAD_MASK);
        Self { at, packed }
    }

    #[inline]
    fn tag(self) -> u8 {
        (self.packed >> 60) as u8
    }

    #[inline]
    fn flags(self) -> u8 {
        ((self.packed >> 56) as u8) & 0xF
    }

    #[inline]
    fn kind(self) -> Kind {
        Kind::from_u8(self.flags() & 0x7)
    }

    #[inline]
    fn is_error(self) -> bool {
        (self.flags() & FLAG_IS_ERROR) != 0
    }

    #[inline]
    fn a(self) -> u32 {
        ((self.packed >> 28) & PAYLOAD_MASK) as u32
    }

    #[inline]
    fn b(self) -> u32 {
        (self.packed & PAYLOAD_MASK) as u32
    }
}

/// Compact, contiguous shape storage for one transcript (never message text or tool input/output).
/// Interns repeated `mid`s, models, `tool_use_id`s, tool names, and notes into flat buffers so a 24h
/// fleet working set fits well inside `trace.cache_max_bytes` without pointer-heavy per-record boxes.
#[derive(Clone, Default, Serialize, Deserialize)]
struct ShapeStore {
    #[serde(default)]
    str_data: String,
    #[serde(default)]
    str_ends: Vec<u32>,
    #[serde(default)]
    reqs: Vec<CompactReq>,
    #[serde(default)]
    turn_ms: Vec<f64>,
    #[serde(default)]
    ops: Vec<CompactOp>,
}

impl ShapeStore {
    #[inline]
    fn str_at(&self, sym: u32) -> &str {
        let i = sym as usize;
        let Some(&end) = self.str_ends.get(i) else { return "" };
        let start = if i == 0 { 0 } else { self.str_ends[i - 1] } as usize;
        self.str_data.get(start..end as usize).unwrap_or("")
    }

    fn heap_bytes(&self) -> usize {
        self.str_data
            .capacity()
            .saturating_add(self.str_ends.capacity().saturating_mul(std::mem::size_of::<u32>()))
            .saturating_add(self.reqs.capacity().saturating_mul(std::mem::size_of::<CompactReq>()))
            .saturating_add(self.turn_ms.capacity().saturating_mul(std::mem::size_of::<f64>()))
            .saturating_add(self.ops.capacity().saturating_mul(std::mem::size_of::<CompactOp>()))
    }

    fn shrink_to_fit(&mut self) {
        self.str_data.shrink_to_fit();
        self.str_ends.shrink_to_fit();
        self.reqs.shrink_to_fit();
        self.turn_ms.shrink_to_fit();
        self.ops.shrink_to_fit();
    }

    fn over_allocated(&self, tight: bool) -> bool {
        if tight {
            return self.ops.capacity() > self.ops.len()
                || self.str_data.capacity() > self.str_data.len()
                || self.str_ends.capacity() > self.str_ends.len()
                || self.reqs.capacity() > self.reqs.len()
                || self.turn_ms.capacity() > self.turn_ms.len();
        }
        self.ops.capacity()
            > self
                .ops
                .len()
                .saturating_mul(TRACE_CACHE_SHRINK_FACTOR)
                .max(TRACE_CACHE_SHRINK_MIN_CAP)
    }

    /// Validate all indices in a deserialized checkpoint store (fail-closed against corrupted checkpoints).
    fn is_valid(&self) -> bool {
        let mut prev = 0u32;
        for &end in &self.str_ends {
            if end < prev || (end as usize) > self.str_data.len() || !self.str_data.is_char_boundary(end as usize) {
                return false;
            }
            prev = end;
        }
        let n_str = self.str_ends.len() as u32;
        let n_req = self.reqs.len() as u32;
        let n_turn = self.turn_ms.len() as u32;
        for r in &self.reqs {
            if r.mid >= n_str || r.model >= n_str {
                return false;
            }
        }
        for &op in &self.ops {
            let ok = match op.tag() {
                TAG_BARE => true,
                TAG_NOTE => op.a() < n_str,
                TAG_TURN_MS => op.a() < n_turn,
                TAG_REQ => op.a() < n_req,
                TAG_TOOL => op.a() < n_str && op.b() < n_str,
                TAG_RESULT => op.a() < n_str && (op.b() == NO_SYM || op.b() < n_str),
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        true
    }

    /// Extract a compact sub-store containing only ops matching `keep`, re-interning referenced strings/reqs
    /// so pruned entries free memory and short-window queries copy only the window slice.
    fn compact_filtered(&self, keep: impl Fn(CompactOp) -> bool) -> ShapeStore {
        let mut b = ShapeBuilder::default();
        b.copy_filtered_from(self, keep);
        b.finish()
    }

    /// Fast O(|other|) append of a scanned delta store onto an existing cached store.
    fn append_store(&mut self, other: &ShapeStore) {
        if other.ops.is_empty() {
            return;
        }
        if self.ops.last().is_some_and(|op| op.tag() == TAG_BARE) {
            let first = other.ops[0];
            if first.tag() != TAG_REQ && first.kind().is_input() {
                self.ops.pop();
            }
        }
        if self.str_ends.len().saturating_add(other.str_ends.len()) >= NO_SYM as usize
            || self.str_data.len().saturating_add(other.str_data.len()) > u32::MAX as usize
            || self.reqs.len().saturating_add(other.reqs.len()) >= NO_SYM as usize
            || self.turn_ms.len().saturating_add(other.turn_ms.len()) >= NO_SYM as usize
        {
            let mut b = ShapeBuilder::default();
            b.copy_filtered_from(self, |_| true);
            b.copy_filtered_from(other, |_| true);
            *self = b.finish();
            return;
        }
        let str_base = self.str_ends.len() as u32;
        let data_base = self.str_data.len() as u32;
        let turn_base = self.turn_ms.len() as u32;
        self.str_data.push_str(&other.str_data);
        self.str_ends.reserve(other.str_ends.len());
        for &end in &other.str_ends {
            self.str_ends.push(data_base + end);
        }
        self.turn_ms.extend_from_slice(&other.turn_ms);
        let mut req_map = Vec::with_capacity(other.reqs.len());
        for r in &other.reqs {
            let mid_sym = str_base + r.mid;
            let model_sym = str_base + r.model;
            let mid_s = self.str_at(mid_sym);
            let tail_start = self.reqs.len().saturating_sub(16);
            let found = self.reqs[tail_start..]
                .iter()
                .enumerate()
                .find(|(_, prev)| self.str_at(prev.mid) == mid_s)
                .map(|(i, _)| (tail_start + i) as u32);
            if let Some(idx) = found {
                req_map.push(idx);
            } else {
                let idx = self.reqs.len() as u32;
                self.reqs.push(CompactReq { mid: mid_sym, model: model_sym, n: r.n });
                req_map.push(idx);
            }
        }
        self.ops.reserve(other.ops.len());
        for &op in &other.ops {
            let mapped = match op.tag() {
                TAG_BARE => op,
                TAG_NOTE => CompactOp::new(op.at, TAG_NOTE, op.flags(), str_base + op.a(), 0),
                TAG_TURN_MS => CompactOp::new(op.at, TAG_TURN_MS, op.flags(), turn_base + op.a(), 0),
                TAG_REQ => CompactOp::new(op.at, TAG_REQ, op.flags(), req_map[op.a() as usize], 0),
                TAG_TOOL => CompactOp::new(op.at, TAG_TOOL, op.flags(), str_base + op.a(), str_base + op.b()),
                TAG_RESULT => {
                    let agent = if op.b() == NO_SYM { NO_SYM } else { str_base + op.b() };
                    CompactOp::new(op.at, TAG_RESULT, op.flags(), str_base + op.a(), agent)
                }
                _ => continue,
            };
            self.ops.push(mapped);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.ops.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[cfg(test)]
    fn req_mids(&self) -> Vec<&str> {
        self.ops
            .iter()
            .filter(|op| op.tag() == TAG_REQ)
            .map(|op| self.str_at(self.reqs[op.a() as usize].mid))
            .collect()
    }
}

/// Transient builder with deduplicating intern tables dropped as soon as scanning/compaction finishes.
#[derive(Default)]
struct ShapeBuilder {
    store: ShapeStore,
    str_index: HashMap<String, u32>,
    mid_index: HashMap<u32, u32>,
}

impl ShapeBuilder {
    fn intern(&mut self, s: &str) -> Option<u32> {
        if let Some(&sym) = self.str_index.get(s) {
            return Some(sym);
        }
        let sym = self.store.str_ends.len();
        let next_end = self.store.str_data.len().checked_add(s.len())?;
        if sym >= NO_SYM as usize || next_end > u32::MAX as usize {
            return None;
        }
        self.store.str_data.push_str(s);
        self.store.str_ends.push(next_end as u32);
        let sym = sym as u32;
        self.str_index.insert(s.to_owned(), sym);
        Some(sym)
    }

    fn intern_req(&mut self, mid: &str, model: &str, n: [u64; 5]) -> Option<u32> {
        let mid_sym = self.intern(mid)?;
        if let Some(&idx) = self.mid_index.get(&mid_sym) {
            return Some(idx);
        }
        let model_sym = self.intern(model)?;
        let idx = self.store.reqs.len();
        if idx >= NO_SYM as usize {
            return None;
        }
        let idx = idx as u32;
        self.store.reqs.push(CompactReq { mid: mid_sym, model: model_sym, n });
        self.mid_index.insert(mid_sym, idx);
        Some(idx)
    }

    fn push_op(&mut self, op: CompactOp) {
        if op.tag() == TAG_REQ
            && self
                .store
                .ops
                .last()
                .is_some_and(|prev| prev.tag() == TAG_REQ && prev.a() == op.a() && prev.at == op.at)
        {
            return;
        }
        self.store.ops.push(op);
    }

    fn copy_filtered_from(&mut self, src: &ShapeStore, keep: impl Fn(CompactOp) -> bool) {
        for &op in &src.ops {
            if !keep(op) {
                continue;
            }
            if op.tag() != TAG_REQ
                && op.kind().is_input()
                && self.store.ops.last().is_some_and(|p| p.tag() == TAG_BARE)
            {
                self.store.ops.pop();
            }
            let mapped = match op.tag() {
                TAG_BARE => op,
                TAG_NOTE => {
                    let Some(sym) = self.intern(src.str_at(op.a())) else { continue };
                    CompactOp::new(op.at, TAG_NOTE, op.flags(), sym, 0)
                }
                TAG_TURN_MS => {
                    let idx = self.store.turn_ms.len();
                    if idx >= NO_SYM as usize {
                        continue;
                    }
                    self.store.turn_ms.push(src.turn_ms[op.a() as usize]);
                    CompactOp::new(op.at, TAG_TURN_MS, op.flags(), idx as u32, 0)
                }
                TAG_REQ => {
                    let r = src.reqs[op.a() as usize];
                    let Some(idx) = self.intern_req(src.str_at(r.mid), src.str_at(r.model), r.n) else { continue };
                    CompactOp::new(op.at, TAG_REQ, op.flags(), idx, 0)
                }
                TAG_TOOL => {
                    let (Some(id), Some(name)) = (self.intern(src.str_at(op.a())), self.intern(src.str_at(op.b()))) else {
                        continue;
                    };
                    CompactOp::new(op.at, TAG_TOOL, op.flags(), id, name)
                }
                TAG_RESULT => {
                    let Some(id) = self.intern(src.str_at(op.a())) else { continue };
                    let agent = if op.b() == NO_SYM {
                        NO_SYM
                    } else {
                        self.intern(src.str_at(op.b())).unwrap_or(NO_SYM)
                    };
                    CompactOp::new(op.at, TAG_RESULT, op.flags(), id, agent)
                }
                _ => continue,
            };
            self.push_op(mapped);
        }
    }

    /// Parse one JSON transcript record into atomic ops (returns `Some(true)` if stamped >= `keep_from`,
    /// `Some(false)` if stamped < `keep_from`, `None` if unstamped).
    fn push_record(&mut self, rec: &Value, keep_from: f64) -> Option<bool> {
        let at = epoch(rec.get("timestamp")?.as_str()?)?;
        if at < keep_from {
            return Some(false);
        }
        let kind = Kind::of(rec["type"].as_str().unwrap_or_default());
        let req = request_of_parts(rec);
        let mut tools: Vec<(&str, String)> = Vec::new();
        let mut results: Vec<(&str, bool)> = Vec::new();
        for block in rec["message"]["content"].as_array().into_iter().flatten() {
            match (block["type"].as_str(), block["id"].as_str(), block["tool_use_id"].as_str()) {
                (Some("tool_use"), Some(id), _) => tools.push((
                    id,
                    cut(block["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("?"), 64),
                )),
                (Some("tool_result"), _, Some(id)) => {
                    results.push((id, block["is_error"].as_bool().unwrap_or(false)));
                }
                _ => {}
            }
        }
        let agent = rec["toolUseResult"]["agentId"].as_str();
        let turn_ms = rec["durationMs"]
            .as_f64()
            .filter(|_| kind == Kind::System && rec["subtype"] == "turn_duration");
        let note = match kind {
            Kind::User => rec["origin"]["kind"].as_str().map(|k| cut(k, 32)),
            Kind::Attachment if rec["attachment"]["type"] == "hook_additional_context" => {
                Some(cut(rec["attachment"]["hookEvent"].as_str().filter(|h| !h.is_empty()).unwrap_or("?"), 32))
            }
            Kind::Queue => rec["operation"].as_str().map(|o| cut(o, 16)),
            _ => None,
        };
        let is_bare = req.is_none()
            && tools.is_empty()
            && results.is_empty()
            && agent.is_none()
            && turn_ms.is_none()
            && note.is_none();
        if is_bare && !kind.is_input() {
            return Some(true);
        }
        if kind.is_input() && self.store.ops.last().is_some_and(|op| op.tag() == TAG_BARE) {
            self.store.ops.pop();
        }
        let kflag = kind as u8;
        let mut emitted = false;
        if let Some((mid, model, n)) = req {
            if let Some(req_idx) = self.intern_req(mid, model, n) {
                self.push_op(CompactOp::new(at, TAG_REQ, kflag, req_idx, 0));
                emitted = true;
            }
        }
        for (id, name) in tools {
            if let (Some(id_sym), Some(name_sym)) = (self.intern(id), self.intern(&name)) {
                self.push_op(CompactOp::new(at, TAG_TOOL, kflag, id_sym, name_sym));
                emitted = true;
            }
        }
        if !results.is_empty() {
            let agent_sym = agent.and_then(|a| self.intern(a)).unwrap_or(NO_SYM);
            for (id, is_error) in results {
                if let Some(id_sym) = self.intern(id) {
                    let flags = kflag | if is_error { FLAG_IS_ERROR } else { 0 };
                    self.push_op(CompactOp::new(at, TAG_RESULT, flags, id_sym, agent_sym));
                    emitted = true;
                }
            }
        }
        if let Some(ms) = turn_ms {
            let idx = self.store.turn_ms.len();
            if idx < NO_SYM as usize {
                self.store.turn_ms.push(ms);
                self.push_op(CompactOp::new(at, TAG_TURN_MS, kflag, idx as u32, 0));
                emitted = true;
            }
        }
        if let Some(ref text) = note {
            if let Some(sym) = self.intern(text) {
                self.push_op(CompactOp::new(at, TAG_NOTE, kflag, sym, 0));
                emitted = true;
            }
        }
        if !emitted && kind.is_input() {
            self.push_op(CompactOp::new(at, TAG_BARE, kflag, 0, 0));
        }
        Some(true)
    }

    fn finish(mut self) -> ShapeStore {
        self.store.shrink_to_fit();
        self.store
    }
}

struct TraceShapeEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    covered_from: f64,
    /// Exact line-boundary byte offset where retained shapes begin (`None` if pruned or out-of-order skipped).
    prefix_end: Option<u64>,
    offset: u64,
    tail_sha256: [u8; 32],
    shapes: ShapeStore,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TraceCacheLimits {
    pub(crate) max_files: usize,
    pub(crate) max_bytes: usize,
}

impl TraceCacheLimits {
    fn is_disabled(self) -> bool {
        self.max_files == 0 || self.max_bytes == 0
    }
}

impl Default for TraceCacheLimits {
    fn default() -> Self {
        Self {
            max_files: crate::settings::DEFAULT_TRACE_CACHE_MAX_FILES,
            max_bytes: crate::settings::DEFAULT_TRACE_CACHE_MAX_BYTES,
        }
    }
}

#[derive(Default)]
struct TraceShapeCache {
    tick: u64,
    /// When a draw last asked for a held transcript.
    asked: Option<std::time::Instant>,
    /// The tick a running document's pass began at: what the pass has read so far is newer. None between passes.
    pass: Option<u64>,
    bytes: usize,
    limits: TraceCacheLimits,
    entries: BTreeMap<PathBuf, TraceShapeEntry>,
    /// The checkpoint this process has read, once.
    loaded: Option<PathBuf>,
    /// New transcript bytes scanned since the checkpoint was last written.
    unkept: u64,
    /// (device, inode) -> the bytes ever scanned of it, [from, to). They stay when its shapes are evicted.
    scanned: HashMap<(u64, u64), (u64, u64)>,
}

impl TraceShapeCache {
    fn next_tick(&mut self) -> u64 {
        self.asked = Some(std::time::Instant::now());
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// With no draw in [`fleetd_infra::filecache::IDLE`] all go, and the next draw reads the checkpoint again.
    fn drop_idle(&mut self) {
        if self.asked.is_some_and(|at| at.elapsed() >= fleetd_infra::filecache::IDLE) {
            (self.entries, self.bytes, self.loaded, self.asked) = (BTreeMap::new(), 0, None, None);
        }
    }

    fn remove(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }

    fn evict_to_limits(&mut self, max_files: usize, max_bytes: usize) {
        while self.entries.len() > max_files || self.bytes > max_bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }

    fn apply_limits(&mut self, limits: TraceCacheLimits) {
        self.limits = limits;
        if limits.is_disabled() {
            self.evict_to_limits(0, 0);
        } else {
            self.evict_to_limits(limits.max_files, limits.max_bytes);
        }
    }

    fn retain_active(&mut self, keep: impl Fn(&Path) -> bool) {
        let mut kept_bytes = 0usize;
        self.entries.retain(|path, entry| {
            if keep(path.as_path()) {
                kept_bytes = kept_bytes.saturating_add(entry.bytes);
                true
            } else {
                false
            }
        });
        self.bytes = kept_bytes;
    }

    /// Shed stale historical shapes older than `keep_floor` from cached entries (coldest first)
    /// when `self.bytes + reserve_bytes > max_bytes`, so a byte-capped cache holding 24h history
    /// trims old tails before refusing admission to active files or evicting whole entries.
    fn trim_for_budget(&mut self, reserve_bytes: usize, keep_floor: f64, t1: f64, max_bytes: usize) {
        if self.bytes.saturating_add(reserve_bytes) <= max_bytes
            || !keep_floor.is_finite()
            || !t1.is_finite()
        {
            return;
        }
        let cutoffs = [
            (t1 - 6.0 * HOUR).min(keep_floor),
            (t1 - 2.0 * HOUR).min(keep_floor),
            keep_floor,
        ];
        let mut order: Vec<(u64, PathBuf)> = self
            .entries
            .iter()
            .map(|(path, entry)| (entry.tick, path.clone()))
            .collect();
        order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for cutoff in cutoffs {
            if self.bytes.saturating_add(reserve_bytes) <= max_bytes {
                break;
            }
            for (_, path) in &order {
                if self.bytes.saturating_add(reserve_bytes) <= max_bytes {
                    break;
                }
                if let Some(entry) = self.entries.get_mut(path) {
                    let old_bytes = entry.bytes;
                    if prune_entry_mode(path, entry, cutoff, true) {
                        self.bytes = self.bytes.saturating_sub(old_bytes).saturating_add(entry.bytes);
                    }
                }
            }
        }
    }

    fn insert_with_limits(
        &mut self,
        path: PathBuf,
        entry: TraceShapeEntry,
        limits: TraceCacheLimits,
    ) {
        self.insert_with_budget(path, entry, limits, f64::NEG_INFINITY, f64::NEG_INFINITY);
    }

    fn insert_with_budget(
        &mut self,
        path: PathBuf,
        mut entry: TraceShapeEntry,
        limits: TraceCacheLimits,
        keep_floor: f64,
        t1: f64,
    ) {
        self.limits = limits;
        self.remove(&path);
        if limits.is_disabled() {
            self.evict_to_limits(0, 0);
            return;
        }
        if entry.bytes > limits.max_bytes {
            self.trim_for_budget(0, keep_floor, t1, limits.max_bytes);
            self.evict_to_limits(limits.max_files, limits.max_bytes);
            return;
        }
        self.trim_for_budget(entry.bytes, keep_floor, t1, limits.max_bytes);
        // A pass over more than the cache holds keeps what it read first and leaves the rest out. To drop its own earlier
        // files for the later ones held none of them by the next pass, which then read every transcript cold again.
        if let Some(pass) = self.pass {
            let (files, bytes) = self.entries.values().filter(|e| e.tick > pass)
                .fold((1, entry.bytes), |(n, b), e| (n + 1, b.saturating_add(e.bytes)));
            if files > limits.max_files || bytes > limits.max_bytes {
                return;
            }
        }
        entry.tick = self.next_tick();
        self.bytes = self.bytes.saturating_add(entry.bytes);
        self.entries.insert(path, entry);
        self.evict_to_limits(limits.max_files, limits.max_bytes);
    }
}

static TRACE_SHAPE_CACHE: OnceLock<Mutex<TraceShapeCache>> = OnceLock::new();

fn trace_shape_cache() -> &'static Mutex<TraceShapeCache> {
    TRACE_SHAPE_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![trace_shape_cache_census()]));
        Mutex::new(TraceShapeCache::default())
    })
}

/// One held transcript in the checkpoint. It is believed only as a held entry is: the same inode, and the same bytes before
/// `offset` (`tail`), else the transcript is read as if it were never held.
#[derive(Serialize, Deserialize)]
struct Kept<S> {
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// None: from the transcript's first record.
    covered_from: Option<f64>,
    prefix_end: Option<u64>,
    offset: u64,
    tail: [u8; 32],
    shapes: S,
}

/// The checkpoint's payload. Raise [`KEPT_VERSION`] whenever [`Shape`] or what `shape_of` puts in it changes: a field that is
/// absent reads as its default, so shapes of another build would draw wrong rows and say nothing.
#[derive(Serialize, Deserialize)]
struct KeptDoc<S> {
    v: u32,
    held: Vec<Kept<S>>,
}
const KEPT_VERSION: u32 = 3;

/// Put the shapes an earlier process held back in the cache, once a process: a restart then reads what was appended since,
/// not every transcript's last hours again. No checkpoint, one that does not
/// read, or one of another version is a cold start.
fn load_shapes(at: &Path, limits: TraceCacheLimits) {
    if limits.is_disabled() {
        return;
    }
    let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
    if cache.loaded.as_deref() == Some(at) {
        return;
    }
    cache.loaded = Some(at.to_path_buf());
    // fail-open-allow: the checkpoint is a copy of what the transcripts say; without it they are read again.
    let Some(doc) = fleetd_infra::checkpoint::load(at).ok()
        .and_then(|c| serde_json::from_slice::<KeptDoc<ShapeStore>>(&c.payload).ok())
        .filter(|doc| doc.v == KEPT_VERSION) else { return };
    for mut k in doc.held {
        if !k.shapes.is_valid() {
            continue;
        }
        k.shapes.shrink_to_fit();
        cache.scanned.insert((k.dev, k.ino), (k.prefix_end.unwrap_or(k.offset), k.offset));
        if cache.entries.contains_key(&k.path) {
            continue;
        }
        let bytes = entry_heap_bytes(&k.path, &k.shapes);
        cache.insert_with_limits(k.path, TraceShapeEntry {
            tick: 0, dev: k.dev, ino: k.ino, len: 0, mtime_ns: 0, ctime_ns: 0,
            covered_from: k.covered_from.unwrap_or(f64::NEG_INFINITY), prefix_end: k.prefix_end,
            offset: k.offset, tail_sha256: k.tail, shapes: k.shapes, bytes,
        }, limits);
    }
}

/// Write the held shapes once `every` new transcript bytes were scanned since the last write, so the writes follow the new
/// rows and not the draws.
fn keep_shapes(at: &Path, limits: TraceCacheLimits, every: u64) {
    let payload = {
        let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
        if limits.is_disabled() || cache.unkept < every {
            return;
        }
        cache.unkept = 0;
        let kept: Vec<Kept<&ShapeStore>> = cache.entries.iter().map(|(path, e)| Kept {
            path: path.clone(), dev: e.dev, ino: e.ino,
            covered_from: e.covered_from.is_finite().then_some(e.covered_from), prefix_end: e.prefix_end,
            offset: e.offset, tail: e.tail_sha256, shapes: &e.shapes,
        }).collect();
        serde_json::to_vec(&KeptDoc { v: KEPT_VERSION, held: kept })
    };
    if let Ok(payload) = payload {
        // fail-open-allow: an unwritten checkpoint costs the next start a cold read, never a wrong row.
        let _ = fleetd_infra::checkpoint::save(at, "fleetd-bones::trace", &[], &payload);
    }
}

/// Transcripts whose scanned bytes are remembered. Past it all are forgotten, which costs one more write; the files a draw
/// lists are far fewer.
const SCANNED_MAX: usize = 4096;

/// Count toward the next checkpoint the bytes of [from, to) no scan has read before. A window the cache cannot hold is
/// scanned again on every draw, and those bytes must not write the checkpoint again.
fn note_scanned((dev, ino): (u64, u64), from: u64, to: u64) {
    if to <= from {
        return;
    }
    let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
    if cache.scanned.len() >= SCANNED_MAX && !cache.scanned.contains_key(&(dev, ino)) {
        cache.scanned.clear();
    }
    let new = match cache.scanned.get_mut(&(dev, ino)) {
        Some(seen) => {
            let new = seen.0.saturating_sub(from) + to.saturating_sub(seen.1);
            *seen = (seen.0.min(from), seen.1.max(to));
            new
        }
        None => {
            cache.scanned.insert((dev, ino), (from, to));
            to - from
        }
    };
    cache.unkept = cache.unkept.saturating_add(new);
}

fn trace_shape_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let defaults = TraceCacheLimits::default();
    let r = Reading::new(
        "bones.trace.trace-shapes",
        "trace.rs:TRACE_SHAPE_CACHE",
        "trace.cache_max_files",
    )
    .bound(defaults.max_files)
    .bound_bytes(defaults.max_bytes as u64);
    let Some(cache) = TRACE_SHAPE_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    if let Ok(mut held) = cache.try_lock() {
        held.drop_idle();
    }
    r.read(cache, |r, st| {
        r.bound(st.limits.max_files)
            .bound_bytes(st.limits.max_bytes as u64)
            .entries(st.entries.len())
            .bytes(st.bytes as u64)
    })
}

#[cfg(all(test, unix))]
fn file_dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

#[cfg(all(test, not(unix)))]
fn file_dev_ino(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn entry_heap_bytes(path: &Path, shapes: &ShapeStore) -> usize {
    std::mem::size_of::<(PathBuf, TraceShapeEntry)>()
        .saturating_add(path.as_os_str().len())
        .saturating_add(shapes.heap_bytes())
}

fn read_tail_sha256(file: &mut File, end_offset: u64) -> std::io::Result<[u8; 32]> {
    if end_offset == 0 {
        return Ok(fleetd_infra::crypto::sha256(&[&[]]));
    }
    let tail_len = usize::try_from(end_offset.min(TRACE_TAIL_HASH_BYTES as u64))
        .unwrap_or(TRACE_TAIL_HASH_BYTES);
    let start = end_offset.saturating_sub(tail_len as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0u8; TRACE_TAIL_HASH_BYTES];
    file.read_exact(&mut buf[..tail_len])?;
    Ok(fleetd_infra::crypto::sha256(&[&buf[..tail_len]]))
}

fn prune_entry(path: &Path, entry: &mut TraceShapeEntry, prune_before: f64) -> bool {
    prune_entry_mode(path, entry, prune_before, false)
}

fn prune_entry_mode(path: &Path, entry: &mut TraceShapeEntry, prune_before: f64, shrink_tight: bool) -> bool {
    let pruned = prune_before > entry.covered_from && entry.shapes.ops.iter().any(|op| op.at < prune_before);
    if pruned {
        entry.shapes = entry.shapes.compact_filtered(|op| op.at >= prune_before);
        entry.covered_from = entry.covered_from.max(prune_before);
        entry.prefix_end = None;
    }
    let shrink = !pruned && entry.shapes.over_allocated(shrink_tight);
    if !pruned && !shrink {
        return false;
    }
    if shrink {
        entry.shapes.shrink_to_fit();
    }
    entry.bytes = entry_heap_bytes(path, &entry.shapes);
    true
}

fn collect_window(shapes: &ShapeStore, lo: f64, hi: f64) -> ShapeStore {
    shapes.compact_filtered(|op| (lo..=hi).contains(&op.at))
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Find the first unescaped `"timestamp": "<ISO-8601>"` inside `buf` without allocating or parsing JSON.
fn find_unescaped_ts(buf: &[u8]) -> Option<f64> {
    const NEEDLE: &[u8] = b"\"timestamp\":";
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
        if i >= buf.len() || buf[i] != b'"' {
            continue;
        }
        let start = i + 1;
        let Some(end_rel) = buf[start..].iter().position(|&b| b == b'"') else {
            continue;
        };
        if (10..=40).contains(&end_rel) {
            if let Ok(stamp) = std::str::from_utf8(&buf[start..start + end_rel]) {
                if let Some(at) = epoch(stamp) {
                    return Some(at);
                }
            }
        }
    }
    None
}

fn stamp_of(raw: &[u8]) -> Option<f64> {
    if let Some(at) = find_unescaped_ts(&raw[..raw.len().min(4096)]) {
        return Some(at);
    }
    if raw.len() > 4096 {
        return find_unescaped_ts(&raw[raw.len() - 4096..]);
    }
    None
}

/// Fast byte pre-filter for high-volume non-trace Claude transcript telemetry types that carry no trace events
/// (`shape_of` / `draw_line` only consume `assistant`, `user`, `attachment`, `system`, and `queue-operation`).
fn is_ignored_record_type(raw: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"type\":";
    let head = &raw[..raw.len().min(256)];
    let Some(idx) = head.windows(NEEDLE.len()).position(|w| w == NEEDLE) else {
        return false;
    };
    let mut i = idx + NEEDLE.len();
    while i < head.len() && matches!(head[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= head.len() || head[i] != b'"' {
        return false;
    }
    let start = i + 1;
    let Some(end_rel) = head[start..].iter().position(|&b| b == b'"') else {
        return false;
    };
    matches!(
        &head[start..start + end_rel],
        b"file-history-snapshot"
            | b"data-flow-records"
            | b"api-request-blob"
            | b"api-request"
            | b"api-request-route"
            | b"api-request-shape"
            | b"progress"
            | b"last-prompt"
            | b"call-started"
    )
}

/// Probe a bounded 16 KiB window at `offset` (stepping forward by exponentially growing strides if `offset` lands
/// inside a multi-MiB snapshot/flow line) and return `(timestamp, probe_offset)` of the first stamped record found.
/// Only when sparse strides run past `limit` inside a small trailing span (`<= 4 * GRAIN`) does it scan forward
/// to the next newline checking its tail 4 KiB so a giant snapshot right before a short recent tail is never missed.
fn probe_ts_bounded(file: &mut File, offset: u64, limit: u64) -> Option<(f64, u64)> {
    let mut buf = [0u8; SEEK_PROBE_CHUNK];
    for &stride in &SEEK_PROBE_STRIDES {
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
        let ts = if pos > 0 {
            slice
                .iter()
                .position(|&b| b == b'\n')
                .and_then(|nl| find_unescaped_ts(&slice[nl + 1..]))
                .or_else(|| find_unescaped_ts(slice))
        } else {
            find_unescaped_ts(slice)
        };
        if let Some(at) = ts {
            return Some((at, pos));
        }
    }
    if limit.saturating_sub(offset) <= 4 * GRAIN {
        let mut scan_buf = [0u8; 64 * 1024];
        let mut tail = Vec::with_capacity(8192);
        let mut pos = offset;
        while pos < limit {
            let Ok(n) = fleetd_infra::fs::read_bounded_at(file, pos, limit, &mut scan_buf) else {
                return None;
            };
            if n == 0 {
                break;
            }
            let chunk = &scan_buf[..n];
            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                let part = &chunk[..=nl];
                pos += part.len() as u64;
                tail.extend_from_slice(part);
                if tail.len() > 4096 {
                    let drop_n = tail.len() - 4096;
                    tail.drain(..drop_n);
                }
                let ts = find_unescaped_ts(&tail).or_else(|| {
                    let rest = &chunk[nl + 1..];
                    find_unescaped_ts(&rest[..rest.len().min(4096)])
                });
                if let Some(at) = ts {
                    return Some((at, pos));
                }
                tail.clear();
            } else {
                pos += n as u64;
                tail.extend_from_slice(chunk);
                if tail.len() > 4096 {
                    let drop_n = tail.len() - 4096;
                    tail.drain(..drop_n);
                }
            }
        }
    }
    None
}

/// A line boundary at or before the first line stamped at or after `since` within `[0, limit]`: gallops backwards
/// from `limit` in powers of `SEEK_STOP_SPAN` and bisects down to `<= SEEK_STOP_SPAN` with bounded 16 KiB probes so
/// multi-GiB transcripts with multi-MiB snapshot lines never read hundreds of MiB during seek and mid-size files
/// skip stale prefixes cleanly. Returns 0 for small files or when timestamps are absent.
fn seek(fh: &mut BufReader<File>, limit: u64, since: f64) -> u64 {
    if limit <= SEEK_STOP_SPAN {
        return 0;
    }
    // A transcript that began inside the window (a new helper's) is read whole: one probe says so.
    let mut head = [0u8; SEEK_PROBE_CHUNK];
    if fleetd_infra::fs::read_bounded_at(fh.get_mut(), 0, limit, &mut head).is_ok_and(|n| find_unescaped_ts(&head[..n]).is_some_and(|ts| ts >= since)) {
        return 0;
    }
    let mut step = SEEK_STOP_SPAN;
    let mut hi = limit;
    let mut lo;
    loop {
        let cand = limit.saturating_sub(step);
        if let Some((ts, found_at)) = probe_ts_bounded(fh.get_mut(), cand, limit) {
            if ts < since {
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
    while hi.saturating_sub(lo) > SEEK_STOP_SPAN {
        let mid = lo + (hi - lo) / 2;
        match probe_ts_bounded(fh.get_mut(), mid, limit) {
            Some((ts, found_at)) if ts < since => {
                lo = if found_at < hi { mid.max(found_at) } else { mid };
            }
            _ => hi = mid,
        }
    }
    if lo == 0 {
        return 0;
    }
    // If `lo` already sits right after a newline (e.g. from tail-newline fallback), start there without skipping a line.
    let mut prev = [0u8; 1];
    if fleetd_infra::fs::read_bounded_at(fh.get_mut(), lo - 1, lo, &mut prev).ok() == Some(1) && prev[0] == b'\n' {
        return lo.min(limit);
    }
    if fh.seek(SeekFrom::Start(lo)).is_err() {
        return 0;
    }
    let mut skip = Vec::new();
    let next = lo + fh.read_until(b'\n', &mut skip).map_or(0, |n| n as u64);
    next.min(limit)
}

struct ScanResult {
    shapes: ShapeStore,
    end_pos: u64,
    reached_eof: bool,
    first_kept_offset: Option<u64>,
    skipped_earlier: bool,
    out_of_order_skip: bool,
}

fn scan_shapes_range(
    fh: &mut BufReader<File>,
    start_off: u64,
    end_limit: Option<u64>,
    keep_from: f64,
    hi: f64,
) -> ScanResult {
    let mut builder = ShapeBuilder::default();
    if fh.seek(SeekFrom::Start(start_off)).is_err() {
        return ScanResult {
            shapes: builder.finish(),
            end_pos: start_off,
            reached_eof: false,
            first_kept_offset: None,
            skipped_earlier: false,
            out_of_order_skip: false,
        };
    }
    let mut pos = start_off;
    let mut raw = Vec::new();
    let mut reached_eof = false;
    let mut first_kept_offset = None;
    let mut skipped_earlier = false;
    let mut out_of_order_skip = false;
    loop {
        if end_limit.is_some_and(|stop| pos >= stop) {
            reached_eof = true;
            break;
        }
        let line_start = pos;
        raw.clear();
        match fh.read_until(b'\n', &mut raw) {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Ok(_) if !raw.ends_with(b"\n") => {
                reached_eof = true;
                break;
            }
            Ok(n) => {
                pos += n as u64;
            }
            Err(_) => {
                reached_eof = false;
                break;
            }
        }
        if is_ignored_record_type(&raw) {
            continue;
        }
        match stamp_of(&raw) {
            Some(at) if at > hi => break,
            Some(at) if at < keep_from => {
                skipped_earlier = true;
                if first_kept_offset.is_some() {
                    out_of_order_skip = true;
                }
                continue;
            }
            _ => {}
        }
        let Ok(rec) = serde_json::from_slice::<Value>(&raw) else { continue };
        match builder.push_record(&rec, keep_from) {
            Some(true) => {
                first_kept_offset.get_or_insert(line_start);
            }
            Some(false) => {
                skipped_earlier = true;
                if first_kept_offset.is_some() {
                    out_of_order_skip = true;
                }
            }
            None => {}
        }
    }
    ScanResult {
        shapes: builder.finish(),
        end_pos: pos,
        reached_eof,
        first_kept_offset,
        skipped_earlier,
        out_of_order_skip,
    }
}

fn scan_shapes_from(fh: &mut BufReader<File>, start_off: u64, keep_from: f64, hi: f64) -> ScanResult {
    scan_shapes_range(fh, start_off, None, keep_from, hi)
}

fn shapes(path: &Path, t0: f64, t1: f64, limits: TraceCacheLimits, failures: &mut Vec<String>) -> ShapeStore {
    let (lo, hi) = (t0 - HOUR, t1 + HOUR);
    let prune_before = lo.min(t1 - TRACE_SHAPE_RETAIN_S) - HOUR;
    // A transcript packed in part or whole opens as a scratch copy of all its rows.
    let open = |path: &Path| if transcript::partly_packed(path) { transcript::open_own(path) } else { open(path) };
    if limits.is_disabled() {
        trace_shape_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_limits(limits);
        let file = match open(path) {
            Ok(f) => f,
            Err(e) => {
                failures.push(format!("{}: {e}", path.display()));
                return ShapeStore::default();
            }
        };
        let file_len = file.metadata().ok().map_or(0, |m| m.len());
        let mut fh = BufReader::new(file);
        let start_off = seek(&mut fh, file_len, lo);
        let scan = scan_shapes_from(&mut fh, start_off, lo, hi);
        if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && scan.end_pos > start_off {
            fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), start_off, scan.end_pos - start_off);
        }
        return collect_window(&scan.shapes, lo, hi);
    }

    // Settled stat fast-path: unchanged transcripts past the 2 s racy window hit cache with 0 bytes read
    // and no open() syscall; symlinks/non-regular/empty files evict immediately (fail-closed).
    match std::fs::symlink_metadata(path) {
        Ok(smeta) if smeta.file_type().is_file() => {
            let (sdev, sino, slen, smtime_ns, sctime_ns, settled) = chat_meta_stamp(&smeta);
            if slen == 0 && !transcript::partly_packed(path) {
                trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                return ShapeStore::default();
            }
            if settled {
                let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
                let st = &mut *cache;
                st.limits = limits;
                let hit_ok = st.entries.get(path).is_some_and(|e| {
                    e.dev == sdev
                        && e.ino == sino
                        && e.len == slen
                        && e.mtime_ns == smtime_ns
                        && e.ctime_ns == sctime_ns
                        && e.offset == slen
                        && e.covered_from <= lo
                });
                if hit_ok {
                    let next_tick = st.next_tick();
                    let mut hit = None;
                    if let Some(entry) = st.entries.get_mut(path) {
                        entry.tick = next_tick;
                        let old_bytes = entry.bytes;
                        if prune_entry(path, entry, prune_before) {
                            let new_bytes = entry.bytes;
                            st.bytes = st.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                        }
                        hit = Some(collect_window(&entry.shapes, lo, hi));
                    }
                    st.trim_for_budget(0, lo, t1, limits.max_bytes);
                    st.evict_to_limits(limits.max_files, limits.max_bytes);
                    if let Some(out) = hit {
                        return out;
                    }
                }
            }
        }
        _ => {
            trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
        }
    }

    // The scratch copy of a packed one has a stat of its own, so what is held of it goes by the file on disk, as it was
    // before the copy: read whole again when that changes, never extended.
    let packed = transcript::partly_packed(path).then(|| std::fs::symlink_metadata(path).ok());
    let mut file = match open(path) {
        Ok(f) => f,
        Err(e) => {
            trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            failures.push(format!("{}: {e}", path.display()));
            return ShapeStore::default();
        }
    };
    let copied = file.metadata().ok();
    let file_len = copied.as_ref().map_or(0, |m| m.len());
    let fstamp = packed.as_ref().unwrap_or(&copied).as_ref().map(chat_meta_stamp);
    let disk_len = fstamp.map_or(0, |s| s.2);
    let dev_ino = fstamp.map(|s| (s.0, s.1));
    let (fmtime_ns, fctime_ns) = fstamp.map_or((0, 0), |s| (s.3, s.4));
    let is_still_same = |dev: u64, ino: u64, len: u64, mtime_ns: i128, ctime_ns: i128| {
        std::fs::symlink_metadata(path).ok().is_some_and(|m| {
            m.file_type().is_file() && {
                let (d2, i2, l2, m2, c2, _) = chat_meta_stamp(&m);
                (d2, i2, l2, m2, c2) == (dev, ino, len, mtime_ns, ctime_ns)
            }
        })
    };

    // Check warm cache candidate under a brief lock; perform all disk I/O unlocked.
    enum WarmPlan {
        Covered,
        ExtendPrefix(u64),
    }
    let candidate = dev_ino.filter(|_| packed.is_none()).and_then(|(dev, ino)| {
        let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.entries.get(path).and_then(|e| {
            if e.dev != dev || e.ino != ino || file_len < e.offset {
                return None;
            }
            let plan = if e.covered_from <= lo {
                Some(WarmPlan::Covered)
            } else {
                e.prefix_end.filter(|&p| p > 0 && p <= e.offset).map(WarmPlan::ExtendPrefix)
            };
            plan.map(|p| (p, dev, ino, e.offset, e.tail_sha256, e.covered_from))
        })
    });

    if let Some((plan, dev, ino, cached_offset, cached_tail, cached_covered_from)) = candidate {
        if read_tail_sha256(&mut file, cached_offset).ok() == Some(cached_tail) {
            match plan {
                WarmPlan::Covered if file_len == cached_offset => {
                    let still_same = is_still_same(dev, ino, file_len, fmtime_ns, fctime_ns);
                    let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let st = &mut *cache;
                    st.limits = limits;
                    let next_tick = st.next_tick();
                    let mut hit = None;
                    if let Some(entry) = st.entries.get_mut(path) {
                        if entry.dev == dev
                            && entry.ino == ino
                            && entry.offset == cached_offset
                            && entry.tail_sha256 == cached_tail
                            && entry.covered_from <= lo
                        {
                            entry.tick = next_tick;
                            if still_same {
                                entry.len = file_len;
                                entry.mtime_ns = fmtime_ns;
                                entry.ctime_ns = fctime_ns;
                            }
                            let old_bytes = entry.bytes;
                            if prune_entry(path, entry, prune_before) {
                                let new_bytes = entry.bytes;
                                st.bytes = st.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                            }
                            hit = Some(collect_window(&entry.shapes, lo, hi));
                        }
                    }
                    st.trim_for_budget(0, lo, t1, limits.max_bytes);
                    st.evict_to_limits(limits.max_files, limits.max_bytes);
                    if let Some(out) = hit {
                        return out;
                    }
                }
                WarmPlan::Covered => {
                    let mut fh = BufReader::new(file);
                    let delta = scan_shapes_from(&mut fh, cached_offset, cached_covered_from, hi);
                    note_scanned((dev, ino), cached_offset, delta.end_pos);
                    let new_tail = if delta.reached_eof {
                        if delta.end_pos == cached_offset {
                            Ok(cached_tail)
                        } else {
                            read_tail_sha256(fh.get_mut(), delta.end_pos)
                        }
                    } else {
                        Err(std::io::Error::other("partial scan"))
                    };
                    if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && delta.end_pos > cached_offset {
                        fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), cached_offset, delta.end_pos - cached_offset);
                    }
                    file = fh.into_inner();
                    let still_same = is_still_same(dev, ino, file_len, fmtime_ns, fctime_ns);
                    let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let st = &mut *cache;
                    st.limits = limits;
                    let next_tick = st.next_tick();
                    let mut hit = None;
                    let mut evict_oversize = false;
                    if let Some(entry) = st.entries.get_mut(path) {
                        if entry.dev == dev
                            && entry.ino == ino
                            && entry.offset == cached_offset
                            && entry.tail_sha256 == cached_tail
                            && entry.covered_from <= lo
                        {
                            entry.tick = next_tick;
                            if delta.reached_eof {
                                if let Ok(tail_sha256) = new_tail {
                                    let old_bytes = entry.bytes;
                                    if delta.skipped_earlier || delta.out_of_order_skip {
                                        entry.prefix_end = None;
                                    }
                                    entry.shapes.append_store(&delta.shapes);
                                    prune_entry(path, entry, prune_before);
                                    entry.offset = delta.end_pos;
                                    entry.tail_sha256 = tail_sha256;
                                    if still_same {
                                        entry.len = file_len;
                                        entry.mtime_ns = fmtime_ns;
                                        entry.ctime_ns = fctime_ns;
                                    } else {
                                        entry.len = 0;
                                        entry.mtime_ns = 0;
                                        entry.ctime_ns = 0;
                                    }
                                    entry.bytes = entry_heap_bytes(path, &entry.shapes);
                                    if entry.bytes > limits.max_bytes {
                                        prune_entry_mode(path, entry, lo, true);
                                    }
                                    let new_bytes = entry.bytes;
                                    st.bytes = st.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                                    hit = Some(collect_window(&entry.shapes, lo, hi));
                                    if new_bytes > limits.max_bytes {
                                        evict_oversize = true;
                                    }
                                } else {
                                    evict_oversize = true;
                                }
                            } else {
                                let mut b = ShapeBuilder::default();
                                b.copy_filtered_from(&entry.shapes, |op| (lo..=hi).contains(&op.at));
                                b.copy_filtered_from(&delta.shapes, |op| (lo..=hi).contains(&op.at));
                                hit = Some(b.finish());
                            }
                        }
                    }
                    if evict_oversize {
                        st.remove(path);
                    }
                    st.trim_for_budget(0, lo, t1, limits.max_bytes);
                    st.evict_to_limits(limits.max_files, limits.max_bytes);
                    if let Some(out) = hit {
                        return out;
                    }
                }
                WarmPlan::ExtendPrefix(old_prefix_end) => {
                    let mut fh = BufReader::new(file);
                    let new_start = seek(&mut fh, old_prefix_end, lo);
                    let prefix = scan_shapes_range(&mut fh, new_start, Some(old_prefix_end), lo, hi);
                    note_scanned((dev, ino), new_start, prefix.end_pos);
                    if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && prefix.end_pos > new_start {
                        fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), new_start, prefix.end_pos - new_start);
                    }
                    let prefix_complete = prefix.reached_eof && prefix.end_pos == old_prefix_end;
                    let delta = (prefix_complete && file_len > cached_offset).then(|| {
                        let d = scan_shapes_from(&mut fh, cached_offset, lo, hi);
                        note_scanned((dev, ino), cached_offset, d.end_pos);
                        if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && d.end_pos > cached_offset {
                            fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), cached_offset, d.end_pos - cached_offset);
                        }
                        d
                    });
                    let new_tail = match &delta {
                        None if prefix_complete => Ok(cached_tail),
                        Some(d) if d.reached_eof => {
                            if d.end_pos == cached_offset {
                                Ok(cached_tail)
                            } else {
                                read_tail_sha256(fh.get_mut(), d.end_pos)
                            }
                        }
                        _ => Err(std::io::Error::other("partial extend")),
                    };
                    file = fh.into_inner();
                    if prefix_complete {
                        let still_same = is_still_same(dev, ino, file_len, fmtime_ns, fctime_ns);
                        let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
                        let st = &mut *cache;
                        st.limits = limits;
                        let next_tick = st.next_tick();
                        let mut hit = None;
                        let mut evict_oversize = false;
                        if let Some(entry) = st.entries.get_mut(path) {
                            if entry.dev == dev
                                && entry.ino == ino
                                && entry.offset == cached_offset
                                && entry.tail_sha256 == cached_tail
                                && entry.prefix_end == Some(old_prefix_end)
                            {
                                entry.tick = next_tick;
                                match (delta, new_tail) {
                                    (delta_opt, Ok(tail_sha256)) => {
                                        let old_bytes = entry.bytes;
                                        let mut b = ShapeBuilder::default();
                                        b.copy_filtered_from(&prefix.shapes, |_| true);
                                        b.copy_filtered_from(&entry.shapes, |_| true);
                                        let mut delta_bad_order = false;
                                        let new_offset = if let Some(d) = delta_opt {
                                            delta_bad_order = d.skipped_earlier || d.out_of_order_skip;
                                            b.copy_filtered_from(&d.shapes, |_| true);
                                            d.end_pos
                                        } else {
                                            cached_offset
                                        };
                                        entry.shapes = b.finish();
                                        entry.covered_from = if new_start == 0 && !prefix.skipped_earlier && !delta_bad_order {
                                            f64::NEG_INFINITY
                                        } else {
                                            lo
                                        };
                                        entry.prefix_end = if prefix.out_of_order_skip || delta_bad_order {
                                            None
                                        } else {
                                            Some(prefix.first_kept_offset.unwrap_or(old_prefix_end))
                                        };
                                        entry.offset = new_offset;
                                        entry.tail_sha256 = tail_sha256;
                                        if still_same {
                                            entry.len = file_len;
                                            entry.mtime_ns = fmtime_ns;
                                            entry.ctime_ns = fctime_ns;
                                        } else {
                                            entry.len = 0;
                                            entry.mtime_ns = 0;
                                            entry.ctime_ns = 0;
                                        }
                                        prune_entry(path, entry, prune_before);
                                        entry.bytes = entry_heap_bytes(path, &entry.shapes);
                                        if entry.bytes > limits.max_bytes {
                                            prune_entry_mode(path, entry, lo, true);
                                        }
                                        let new_bytes = entry.bytes;
                                        st.bytes = st.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                                        hit = Some(collect_window(&entry.shapes, lo, hi));
                                        if new_bytes > limits.max_bytes {
                                            evict_oversize = true;
                                        }
                                    }
                                    (Some(d), Err(_)) => {
                                        let mut b = ShapeBuilder::default();
                                        b.copy_filtered_from(&prefix.shapes, |op| (lo..=hi).contains(&op.at));
                                        b.copy_filtered_from(&entry.shapes, |op| (lo..=hi).contains(&op.at));
                                        b.copy_filtered_from(&d.shapes, |op| (lo..=hi).contains(&op.at));
                                        hit = Some(b.finish());
                                    }
                                    (None, Err(_)) => {
                                        evict_oversize = true;
                                    }
                                }
                            }
                        }
                        if evict_oversize {
                            st.remove(path);
                        }
                        st.trim_for_budget(0, lo, t1, limits.max_bytes);
                        st.evict_to_limits(limits.max_files, limits.max_bytes);
                        if let Some(out) = hit {
                            return out;
                        }
                    }
                }
            }
        }
    }

    // Cold path: evict any stale entry, seek to `lo`, and scan forward.
    {
        let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.remove(path);
        cache.apply_limits(limits);
    }
    let mut fh = BufReader::new(file);
    let start_off = seek(&mut fh, file_len, lo);
    let scan = scan_shapes_from(&mut fh, start_off, lo, hi);
    if let Some(id) = dev_ino {
        note_scanned(id, start_off, scan.end_pos);
    }
    let tail_sha256 = if scan.reached_eof && dev_ino.is_some() {
        read_tail_sha256(fh.get_mut(), scan.end_pos).ok()
    } else {
        None
    };
    if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && scan.end_pos > start_off {
        fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), start_off, scan.end_pos - start_off);
    }
    drop(fh);
    let out = collect_window(&scan.shapes, lo, hi);
    if let (Some((dev, ino)), Some(tail_sha256)) = (dev_ino, tail_sha256) {
        let still_same = is_still_same(dev, ino, disk_len, fmtime_ns, fctime_ns);
        let (cached_len, cached_mtime_ns, cached_ctime_ns) = if still_same {
            (disk_len, fmtime_ns, fctime_ns)
        } else {
            (0, 0, 0)
        };
        let mut cached_shapes = scan.shapes;
        cached_shapes.shrink_to_fit();
        let bytes = entry_heap_bytes(path, &cached_shapes);
        let covered_from = if start_off == 0 && !scan.skipped_earlier {
            f64::NEG_INFINITY
        } else {
            lo
        };
        let prefix_end = if scan.out_of_order_skip || packed.is_some() {
            None
        } else {
            Some(scan.first_kept_offset.unwrap_or(scan.end_pos))
        };
        trace_shape_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert_with_budget(
                path.to_path_buf(),
                TraceShapeEntry {
                    tick: 0,
                    dev,
                    ino,
                    len: cached_len,
                    mtime_ns: cached_mtime_ns,
                    ctime_ns: cached_ctime_ns,
                    covered_from,
                    prefix_end,
                    offset: if packed.is_some() { disk_len } else { scan.end_pos },
                    tail_sha256,
                    shapes: cached_shapes,
                    bytes,
                },
                limits,
                lo,
                t1,
            );
    }
    out
}

fn dirs(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let mut out: Vec<(String, PathBuf, bool)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
        .collect();
    out.sort();
    out
}

fn session_files(homes: &[PathBuf], want: &BTreeSet<&str>, fresh_after: f64) -> Vec<(PathBuf, String, String, Option<String>)> {
    let fresh = |p: &Path| std::fs::metadata(p).map_or(true, |m| m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).is_some_and(|d| d.as_secs_f64() >= fresh_after));
    let mut roots: Vec<PathBuf> = Vec::new();
    for home in homes {
        if let Ok(real) = std::fs::canonicalize(home.join("projects")) {
            if real.is_dir() && !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    let mut out = Vec::new();
    for root in roots {
        for (_, project, _) in dirs(&root).into_iter().filter(|d| d.2) {
            for (name, path, is_dir) in dirs(&project) {
                if let Some(session) = transcript::stem(&name).filter(|s| want.contains(s)) {
                    if fresh(&path) { out.push((path, session.to_owned(), LEAD.to_owned(), None)); }
                } else if is_dir && name != "memory" && want.contains(name.as_str()) {
                    for (file, sub, _) in dirs(&path.join("subagents")) {
                        let Some(agent) = transcript::stem(&file).and_then(|f| f.strip_prefix("agent-")) else { continue };
                        if !fresh(&sub) { continue; }
                        let meta = fleetd_infra::filecache::read_bounded(&transcript::plain_name(&sub).with_extension("meta.json"), 65536).ok()
                            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                            .and_then(|d| d["agentType"].as_str().map(str::to_owned));
                        out.push((sub, name.clone(), agent.to_owned(), meta));
                    }
                }
            }
        }
    }
    out
}

/// The session a transcript path from `session_files` belongs to: `<project>/<session>.jsonl` for a lead,
/// `<project>/<session>/subagents/agent-<id>.jsonl` for a helper, packed or not.
fn session_of(path: &Path) -> Option<&str> {
    let parent = path.parent()?;
    if parent.file_name()? == "subagents" {
        parent.parent()?.file_name()?.to_str()
    } else {
        transcript::stem(path.file_name()?.to_str()?)
    }
}

#[derive(Default)]
struct Trace {
    events: Vec<Value>,
    pids: HashMap<String, i64>,
    tids: HashMap<(String, String), i64>,
    flow_id: i64,
    counts: Map<String, Value>,
    edges: Map<String, Value>,
}

fn bump(map: &mut Map<String, Value>, kind: &str) {
    let n = map.get(kind).and_then(Value::as_u64).unwrap_or(0);
    map.insert(kind.into(), json!(n + 1));
}

impl Trace {
    fn pid(&mut self, seat: &str) -> i64 {
        if let Some(pid) = self.pids.get(seat) {
            return *pid;
        }
        let pid = PID_BASE + self.pids.len() as i64;
        self.pids.insert(seat.into(), pid);
        self.events.push(json!({"ph": "M", "name": "process_name", "pid": pid, "tid": 0, "args": {"name": seat}}));
        pid
    }

    fn tid(&mut self, seat: &str, line: &str, label: &str) -> (i64, i64) {
        let pid = self.pid(seat);
        let key = (seat.to_owned(), line.to_owned());
        if let Some(tid) = self.tids.get(&key) {
            return (pid, *tid);
        }
        let tid = self.tids.len() as i64 + 1;
        self.tids.insert(key, tid);
        self.events.push(json!({"ph": "M", "name": "thread_name", "pid": pid, "tid": tid, "args": {"name": label}}));
        (pid, tid)
    }

    fn add(&mut self, kind: &str, ev: Value) {
        bump(&mut self.counts, kind);
        self.events.push(ev);
    }

    /// A flow arrow from (pid, tid, at) to (pid, tid, at).
    fn flow(&mut self, kind: &str, src: (i64, i64, f64), dst: (i64, i64, f64)) {
        self.flow_args(kind, src, dst, None);
    }

    /// A flow arrow carrying structured id/metadata args (never message text).
    fn flow_args(&mut self, kind: &str, src: (i64, i64, f64), dst: (i64, i64, f64), args: Option<Value>) {
        self.flow_id += 1;
        bump(&mut self.edges, kind);
        for (ph, (pid, tid, at)) in [("s", src), ("f", dst)] {
            let mut ev = json!({"ph": ph, "name": kind, "cat": "edge", "id": self.flow_id, "pid": pid, "tid": tid, "ts": us(at)});
            if ph == "f" {
                ev["bp"] = json!("e");
            }
            if let Some(a) = &args {
                ev["args"] = a.clone();
            }
            self.events.push(ev);
        }
    }

    fn document(self, t0: f64, t1: f64, notes: Vec<String>) -> Value {
        json!({"traceEvents": self.events, "displayTimeUnit": "ms",
               "otherData": {"from": epoch_ts(t0), "until": epoch_ts(t1), "events": self.counts, "edges": self.edges,
                             "notes": notes, "made_by": "fleetd-bones trace"}})
    }
}

struct Line {
    pid: i64,
    tid: i64,
    requests: Vec<(f64, f64)>,
    spawns: Vec<(String, &'static str, f64)>,
}

#[allow(clippy::too_many_arguments)]
fn draw_line(tr: &mut Trace, seat: &str, session: &str, agent: &str, kind: Option<&str>, store: &ShapeStore, (t0, t1): (f64, f64),
             seen: &mut (BTreeSet<String>, BTreeSet<String>)) -> Line {
    let label = if agent == LEAD { format!("lead {}", cut(session, 8)) } else { format!("agent {} {}", cut(agent, 8), kind.unwrap_or("-")) };
    let line = format!("{session}\u{0}{agent}");
    let (pid, tid) = tr.tid(seat, &line, &label);
    let (_, turns) = tr.tid(seat, &format!("{line}\u{0}turns"), &format!("{label} turns"));
    let mut out = Line { pid, tid, requests: vec![], spawns: vec![] };
    let (mut open, mut last_input) = (HashMap::new(), None::<f64>);
    let mut msgs: Vec<(f64, f64, CompactReq)> = Vec::new();
    let mut msg_pos: HashMap<&str, usize> = HashMap::new();
    for &op in &store.ops {
        let at = op.at;
        let op_kind = op.kind();
        match op.tag() {
            TAG_REQ => {
                let req = store.reqs[op.a() as usize];
                let mid = store.str_at(req.mid);
                if let Some(&idx) = msg_pos.get(mid) {
                    msgs[idx].1 = msgs[idx].1.max(at);
                } else {
                    let idx = msgs.len();
                    msg_pos.insert(mid, idx);
                    msgs.push((last_input.unwrap_or(at), at, req));
                }
            }
            TAG_BARE => {
                if op_kind.is_input() {
                    last_input = Some(at);
                }
            }
            TAG_TOOL => {
                if op_kind.is_input() {
                    last_input = Some(at);
                }
                let id = store.str_at(op.a());
                let name = store.str_at(op.b());
                open.entry(id).or_insert((at, name));
            }
            TAG_RESULT => {
                if op_kind.is_input() {
                    last_input = Some(at);
                }
                let id = store.str_at(op.a());
                let Some((began, name)) = open.remove(id) else { continue };
                if !seen.1.insert(id.to_string()) {
                    continue;
                }
                if began <= t1 && at >= t0 {
                    tr.add("tool call", json!({"ph": "b", "name": name, "cat": "tool", "id": id, "pid": pid, "tid": tid, "ts": us(began),
                                               "args": {"tool_use_id": id, "error": op.is_error()}}));
                    tr.events.push(json!({"ph": "e", "name": name, "cat": "tool", "id": id, "pid": pid, "tid": tid, "ts": us(at).max(us(began) + 1)}));
                }
                if op.b() != NO_SYM {
                    let ag = store.str_at(op.b());
                    out.spawns.push((ag.to_owned(), if SPAWN_TOOLS.contains(&name) { "spawn" } else { "message" }, began));
                }
            }
            TAG_TURN_MS => {
                if op_kind.is_input() {
                    last_input = Some(at);
                }
                let ms = store.turn_ms[op.a() as usize];
                if at >= t0 && at - ms / 1000.0 <= t1 {
                    tr.add("turn", json!({"ph": "X", "name": "turn", "cat": "turn", "pid": pid, "tid": turns, "ts": us(at - ms / 1000.0),
                                          "dur": ((ms * 1000.0) as i64).max(1)}));
                }
            }
            TAG_NOTE => {
                if op_kind.is_input() {
                    last_input = Some(at);
                }
                if (t0..=t1).contains(&at) {
                    let drawn = match op_kind {
                        Kind::Attachment => Some(("hook", "hook", "hook context ")),
                        Kind::Queue => Some(("queue", "queue", "queue ")),
                        Kind::User => Some(("turn origin", "turn", "input ")),
                        Kind::System | Kind::Other => None,
                    };
                    if let Some((kind, cat, word)) = drawn {
                        let what = store.str_at(op.a());
                        tr.add(kind, json!({"ph": "i", "s": "t", "name": format!("{word}{what}"), "cat": cat, "pid": pid, "tid": turns, "ts": us(at)}));
                    }
                }
            }
            _ => {}
        }
    }
    msgs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut prior: Option<f64> = None;
    for (mut start, end, req) in msgs {
        let mid = store.str_at(req.mid);
        if end < t0 || start > t1 || !seen.0.insert(mid.to_string()) {
            continue;
        }
        if let Some(p) = prior.filter(|p| start < *p) {
            start = p.min(end);
        }
        prior = Some(end);
        let [unc, read, w5, w1, outp] = req.n;
        let ctx = unc + read + w5 + w1;
        let model = store.str_at(req.model);
        tr.add("request", json!({"ph": "X", "name": format!("request {model}"), "cat": "request", "pid": pid, "tid": tid,
            "ts": us(start), "dur": (us(end) - us(start)).max(1),
            "args": {"model": model, "uncached": unc, "cached_read": read, "cache_write_5m": w5, "cache_write_1h": w1, "output": outp, "context": ctx}}));
        tr.add("context", json!({"ph": "C", "name": format!("context {label}"), "pid": pid, "tid": tid, "ts": us(end),
                                 "args": {"context": ctx, "cached_read": read}}));
        out.requests.push((start, end));
    }
    out
}

fn inside((start, end): (f64, f64), at: f64) -> f64 {
    let pad = 0.0005_f64.min((end - start) / 2.0);
    at.max(start + pad).min(end - pad)
}

fn commit_key(row: &Value) -> Option<f64> {
    match row["ksig"]["at"].as_i64().filter(|at| *at > 0) {
        Some(at) => Some(at as f64),
        None => row["ts"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_utc_seconds).map(|t| t.as_unix_f64() * 1e9),
    }
}

/// Maximum heap bytes held by `TRACE_CHAT_TAIL_CACHE` (chat room rows + delivery records).
const CHAT_TAIL_CACHE_MAX_BYTES: usize = 16 << 20;
const CHAT_TAIL_RACY_NS: i128 = 2_000_000_000;

#[derive(Clone)]
struct CachedChatRow {
    key_ns: f64,
    id: Value,
    from: Value,
    text_bytes: usize,
    addressees: Vec<String>,
}

enum ChatTailData {
    Rooms(Vec<CachedChatRow>),
    Deliveries(Vec<DeliveryRec>),
}

struct ChatTailEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    covered_from: f64,
    offset: u64,
    tail_sha256: [u8; 32],
    data: ChatTailData,
    bytes: usize,
}

#[derive(Default)]
struct TraceChatTailCache {
    tick: u64,
    bytes: usize,
    limits: TraceCacheLimits,
    entries: BTreeMap<PathBuf, ChatTailEntry>,
}

impl TraceChatTailCache {
    fn eff(limits: TraceCacheLimits) -> TraceCacheLimits {
        if limits.is_disabled() {
            TraceCacheLimits { max_files: 0, max_bytes: 0 }
        } else {
            TraceCacheLimits {
                max_files: limits.max_files,
                max_bytes: limits.max_bytes.min(CHAT_TAIL_CACHE_MAX_BYTES),
            }
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn remove(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }

    fn evict_to_limits(&mut self, max_files: usize, max_bytes: usize) {
        while self.entries.len() > max_files || self.bytes > max_bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }

    fn apply_limits(&mut self, limits: TraceCacheLimits) {
        let eff = Self::eff(limits);
        self.limits = eff;
        if eff.is_disabled() {
            self.evict_to_limits(0, 0);
        } else {
            self.evict_to_limits(eff.max_files, eff.max_bytes);
        }
    }

    fn insert_with_limits(&mut self, path: PathBuf, mut entry: ChatTailEntry, limits: TraceCacheLimits) {
        let eff = Self::eff(limits);
        self.limits = eff;
        self.remove(&path);
        if eff.is_disabled() {
            self.evict_to_limits(0, 0);
            return;
        }
        if entry.bytes > eff.max_bytes {
            self.evict_to_limits(eff.max_files, eff.max_bytes);
            return;
        }
        entry.tick = self.next_tick();
        self.bytes = self.bytes.saturating_add(entry.bytes);
        self.entries.insert(path, entry);
        self.evict_to_limits(eff.max_files, eff.max_bytes);
    }
}

static TRACE_CHAT_TAIL_CACHE: OnceLock<Mutex<TraceChatTailCache>> = OnceLock::new();

fn trace_chat_tail_cache() -> &'static Mutex<TraceChatTailCache> {
    TRACE_CHAT_TAIL_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![trace_chat_tail_cache_census()]));
        Mutex::new(TraceChatTailCache::default())
    })
}

fn trace_chat_tail_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let defaults = TraceChatTailCache::eff(TraceCacheLimits::default());
    let r = Reading::new(
        "bones.trace.chat-tails",
        "trace.rs:TRACE_CHAT_TAIL_CACHE",
        "trace.cache_max_files",
    )
    .bound(defaults.max_files)
    .bound_bytes(defaults.max_bytes as u64);
    let Some(cache) = TRACE_CHAT_TAIL_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| {
        r.bound(st.limits.max_files)
            .bound_bytes(st.limits.max_bytes as u64)
            .entries(st.entries.len())
            .bytes(st.bytes as u64)
    })
}

fn chat_meta_stamp(meta: &std::fs::Metadata) -> (u64, u64, u64, i128, i128, bool) {
    #[cfg(unix)]
    {
        // The stamp is fleetd_infra::filecache's: dev, ino, len and both times, and its settled flag against
        // this reader's own window (CHAT_TAIL_RACY_NS).
        let stamp = fleetd_infra::filecache::FileStamp::from_meta(meta);
        let mtime_ns = stamp.mtime_ns();
        let ctime_ns = stamp.ctime_ns();
        let now_ns = fleetd_infra::time::unix_now_ns();
        let settled = now_ns.is_some_and(|now| now - mtime_ns.max(ctime_ns) > CHAT_TAIL_RACY_NS);
        (stamp.dev, stamp.ino, stamp.len, mtime_ns, ctime_ns, settled)
    }
    #[cfg(not(unix))]
    {
        (0, 0, meta.len(), 0, 0, false)
    }
}

fn parse_cached_chat_row(raw: &[u8]) -> Option<CachedChatRow> {
    let row = serde_json::from_slice::<Value>(raw).ok()?;
    let key_ns = commit_key(&row)?;
    let id = row.get("id").cloned().unwrap_or(Value::Null);
    let from = row.get("from").cloned().unwrap_or(Value::Null);
    let text_bytes = row["text"].as_str().map_or(0, str::len);
    let addressees = row["addressees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["canonical"].as_str().map(str::to_owned))
        .collect();
    Some(CachedChatRow { key_ns, id, from, text_bytes, addressees })
}

fn value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::String(s) => s.capacity(),
        _ => 0,
    }
}

fn chat_row_heap_bytes(r: &CachedChatRow) -> usize {
    std::mem::size_of::<CachedChatRow>()
        .saturating_add(value_heap_bytes(&r.id))
        .saturating_add(value_heap_bytes(&r.from))
        .saturating_add(r.addressees.capacity().saturating_mul(std::mem::size_of::<String>()))
        .saturating_add(r.addressees.iter().map(String::capacity).sum::<usize>())
}

fn delivery_rec_heap_bytes(d: &DeliveryRec) -> usize {
    std::mem::size_of::<DeliveryRec>()
        .saturating_add(d.row_id.capacity())
        .saturating_add(d.session_id.capacity())
        .saturating_add(d.seat.capacity())
        .saturating_add(d.room.capacity())
        .saturating_add(d.ts_raw.capacity())
        .saturating_add(d.path.capacity())
}

fn chat_tail_entry_bytes(path: &Path, data: &ChatTailData) -> usize {
    let base = std::mem::size_of::<(PathBuf, ChatTailEntry)>().saturating_add(path.as_os_str().len());
    match data {
        ChatTailData::Rooms(rows) => base
            .saturating_add(rows.capacity().saturating_mul(std::mem::size_of::<CachedChatRow>()))
            .saturating_add(rows.iter().map(chat_row_heap_bytes).sum::<usize>()),
        ChatTailData::Deliveries(recs) => base
            .saturating_add(recs.capacity().saturating_mul(std::mem::size_of::<DeliveryRec>()))
            .saturating_add(recs.iter().map(delivery_rec_heap_bytes).sum::<usize>()),
    }
}

/// A room's rows committed in [t0, t1], read incrementally via `TRACE_CHAT_TAIL_CACHE` on settled
/// or append-only hits, falling back to a backwards `GRAIN` scan on miss/tamper/truncation/wider window.
fn tail_rows(path: &Path, t0: f64, t1: f64, limits: TraceCacheLimits) -> Vec<CachedChatRow> {
    let eff = TraceChatTailCache::eff(limits);
    if !eff.is_disabled() {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                let fresh = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|m| m.as_secs_f64() >= t0);
                if meta.len() == 0 {
                    trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                    return vec![];
                }
                if !fresh {
                    return vec![];
                }
                let (dev, ino, len, mtime_ns, ctime_ns, settled) = chat_meta_stamp(&meta);
                if settled {
                    let mut cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let hit = cache.entries.get(path).is_some_and(|e| {
                        matches!(e.data, ChatTailData::Rooms(_))
                            && e.dev == dev
                            && e.ino == ino
                            && e.len == len
                            && e.mtime_ns == mtime_ns
                            && e.ctime_ns == ctime_ns
                            && e.offset == len
                            && e.covered_from <= t0
                    });
                    if hit {
                        let tick = cache.next_tick();
                        if let Some(entry) = cache.entries.get_mut(path) {
                            entry.tick = tick;
                            if let ChatTailData::Rooms(ref rows) = entry.data {
                                return rows
                                    .iter()
                                    .filter(|r| (t0 * 1e9..=t1 * 1e9).contains(&r.key_ns))
                                    .cloned()
                                    .collect();
                            }
                        }
                    }
                }
            }
            _ => {
                trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            }
        }
    }

    let Ok(mut fh) = open(path) else {
        trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
        return vec![];
    };
    let Ok(meta) = fh.metadata() else { return vec![] };
    let fresh = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .is_some_and(|m| m.as_secs_f64() >= t0);
    let len = meta.len();
    if len == 0 || !fresh {
        if len == 0 {
            trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
        }
        return vec![];
    }
    let (dev, ino, _, mtime_ns, ctime_ns, _) = chat_meta_stamp(&meta);

    if !eff.is_disabled() {
        let candidate = {
            let cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.entries.get(path).and_then(|e| {
                (matches!(e.data, ChatTailData::Rooms(_))
                    && e.dev == dev
                    && e.ino == ino
                    && (len > e.len || (len == e.len && mtime_ns == e.mtime_ns && ctime_ns == e.ctime_ns))
                    && len >= e.offset
                    && e.covered_from <= t0)
                    .then_some((e.offset, e.tail_sha256))
            })
        };
        if let Some((cached_offset, cached_tail)) = candidate {
            if read_tail_sha256(&mut fh, cached_offset).ok() == Some(cached_tail) {
                let mut delta = Vec::new();
                let read_ok = fh.seek(SeekFrom::Start(cached_offset)).is_ok()
                    && (&mut fh).take(len - cached_offset).read_to_end(&mut delta).is_ok();
                if read_ok {
                    let complete_len = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                    let new_offset = cached_offset + complete_len as u64;
                    let mut appended: Vec<CachedChatRow> = delta[..complete_len]
                        .split(|&b| b == b'\n')
                        .filter(|l| !l.is_empty())
                        .filter_map(parse_cached_chat_row)
                        .collect();
                    let trailing = if complete_len < delta.len() {
                        parse_cached_chat_row(&delta[complete_len..])
                    } else {
                        None
                    };
                    let new_tail = if new_offset == cached_offset {
                        Ok(cached_tail)
                    } else {
                        read_tail_sha256(&mut fh, new_offset)
                    };
                    let mut cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let same = cache.entries.get(path).is_some_and(|e| {
                        matches!(e.data, ChatTailData::Rooms(_))
                            && e.dev == dev
                            && e.ino == ino
                            && e.offset == cached_offset
                            && e.covered_from <= t0
                            && e.tail_sha256 == cached_tail
                    });
                    if same {
                        let tick = cache.next_tick();
                        let mut old_bytes = 0usize;
                        let mut new_bytes = 0usize;
                        let mut out = Vec::new();
                        if let Some(entry) = cache.entries.get_mut(path) {
                            old_bytes = entry.bytes;
                            entry.tick = tick;
                            entry.len = len;
                            entry.mtime_ns = mtime_ns;
                            entry.ctime_ns = ctime_ns;
                            if let ChatTailData::Rooms(ref mut rows) = entry.data {
                                if let Ok(ts) = new_tail {
                                    rows.append(&mut appended);
                                    entry.offset = new_offset;
                                    entry.tail_sha256 = ts;
                                }
                                for r in rows.iter() {
                                    if (t0 * 1e9..=t1 * 1e9).contains(&r.key_ns) {
                                        out.push(r.clone());
                                    }
                                }
                            }
                            if let Some(tr) = trailing {
                                if (t0 * 1e9..=t1 * 1e9).contains(&tr.key_ns) {
                                    out.push(tr);
                                }
                            }
                            new_bytes = chat_tail_entry_bytes(path, &entry.data);
                            entry.bytes = new_bytes;
                        }
                        cache.bytes = cache.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                        cache.evict_to_limits(eff.max_files, eff.max_bytes);
                        return out;
                    }
                }
            }
        }
    }

    let (mut end, mut data, mut step) = (len, Vec::new(), TAIL_STEP_START);
    let mut reached_bof = false;
    while end > 0 {
        let start = end.saturating_sub(step);
        let mut chunk = vec![0; (end - start) as usize];
        if fh.seek(SeekFrom::Start(start)).is_err() || fh.read_exact(&mut chunk).is_err() {
            return vec![];
        }
        chunk.extend_from_slice(&data);
        data = chunk;
        end = start;
        step = step.saturating_mul(2).min(GRAIN);
        let head = if start > 0 { data.iter().position(|b| *b == b'\n').map_or(&data[..], |i| &data[i + 1..]) } else { &data[..] };
        let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
        let older = serde_json::from_slice::<Value>(first).ok().and_then(|r| commit_key(&r)).is_some_and(|k| k < t0 * 1e9);
        if start == 0 || older {
            reached_bof = start == 0;
            data = head.to_vec();
            break;
        }
    }
    let complete_len = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let end_pos = len.saturating_sub((data.len() - complete_len) as u64);
    let complete_rows: Vec<CachedChatRow> = data[..complete_len]
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(parse_cached_chat_row)
        .collect();
    let trailing = if complete_len < data.len() {
        parse_cached_chat_row(&data[complete_len..])
    } else {
        None
    };
    let mut out: Vec<CachedChatRow> = complete_rows
        .iter()
        .filter(|r| (t0 * 1e9..=t1 * 1e9).contains(&r.key_ns))
        .cloned()
        .collect();
    if let Some(tr) = trailing {
        if (t0 * 1e9..=t1 * 1e9).contains(&tr.key_ns) {
            out.push(tr);
        }
    }
    if !eff.is_disabled() {
        let (same_file, still_same) = std::fs::symlink_metadata(path).ok().map_or((false, false), |m| {
            if !m.file_type().is_file() {
                return (false, false);
            }
            let (d2, i2, l2, m2, c2, _) = chat_meta_stamp(&m);
            let same = d2 == dev && i2 == ino && l2 >= end_pos;
            (same, same && (l2, m2, c2) == (len, mtime_ns, ctime_ns))
        });
        if same_file {
            if let Ok(tail_sha256) = read_tail_sha256(&mut fh, end_pos) {
                let (cached_len, cached_mtime_ns, cached_ctime_ns) = if still_same {
                    (len, mtime_ns, ctime_ns)
                } else {
                    (0, 0, 0)
                };
                let data_kind = ChatTailData::Rooms(complete_rows);
                let bytes = chat_tail_entry_bytes(path, &data_kind);
                let covered_from = if reached_bof { f64::NEG_INFINITY } else { t0 };
                trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).insert_with_limits(
                    path.to_path_buf(),
                    ChatTailEntry {
                        tick: 0,
                        dev,
                        ino,
                        len: cached_len,
                        mtime_ns: cached_mtime_ns,
                        ctime_ns: cached_ctime_ns,
                        covered_from,
                        offset: end_pos,
                        tail_sha256,
                        data: data_kind,
                        bytes,
                    },
                    limits,
                );
            }
        }
    }
    out
}

fn chat_rows(
    chat_dir: &Path,
    seats: &[&str],
    lane: fn(&str) -> String,
    t0: f64,
    t1: f64,
    limits: TraceCacheLimits,
) -> Vec<(String, String, CachedChatRow, &'static str)> {
    let lanes: HashMap<String, &str> = seats.iter().map(|s| (format!("dm-{}", lane(s)), *s)).collect();
    let mut files = Vec::new();
    for (folder, prefix) in [(chat_dir.to_path_buf(), ""), (chat_dir.join("dm"), "dm-")] {
        for (name, path, _) in dirs(&folder) {
            let Some(stem) = name.strip_suffix(".jsonl") else { continue };
            files.push((path, if prefix.is_empty() || stem.starts_with("dm-") { stem.to_owned() } else { format!("dm-{stem}") }));
        }
    }
    let mut out = Vec::new();
    for (path, room) in files {
        let mine = lanes.get(&room).or_else(|| lanes.get(&format!("dm-{room}"))).copied();
        for row in tail_rows(&path, t0, t1, limits) {
            for &seat in seats {
                let why = if row.from.as_str() == Some(seat) {
                    "from"
                } else if mine == Some(seat) {
                    "dm"
                } else if row.addressees.iter().any(|a| a == seat) {
                    "addressed"
                } else {
                    continue;
                };
                out.push((seat.to_string(), room.clone(), row.clone(), why));
            }
        }
    }
    out
}

/// One per-delivery record appended by `fleetd-chat` when a chat row reaches a session.
#[derive(Clone)]
struct DeliveryRec {
    row_id: String,
    session_id: String,
    seat: String,
    room: String,
    at: f64,
    ts_raw: String,
    path: String,
}

fn delivery_ts(v: &Value) -> Option<(f64, String)> {
    match v {
        Value::String(s) => epoch(s).map(|at| (at, s.clone())),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f > 0.0).map(|raw| {
            let at = if raw >= 1e12 { raw / 1000.0 } else { raw };
            (at, epoch_ts(at))
        }),
        _ => None,
    }
}

fn parse_delivery_rec(raw: &[u8]) -> Option<DeliveryRec> {
    let v = serde_json::from_slice::<Value>(raw).ok()?;
    let row_id = v.get("row_id").or_else(|| v.get("row")).and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let seat = v.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let (at, ts_raw) = delivery_ts(v.get("ts")?)?;
    let session_id = v.get("session_id").or_else(|| v.get("session")).and_then(Value::as_str).unwrap_or_default();
    let room = v.get("room").and_then(Value::as_str).unwrap_or_default();
    let path = v.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown");
    Some(DeliveryRec {
        row_id: cut(row_id, 128),
        session_id: cut(session_id, 128),
        seat: cut(seat, 128),
        room: cut(room, 128),
        at,
        ts_raw: cut(&ts_raw, 40),
        path: cut(path, 32),
    })
}

/// Delivery records in `[t0, t1]` read incrementally via `TRACE_CHAT_TAIL_CACHE` on settled
/// or append-only hits, falling back to a backwards `GRAIN` scan on miss/tamper/truncation/wider window.
fn tail_deliveries(chat_dir: &Path, t0: f64, t1: f64, limits: TraceCacheLimits) -> Result<Vec<DeliveryRec>, String> {
    let path = DELIVERY_REL.iter().fold(chat_dir.to_path_buf(), |p, part| p.join(part));
    let cutoff = t0 - DELIVERY_TAIL_MARGIN_S;
    let eff = TraceChatTailCache::eff(limits);
    if !eff.is_disabled() {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {
                let fresh = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|m| m.as_secs_f64() >= t0);
                if meta.len() == 0 {
                    trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
                    return Ok(vec![]);
                }
                if !fresh {
                    return Ok(vec![]);
                }
                let (dev, ino, len, mtime_ns, ctime_ns, settled) = chat_meta_stamp(&meta);
                if settled {
                    let mut cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let hit = cache.entries.get(&path).is_some_and(|e| {
                        matches!(e.data, ChatTailData::Deliveries(_))
                            && e.dev == dev
                            && e.ino == ino
                            && e.len == len
                            && e.mtime_ns == mtime_ns
                            && e.ctime_ns == ctime_ns
                            && e.offset == len
                            && e.covered_from <= cutoff
                    });
                    if hit {
                        let tick = cache.next_tick();
                        if let Some(entry) = cache.entries.get_mut(&path) {
                            entry.tick = tick;
                            if let ChatTailData::Deliveries(ref recs) = entry.data {
                                return Ok(recs
                                    .iter()
                                    .filter(|rec| (t0..=t1).contains(&rec.at))
                                    .cloned()
                                    .collect());
                            }
                        }
                    }
                }
            }
            _ => {
                trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            }
        }
    }

    let mut fh = match open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Ok(vec![]);
        }
        Err(e) => {
            trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let Ok(meta) = fh.metadata() else { return Ok(vec![]) };
    let fresh = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).is_some_and(|m| m.as_secs_f64() >= t0);
    let len = meta.len();
    if len == 0 || !fresh {
        if len == 0 {
            trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
        }
        return Ok(vec![]);
    }
    let (dev, ino, _, mtime_ns, ctime_ns, _) = chat_meta_stamp(&meta);

    if !eff.is_disabled() {
        let candidate = {
            let cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.entries.get(&path).and_then(|e| {
                (matches!(e.data, ChatTailData::Deliveries(_))
                    && e.dev == dev
                    && e.ino == ino
                    && (len > e.len || (len == e.len && mtime_ns == e.mtime_ns && ctime_ns == e.ctime_ns))
                    && len >= e.offset
                    && e.covered_from <= cutoff)
                    .then_some((e.offset, e.tail_sha256))
            })
        };
        if let Some((cached_offset, cached_tail)) = candidate {
            if read_tail_sha256(&mut fh, cached_offset).ok() == Some(cached_tail) {
                let mut delta = Vec::new();
                let read_ok = fh.seek(SeekFrom::Start(cached_offset)).is_ok()
                    && (&mut fh).take(len - cached_offset).read_to_end(&mut delta).is_ok();
                if read_ok {
                    let complete_len = delta.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                    let new_offset = cached_offset + complete_len as u64;
                    let mut appended: Vec<DeliveryRec> = delta[..complete_len]
                        .split(|&b| b == b'\n')
                        .filter(|l| !l.is_empty())
                        .filter_map(parse_delivery_rec)
                        .collect();
                    let trailing = if complete_len < delta.len() {
                        parse_delivery_rec(&delta[complete_len..])
                    } else {
                        None
                    };
                    let new_tail = if new_offset == cached_offset {
                        Ok(cached_tail)
                    } else {
                        read_tail_sha256(&mut fh, new_offset)
                    };
                    let mut cache = trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
                    let same = cache.entries.get(&path).is_some_and(|e| {
                        matches!(e.data, ChatTailData::Deliveries(_))
                            && e.dev == dev
                            && e.ino == ino
                            && e.offset == cached_offset
                            && e.covered_from <= cutoff
                            && e.tail_sha256 == cached_tail
                    });
                    if same {
                        let tick = cache.next_tick();
                        let mut old_bytes = 0usize;
                        let mut new_bytes = 0usize;
                        let mut out = Vec::new();
                        if let Some(entry) = cache.entries.get_mut(&path) {
                            old_bytes = entry.bytes;
                            entry.tick = tick;
                            entry.len = len;
                            entry.mtime_ns = mtime_ns;
                            entry.ctime_ns = ctime_ns;
                            if let ChatTailData::Deliveries(ref mut recs) = entry.data {
                                if let Ok(ts) = new_tail {
                                    recs.append(&mut appended);
                                    entry.offset = new_offset;
                                    entry.tail_sha256 = ts;
                                }
                                for rec in recs.iter() {
                                    if (t0..=t1).contains(&rec.at) {
                                        out.push(rec.clone());
                                    }
                                }
                            }
                            if let Some(tr) = trailing {
                                if (t0..=t1).contains(&tr.at) {
                                    out.push(tr);
                                }
                            }
                            new_bytes = chat_tail_entry_bytes(&path, &entry.data);
                            entry.bytes = new_bytes;
                        }
                        cache.bytes = cache.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                        cache.evict_to_limits(eff.max_files, eff.max_bytes);
                        return Ok(out);
                    }
                }
            }
        }
    }

    let (mut end, mut data, mut step) = (len, Vec::new(), TAIL_STEP_START);
    let mut reached_bof = false;
    while end > 0 {
        let start = end.saturating_sub(step);
        let mut chunk = vec![0; (end - start) as usize];
        if fh.seek(SeekFrom::Start(start)).is_err() || fh.read_exact(&mut chunk).is_err() {
            return Ok(vec![]);
        }
        chunk.extend_from_slice(&data);
        data = chunk;
        end = start;
        step = step.saturating_mul(2).min(GRAIN);
        let head = if start > 0 { data.iter().position(|b| *b == b'\n').map_or(&data[..], |i| &data[i + 1..]) } else { &data[..] };
        let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
        let older = parse_delivery_rec(first).is_some_and(|r| r.at < cutoff);
        if start == 0 || older {
            reached_bof = start == 0;
            data = head.to_vec();
            break;
        }
    }
    let complete_len = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let end_pos = len.saturating_sub((data.len() - complete_len) as u64);
    let complete_recs: Vec<DeliveryRec> = data[..complete_len]
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(parse_delivery_rec)
        .collect();
    let trailing = if complete_len < data.len() {
        parse_delivery_rec(&data[complete_len..])
    } else {
        None
    };
    let mut out: Vec<DeliveryRec> = complete_recs
        .iter()
        .filter(|rec| (t0..=t1).contains(&rec.at))
        .cloned()
        .collect();
    if let Some(tr) = trailing {
        if (t0..=t1).contains(&tr.at) {
            out.push(tr);
        }
    }
    if !eff.is_disabled() {
        let (same_file, still_same) = std::fs::symlink_metadata(&path).ok().map_or((false, false), |m| {
            if !m.file_type().is_file() {
                return (false, false);
            }
            let (d2, i2, l2, m2, c2, _) = chat_meta_stamp(&m);
            let same = d2 == dev && i2 == ino && l2 >= end_pos;
            (same, same && (l2, m2, c2) == (len, mtime_ns, ctime_ns))
        });
        if same_file {
            if let Ok(tail_sha256) = read_tail_sha256(&mut fh, end_pos) {
                let (cached_len, cached_mtime_ns, cached_ctime_ns) = if still_same {
                    (len, mtime_ns, ctime_ns)
                } else {
                    (0, 0, 0)
                };
                let data_kind = ChatTailData::Deliveries(complete_recs);
                let bytes = chat_tail_entry_bytes(&path, &data_kind);
                let covered_from = if reached_bof { f64::NEG_INFINITY } else { cutoff };
                trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).insert_with_limits(
                    path,
                    ChatTailEntry {
                        tick: 0,
                        dev,
                        ino,
                        len: cached_len,
                        mtime_ns: cached_mtime_ns,
                        ctime_ns: cached_ctime_ns,
                        covered_from,
                        offset: end_pos,
                        tail_sha256,
                        data: data_kind,
                        bytes,
                    },
                    limits,
                );
            }
        }
    }
    Ok(out)
}

/// The chat directory a trace reads, with the lane-naming function its rows are labelled by.
type ChatSource<'a> = Option<(&'a Path, fn(&str) -> String)>;

/// [`build_until`] with all the time it wants.
#[cfg(test)]
fn build(t0: f64, t1: f64, seats: (&BTreeMap<String, Vec<String>>, &BTreeSet<String>), homes: &[PathBuf], chat: ChatSource<'_>, ring: &[Event], limits: TraceCacheLimits) -> Value {
    build_until(t0, t1, seats, homes, chat, ring, limits, Instant::now() + Duration::from_secs(3600)).unwrap()
}

#[allow(clippy::too_many_arguments)] // the window, its sources and the two bounds a read keeps
fn build_until(
    t0: f64,
    t1: f64,
    (seats, explicit_seats): (&BTreeMap<String, Vec<String>>, &BTreeSet<String>),
    homes: &[PathBuf],
    chat: ChatSource<'_>,
    ring: &[Event],
    limits: TraceCacheLimits,
    until: Instant,
) -> Result<Value, String> {
    let mut tr = Trace::default();
    let mut notes = Vec::new();
    let by_session: HashMap<&str, &str> = seats.iter().flat_map(|(seat, ids)| ids.iter().map(move |s| (s.as_str(), seat.as_str()))).collect();
    let mut files = session_files(homes, &by_session.keys().copied().collect::<BTreeSet<&str>>(), t0 - HOUR);
    files.sort_by(|a, b| (a.2 != LEAD, &a.0).cmp(&(b.2 != LEAD, &b.0)));
    struct PassGuard;
    impl Drop for PassGuard {
        fn drop(&mut self) {
            trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).pass = None;
        }
    }
    {
        let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.apply_limits(limits);
        // An unfiltered read lists every seat's sessions: drop the entries of sessions no seat lists any more. Keyed on
        // the session, not on this window's files, so a shorter window (which skips a listed session's transcript by
        // mtime) never evicts what a longer one still reads warm.
        if explicit_seats.is_empty() {
            cache.retain_active(|p| session_of(p).is_some_and(|s| by_session.contains_key(s)));
        }
        cache.pass = Some(cache.tick);
    }
    let pass_guard = PassGuard;
    trace_chat_tail_cache().lock().unwrap_or_else(|p| p.into_inner()).apply_limits(limits);
    let (mut seen, mut failures) = ((BTreeSet::new(), BTreeSet::new()), Vec::new());
    let mut lines: BTreeMap<(String, String), Line> = BTreeMap::new();
    for (n, (path, session, agent, kind)) in files.iter().enumerate() {
        if lines.contains_key(&(session.clone(), agent.clone())) {
            continue;
        }
        if Instant::now() >= until {
            return Err(format!("stopped after {n} of {} transcripts, so its caller still hears it; ask a shorter --since or fewer --seat", files.len()));
        }
        let got = shapes(path, t0, t1, limits, &mut failures);
        let line = draw_line(&mut tr, by_session[session.as_str()], session, agent, kind.as_deref(), &got, (t0, t1), &mut seen);
        lines.insert((session.clone(), agent.clone()), line);
    }
    drop(pass_guard);
    // The edges between lines: an agent's spawn (its parent's call to its first request) and its stop.
    for ((session, agent), got) in &lines {
        let Some(parent) = lines.get(&(session.clone(), LEAD.to_owned())).filter(|_| agent != LEAD) else { continue };
        for (named, kind, called) in &parent.spawns {
            let issued = parent.requests.iter().filter(|r| r.1 <= called + 0.001).max_by(|a, b| a.1.total_cmp(&b.1));
            let next = got.requests.iter().filter(|r| named == agent && r.0 >= *called).min_by(|a, b| a.0.total_cmp(&b.0));
            if let (Some(i), Some(n)) = (issued, next) {
                tr.flow(kind, (parent.pid, parent.tid, inside(*i, i.1)), (got.pid, got.tid, inside(*n, n.0)));
            }
        }
        let last = got.requests.iter().max_by(|a, b| a.1.total_cmp(&b.1));
        let next = last.and_then(|l| parent.requests.iter().filter(|r| r.0 >= l.1).min_by(|a, b| a.0.total_cmp(&b.0)));
        if let (Some(l), Some(n)) = (last, next.filter(|_| last.is_some_and(|l| l.1 < t1))) {
            tr.flow("agent stop", (got.pid, got.tid, inside(*l, l.1)), (parent.pid, parent.tid, inside(*n, n.0)));
        }
    }
    if let Some((dir, lane)) = chat {
        let raw_deliveries = match tail_deliveries(dir, t0, t1, limits) {
            Ok(recs) => recs,
            Err(why) => {
                notes.push(format!("delivery log read failure: {why}"));
                vec![]
            }
        };
        let deliveries: Vec<DeliveryRec> = raw_deliveries
            .into_iter()
            .filter(|rec| explicit_seats.is_empty() || explicit_seats.contains(&rec.seat))
            .collect();
        let mut seat_names: BTreeSet<&str> = seats.keys().map(String::as_str).collect();
        for rec in &deliveries {
            seat_names.insert(rec.seat.as_str());
        }
        let names: Vec<&str> = seat_names.into_iter().collect();
        let mut seat_row_anchor: HashMap<(String, String), (i64, i64, f64)> = HashMap::new();
        let mut any_row_anchor: HashMap<String, (i64, i64, f64)> = HashMap::new();
        for (seat, room, row, why) in chat_rows(dir, &names, lane, t0, t1, limits) {
            let (pid, tid) = tr.tid(&seat, "chat", "chat rows");
            let bytes = row.text_bytes;
            let at = row.key_ns / 1e9;
            if let Some(rid) = row.id.as_str().filter(|s| !s.is_empty()) {
                seat_row_anchor.entry((seat.clone(), rid.to_owned())).or_insert((pid, tid, at));
                if why == "from" {
                    any_row_anchor.insert(rid.to_owned(), (pid, tid, at));
                } else {
                    any_row_anchor.entry(rid.to_owned()).or_insert((pid, tid, at));
                }
            }
            tr.add("row", json!({"ph": "i", "s": "t", "name": format!("row {why}"), "cat": "chat", "pid": pid, "tid": tid,
                                 "ts": us(at), "args": {"room": room, "id": row.id, "from": row.from, "bytes": bytes}}));
        }
        for rec in deliveries {
            let src = seat_row_anchor
                .get(&(rec.seat.clone(), rec.row_id.clone()))
                .or_else(|| any_row_anchor.get(&rec.row_id))
                .map(|&(pid, tid, at)| (pid, tid, at.min(rec.at)))
                .unwrap_or_else(|| {
                    let (pid, tid) = tr.tid(&rec.seat, "chat", "chat rows");
                    (pid, tid, rec.at)
                });
            let (dst_pid, dst_tid) = if !rec.session_id.is_empty() {
                lines
                    .get(&(rec.session_id.clone(), LEAD.to_owned()))
                    .map(|l| (l.pid, l.tid))
                    .unwrap_or_else(|| {
                        tr.tid(&rec.seat, &format!("{}\u{0}{LEAD}", rec.session_id), &format!("lead {}", cut(&rec.session_id, 8)))
                    })
            } else {
                tr.tid(&rec.seat, "session", "session")
            };
            let mut args = json!({
                "row_id": rec.row_id,
                "session_id": rec.session_id,
                "path": rec.path,
                "ts": rec.ts_raw,
            });
            if !rec.room.is_empty() {
                args["room"] = json!(rec.room);
            }
            tr.flow_args("delivery", src, (dst_pid, dst_tid, rec.at), Some(args));
        }
    }
    if let Some(first) = failures.first() {
        notes.push(format!("{} transcript read failure(s): {first}", failures.len()));
    }
    for ev in ring {
        let at = ev.at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if (t0..=t1).contains(&at) {
            let (pid, tid) = tr.tid("bones", "ring", "bones ring");
            tr.add("bones", json!({"ph": "i", "s": "t", "name": ev.etype, "cat": "bones", "pid": pid, "tid": tid, "ts": us(at),
                                   "args": {"seq": ev.seq, "key": cut(&ev.key, 120), "source": ev.source}}));
        }
    }
    if ring.is_empty() {
        notes.push("no bones event: the ring is the live resident's memory, bounded, and an export outside it carries none".into());
    }
    Ok(tr.document(t0, t1, notes))
}

fn flags<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].as_str()).collect()
}

fn parse_limit(args: &[String]) -> Result<Option<usize>, String> {
    let mut limit = None;
    for (i, arg) in args.iter().enumerate() {
        if arg != "--limit" {
            continue;
        }
        let parsed = args
            .get(i + 1)
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("fleet q trace: --limit takes a positive integer ({USAGE})"))?;
        limit = Some(parsed);
    }
    Ok(limit)
}

fn cap_json_doc(doc: &mut Value, explicit_limit: Option<usize>, default_max_rows: usize, max_bytes: usize) -> String {
    let is_meta = |e: &Value| e.get("ph").and_then(Value::as_str) == Some("M");
    let total_rows = doc["traceEvents"]
        .as_array()
        .map_or(0, |a| a.iter().filter(|e| !is_meta(e)).count());
    let row_cap = explicit_limit.unwrap_or(default_max_rows);
    if total_rows <= row_cap {
        if let Some(other) = doc.get_mut("otherData").and_then(Value::as_object_mut) {
            other.insert("truncated".into(), json!(false));
            other.insert("total_rows".into(), json!(total_rows));
            other.insert("shown_rows".into(), json!(total_rows));
        }
        let encoded = doc.to_string();
        if encoded.len() <= max_bytes {
            return encoded;
        }
    }

    let events = doc
        .get_mut("traceEvents")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let mut meta: Vec<Value> = Vec::new();
    let mut meta_bytes: Vec<usize> = Vec::new();
    let mut meta_by_pid_tid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut rows: Vec<(i64, usize, Value)> = Vec::new();
    for (idx, ev) in events.into_iter().enumerate() {
        if is_meta(&ev) {
            let m_idx = meta.len();
            let pid = ev.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let tid = ev.get("tid").and_then(Value::as_i64).unwrap_or(0);
            meta_bytes.push(ev.to_string().len() + 1);
            meta_by_pid_tid.entry((pid, tid)).or_default().push(m_idx);
            meta.push(ev);
        } else {
            let ts = ev.get("ts").and_then(Value::as_i64).unwrap_or(i64::MIN);
            rows.push((ts, idx, ev));
        }
    }
    rows.sort_unstable_by_key(|a| std::cmp::Reverse((a.0, a.1)));

    let make_note = |shown: usize| {
        format!(
            "truncated to {shown} newest of {total_rows} trace rows (limit {row_cap}, byte cap {max_bytes} B); \
             pass --limit N, a shorter --since, or --seat S"
        )
    };
    let base_bytes = {
        if let Some(other) = doc.get_mut("otherData").and_then(Value::as_object_mut) {
            other.insert("truncated".into(), json!(true));
            other.insert("total_rows".into(), json!(total_rows));
            other.insert("shown_rows".into(), json!(total_rows));
            if let Some(notes) = other.get_mut("notes").and_then(Value::as_array_mut) {
                notes.push(json!(make_note(total_rows)));
            }
        }
        let n = doc.to_string().len() + 64;
        if let Some(notes) = doc
            .get_mut("otherData")
            .and_then(|o| o.get_mut("notes"))
            .and_then(Value::as_array_mut)
        {
            notes.pop();
        }
        n
    };

    let mut used_bytes = base_bytes;
    let mut used_meta = vec![false; meta.len()];
    let mut kept: Vec<(i64, usize, Value)> = Vec::new();
    for (ts, idx, ev) in rows {
        if kept.len() >= row_cap {
            break;
        }
        let row_bytes = ev.to_string().len() + 1;
        let pid = ev.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let tid = ev.get("tid").and_then(Value::as_i64).unwrap_or(0);
        let mut add_meta: Vec<usize> = Vec::new();
        let mut add_meta_bytes = 0usize;
        for key in [(pid, 0), (pid, tid)] {
            if let Some(indices) = meta_by_pid_tid.get(&key) {
                for &m_idx in indices {
                    if !used_meta[m_idx] && !add_meta.contains(&m_idx) {
                        add_meta.push(m_idx);
                        add_meta_bytes += meta_bytes[m_idx];
                    }
                }
            }
        }
        if used_bytes.saturating_add(row_bytes).saturating_add(add_meta_bytes) > max_bytes {
            break;
        }
        used_bytes += row_bytes + add_meta_bytes;
        for m_idx in add_meta {
            used_meta[m_idx] = true;
        }
        kept.push((ts, idx, ev));
    }

    kept.sort_unstable_by_key(|(ts, idx, _)| (*ts, *idx));
    let shown_rows = kept.len();
    let mut out_events: Vec<Value> = Vec::with_capacity(shown_rows + used_meta.iter().filter(|&&b| b).count());
    for (m_idx, ev) in meta.into_iter().enumerate() {
        if used_meta[m_idx] {
            out_events.push(ev);
        }
    }
    for (_, _, ev) in kept {
        out_events.push(ev);
    }
    doc["traceEvents"] = Value::Array(out_events);
    if let Some(other) = doc.get_mut("otherData").and_then(Value::as_object_mut) {
        other.insert("truncated".into(), json!(true));
        other.insert("total_rows".into(), json!(total_rows));
        other.insert("shown_rows".into(), json!(shown_rows));
        if let Some(notes) = other.get_mut("notes").and_then(Value::as_array_mut) {
            notes.push(json!(make_note(shown_rows)));
        }
    }
    doc.to_string()
}

pub(crate) fn serve(
    sources: &Sources,
    ring: &[Event],
    args: &[String],
    now: f64,
    limits: TraceCacheLimits,
    until: Instant,
) -> Result<(Vec<String>, i32), String> {
    let Some(since) = flags(args, "--since").first().copied() else {
        return Ok((vec![format!("fleet q trace: --since is required ({USAGE})")], 2));
    };
    let explicit_limit = match parse_limit(args) {
        Ok(n) => n,
        Err(msg) => return Ok((vec![msg], 2)),
    };
    let t0 = parse_since(since, now);
    let t1 = flags(args, "--until").first().map_or(Some(now), |u| parse_since(u, now));
    let (Some(t0), Some(t1)) = (t0, t1.filter(|t1| t0.is_some_and(|t0| *t1 > t0))) else {
        return Ok((vec!["fleet q trace: --since/--until take 6h, 90m, an epoch or an ISO stamp, since before until".into()], 2));
    };
    let mut seats = sources.seats.as_ref().map(|f| f()).unwrap_or_default();
    let mut explicit_seats = BTreeSet::new();
    for seat in flags(args, "--seat") {
        seats.entry(seat.to_owned()).or_default();
        explicit_seats.insert(seat.to_owned());
    }
    for pair in flags(args, "--session") {
        let (seat, sid) = pair.split_once('=').unwrap_or((pair, ""));
        let ids = seats.entry(seat.to_owned()).or_default();
        if !sid.is_empty() && !ids.iter().any(|s| s == sid) {
            ids.push(sid.to_owned());
        }
    }
    let homes = sources.homes.as_ref().map(|f| f()).unwrap_or_default();
    let mut doc = build_until(
        t0,
        t1,
        (&seats, &explicit_seats),
        &homes,
        sources.chat_dir.as_deref().map(|d| (d, sources.lane)),
        ring,
        limits,
        until,
    )?;
    if args.iter().any(|a| a == "--json") {
        return Ok((vec![cap_json_doc(&mut doc, explicit_limit, DEFAULT_JSON_MAX_ROWS, TRACE_JSON_MAX_BYTES)], 0));
    }
    let other = &doc["otherData"];
    let edges: u64 = other["edges"].as_object().map_or(0, |e| e.values().filter_map(Value::as_u64).sum());
    Ok((vec![format!("trace {}..{}: {} events ({}), {edges} edges ({})", other["from"].as_str().unwrap_or_default(),
                  other["until"].as_str().unwrap_or_default(), doc["traceEvents"].as_array().map_or(0, Vec::len), other["events"], other["edges"])], 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static TEST_SERIAL: Mutex<()> = Mutex::new(());
    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("g5trace-cache-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn iso(at: f64) -> String {
        fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0)
            .unwrap()
            .format_utc_seconds()
    }

    fn padded_assistant_line(at: f64, id: &str, model: &str, pad_bytes: usize) -> String {
        let pad = "x".repeat(pad_bytes);
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "timestamp": iso(at),
                "message": {
                    "id": id,
                    "model": model,
                    "content": [{"type": "text", "text": pad}],
                    "usage": {
                        "input_tokens": 10,
                        "cache_read_input_tokens": 200,
                        "cache_creation_input_tokens": 30,
                        "output_tokens": 15
                    }
                }
            })
        )
    }

    fn padded_user_line(at: f64, pad_bytes: usize) -> String {
        let pad = "u".repeat(pad_bytes);
        format!(
            "{}\n",
            json!({
                "type": "user",
                "timestamp": iso(at),
                "message": {"content": pad}
            })
        )
    }

    #[test]
    fn warm_trace_refreshes_avoid_rescanning_large_transcript_and_match_cold_output() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("warm-rchar");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 3600.0;
        let t1 = now_ts;
        let seat = "trace-seat";
        let session = "5e55a0e0-1111-4222-8333-944455556666";

        let home_a = scratch.path().join("home-a");
        let path_a = home_a.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();

        // Seed ~4 MiB transcript (~500 lines x ~8 KiB padded text) spanning [now - 30m, now - 1m].
        let start = now_ts - 1800.0;
        let mut seed = String::with_capacity(4_500_000);
        for i in 0..250 {
            let base = start + (i as f64) * 6.5;
            seed.push_str(&padded_user_line(base, 8000));
            seed.push_str(&padded_assistant_line(base + 2.0, &format!("msg_seed_{i:04}"), "claude-opus-5-5", 8000));
        }
        assert!(seed.len() >= 4_000_000, "seed must be >= 4 MiB, got {}", seed.len());
        std::fs::write(&path_a, &seed).unwrap();

        let seats = BTreeMap::from([(seat.to_owned(), vec![session.to_owned()])]);
        let explicit = BTreeSet::new();
        let limits = TraceCacheLimits::default();

        // 1. Cold build populates cache.
        let _cold_initial = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home_a), None, &[], limits);

        // 2. Append 3 new lines (user + assistant + user).
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path_a).unwrap();
            f.write_all(padded_user_line(now_ts - 50.0, 8000).as_bytes()).unwrap();
            f.write_all(padded_assistant_line(now_ts - 40.0, "msg_append_01", "claude-opus-5-5", 8000).as_bytes()).unwrap();
            f.write_all(padded_assistant_line(now_ts - 20.0, "msg_append_02", "claude-opus-5-5", 8000).as_bytes()).unwrap();
            f.flush().unwrap();
        }

        // Copy exact final transcript to an uncached path for cold parity oracle (built after warm refreshes so
        // an unfiltered refresh on home_b does not evict home_a before the warm measurement).
        let home_b = scratch.path().join("home-b");
        let path_b = home_b.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path_b.parent().unwrap()).unwrap();
        std::fs::copy(&path_a, &path_b).unwrap();

        // 3. Run 10 warm refreshes on home_a (1 delta + 9 steady), measuring thread rchar.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes from /proc/thread-self/io");
        let mut warm_delta_doc = Value::Null;
        let mut warm_steady_doc = Value::Null;
        for step in 0..10 {
            let doc = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home_a), None, &[], limits);
            if step == 0 {
                warm_delta_doc = doc;
            } else if step == 1 {
                warm_steady_doc = doc;
            }
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes()
            .expect("thread_read_bytes")
            .saturating_sub(r0);
        eprintln!(
            "trace cache warm 10-refresh rchar: {} bytes ({:.2} KiB)",
            warm_rchar,
            warm_rchar as f64 / 1024.0
        );

        let reading = crate::census_row::of("bones.trace.trace-shapes", fleetd_infra::heap::registered);
        assert_eq!(reading.bound_kind, "trace.cache_max_files");
        assert_eq!(reading.bound, Some(limits.max_files));
        assert_eq!(reading.bound_bytes, Some(limits.max_bytes as u64));
        assert!(reading.entries >= 1, "expected cached entries >= 1, got {reading:?}");
        assert!(reading.bytes.unwrap_or(0) > 0, "expected cached bytes > 0, got {reading:?}");

        let cold_oracle = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home_b), None, &[], limits);
        assert_eq!(warm_delta_doc, cold_oracle, "warm delta refresh must match cold build byte-for-byte");
        assert_eq!(warm_steady_doc, cold_oracle, "warm steady refresh must match cold build byte-for-byte");
        assert!(
            warm_rchar < 512 * 1024,
            "10 warm /trace refreshes on a ~4 MiB transcript read {} bytes ({:.2} MiB), expected < 512 KiB",
            warm_rchar,
            warm_rchar as f64 / 1_048_576.0
        );
    }

    #[test]
    fn trace_shape_cache_invalidates_fail_closed_on_tamper_truncate_unlink_and_earlier_window() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("invalidation");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let path = scratch.path().join("session.jsonl");
        let limits = TraceCacheLimits::default();

        // Seed records spanning [now - 4h, now - 10m] so earlier-window query exercises cold fallback.
        let early_line = padded_assistant_line(now_ts - 14_400.0, "msg_early_01", "claude-opus-5-5", 128);
        let mid_line = padded_assistant_line(now_ts - 1800.0, "msg_mid_01", "claude-opus-5-5", 128);
        let last_line = padded_assistant_line(now_ts - 600.0, "msg_last_01", "claude-opus-5-5", 128);
        std::fs::write(&path, format!("{early_line}{mid_line}{last_line}")).unwrap();

        let mut failures = Vec::new();
        let narrow = shapes(&path, now_ts - 1800.0, now_ts, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(narrow.len(), 2, "narrow window [now-90m, now+60m] should see mid + last");

        // (c) Earlier window lo2 < covered_from must fall back to cold scan and include early_line.
        let wide = shapes(&path, now_ts - 15_000.0, now_ts, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(wide.len(), 3, "earlier window must fall back to cold scan and return early record");
        assert_eq!(wide.req_mids()[0], "msg_early_01");

        // (a) 1-byte tamper inside 4 KiB tail preserving exact file length & mtime must invalidate cache.
        let orig_meta = std::fs::metadata(&path).unwrap();
        let orig_mtime = orig_meta.modified().unwrap();
        let orig_len = orig_meta.len();
        let tampered_text = format!(
            "{early_line}{mid_line}{}",
            padded_assistant_line(now_ts - 600.0, "msg_last_09", "claude-opus-5-5", 128)
        );
        assert_eq!(tampered_text.len() as u64, orig_len, "tamper must preserve exact byte length");
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all(tampered_text.as_bytes()).unwrap();
            f.flush().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        let after_tamper = shapes(&path, now_ts - 15_000.0, now_ts, limits, &mut failures);
        assert_eq!(
            after_tamper.req_mids().last().copied(),
            Some("msg_last_09"),
            "1-byte tail tamper preserving len & mtime must invalidate cache"
        );

        // (b1) Truncation must invalidate cache.
        std::fs::write(&path, &early_line).unwrap();
        let after_trunc = shapes(&path, now_ts - 15_000.0, now_ts, limits, &mut failures);
        assert_eq!(after_trunc.len(), 1, "truncation must drop removed lines");
        assert_eq!(after_trunc.req_mids()[0], "msg_early_01");

        // (b2) Unlink + recreate at same path (larger size) must invalidate cache.
        let _ = std::fs::remove_file(&path);
        let recreated = format!(
            "{}{}",
            padded_assistant_line(now_ts - 1800.0, "msg_recreate_01", "claude-opus-5-5", 256),
            padded_assistant_line(now_ts - 600.0, "msg_recreate_02", "claude-opus-5-5", 256),
        );
        std::fs::write(&path, recreated).unwrap();
        let after_recreate = shapes(&path, now_ts - 15_000.0, now_ts, limits, &mut failures);
        assert_eq!(after_recreate.req_mids(), vec!["msg_recreate_01", "msg_recreate_02"]);
    }

    #[test]
    fn trace_shape_cache_invalidates_fail_closed_on_inode_swap() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("inode-swap");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 3600.0;
        let t1 = now_ts;
        let seat = "trace-seat";
        let session = "1a0de500-1111-4222-8333-944455556666";
        let limits = TraceCacheLimits::default();

        let home = scratch.path().join("home");
        let path = home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Build > 5 KiB identical tail so a rename-replacement with a different head record preserves both
        // `file_len >= cached_offset` AND the exact 4 KiB tail SHA-256 at `cached_offset` — isolating the inode check.
        let shared_tail = padded_assistant_line(now_ts - 300.0, "msg_inode_tail", "claude-opus-5-5", 5200);
        assert!(shared_tail.len() > TRACE_TAIL_HASH_BYTES);

        let orig_head = padded_assistant_line(now_ts - 1800.0, "msg_inode_orig_head", "claude-opus-5-5", 200);
        std::fs::write(&path, format!("{orig_head}{shared_tail}")).unwrap();

        let seats = BTreeMap::from([(seat.to_owned(), vec![session.to_owned()])]);
        let explicit = BTreeSet::new();

        // Warm the cache on the original inode.
        let mut failures = Vec::new();
        let orig_shapes = shapes(&path, t0, t1, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(orig_shapes.req_mids(), vec!["msg_inode_orig_head", "msg_inode_tail"]);

        // Keep the original file descriptor open so the OS cannot recycle its inode number across rename.
        let mut pinned_old = File::open(&path).unwrap();
        let old_meta = pinned_old.metadata().unwrap();
        let old_len = old_meta.len();
        let old_dev_ino = file_dev_ino(&old_meta);
        let old_tail_sha = read_tail_sha256(&mut pinned_old, old_len).unwrap();

        // Atomically rename-replace `path` with a new inode carrying a different head record, equal byte length,
        // and the exact same 4 KiB tail bytes.
        let swapped_head = padded_assistant_line(now_ts - 1800.0, "msg_inode_swap_head", "claude-opus-5-5", 200);
        assert_eq!(swapped_head.len(), orig_head.len(), "equal-size replacement preserves offset");
        let replacement = path.with_extension("jsonl.new");
        let swapped_body = format!("{swapped_head}{shared_tail}");
        std::fs::write(&replacement, &swapped_body).unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        let mut new_fh = File::open(&path).unwrap();
        let new_meta = new_fh.metadata().unwrap();
        let new_dev_ino = file_dev_ino(&new_meta);
        #[cfg(unix)]
        assert_ne!(old_dev_ino, new_dev_ino, "rename-replacement must yield a new inode");
        assert!(new_meta.len() >= old_len, "replacement size must be >= cached offset");
        assert_eq!(
            read_tail_sha256(&mut new_fh, old_len).unwrap(),
            old_tail_sha,
            "tail SHA-256 must match so only the inode check triggers invalidation"
        );
        drop(new_fh);

        // Fail-closed re-parse via shapes() must read the new inode's head record, never the stale cached one.
        let after_swap = shapes(&path, t0, t1, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(
            after_swap.req_mids(),
            vec!["msg_inode_swap_head", "msg_inode_tail"],
            "inode swap at same path must force fail-closed full re-parse"
        );

        // Verify full Chrome Trace Event JSON parity against a fresh cold build on an uncached copy.
        let swap_doc = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let cold_home = scratch.path().join("cold-oracle");
        let cold_path = cold_home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(cold_path.parent().unwrap()).unwrap();
        std::fs::write(&cold_path, &swapped_body).unwrap();
        let cold_doc = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&cold_home), None, &[], limits);
        assert_eq!(swap_doc, cold_doc, "inode-swap re-parse must match cold build byte-for-byte");

        drop(pinned_old);
    }

    #[test]
    fn trace_shape_cache_handles_incomplete_trailing_line_and_early_hi_break() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("partial-and-hi");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let path = scratch.path().join("partial.jsonl");
        let limits = TraceCacheLimits::default();

        let l1 = padded_assistant_line(now_ts - 1200.0, "msg_p1", "claude-opus-5-5", 64);
        let l2_full = padded_assistant_line(now_ts - 600.0, "msg_p2", "claude-opus-5-5", 64);
        let l2_no_nl = l2_full.trim_end_matches('\n');
        std::fs::write(&path, format!("{l1}{l2_no_nl}")).unwrap();

        let mut failures = Vec::new();
        let got1 = shapes(&path, now_ts - 1800.0, now_ts, limits, &mut failures);
        assert_eq!(got1.len(), 1, "incomplete trailing line must wait for newline");
        assert_eq!(got1.req_mids()[0], "msg_p1");

        // Finish writing the newline and append a future line > hi of the first query.
        let l3_future = padded_assistant_line(now_ts + 7200.0, "msg_p3_future", "claude-opus-5-5", 64);
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\n").unwrap();
            f.write_all(l3_future.as_bytes()).unwrap();
            f.flush().unwrap();
        }

        // First query breaks early on l3_future (> t1 + HOUR) so it must NOT advance cached offset past l3_future.
        let got2 = shapes(&path, now_ts - 1800.0, now_ts, limits, &mut failures);
        assert_eq!(got2.req_mids(), vec!["msg_p1", "msg_p2"]);

        // Wider query up to now + 3h must see all three records including msg_p3_future.
        let got3 = shapes(&path, now_ts - 1800.0, now_ts + 10_800.0, limits, &mut failures);
        assert_eq!(got3.req_mids(), vec!["msg_p1", "msg_p2", "msg_p3_future"]);
    }

    #[test]
    fn trace_shape_cache_enforces_lru_file_and_byte_bounds_and_heap_census() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("lru-bounds");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let limits = TraceCacheLimits::default();

        // Populate DEFAULT_TRACE_CACHE_MAX_FILES + 12 distinct files through shapes() and verify global cap + census.
        let mut failures = Vec::new();
        let line = padded_assistant_line(now_ts - 300.0, "msg_lru_01", "claude-opus-5-5", 64);
        let total_files = limits.max_files + 12;
        for i in 0..total_files {
            let p = scratch.path().join(format!("s-{i:04}.jsonl"));
            std::fs::write(&p, &line).unwrap();
            let got = shapes(&p, now_ts - 1800.0, now_ts, limits, &mut failures);
            assert_eq!(got.len(), 1);
        }
        assert!(failures.is_empty());

        let (entries, bytes) = {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            let sum_bytes: usize = cache.entries.values().map(|e| e.bytes).sum();
            assert_eq!(cache.bytes, sum_bytes, "tracked byte total must match sum of entries");
            (cache.entries.len(), cache.bytes)
        };
        assert!(
            entries <= limits.max_files,
            "cache entries {} exceeded max_files {}",
            entries,
            limits.max_files
        );
        assert!(
            bytes <= limits.max_bytes,
            "cache bytes {} exceeded max_bytes {}",
            bytes,
            limits.max_bytes
        );

        let reading = crate::census_row::of("bones.trace.trace-shapes", fleetd_infra::heap::registered);
        assert_eq!(reading.bound_kind, "trace.cache_max_files");
        assert_eq!(reading.entries, entries);
        assert_eq!(reading.bytes, Some(bytes as u64));
        assert_eq!(reading.bound, Some(limits.max_files));
        assert_eq!(reading.bound_bytes, Some(limits.max_bytes as u64));

        // Verify byte-cap LRU eviction and oversize single-entry rejection deterministically.
        let mk_entry = |bytes: usize| TraceShapeEntry {
            tick: 0,
            dev: 1,
            ino: 1,
            len: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            covered_from: 0.0,
            prefix_end: None,
            offset: 0,
            tail_sha256: [0; 32],
            shapes: ShapeStore::default(),
            bytes,
        };
        let mut local = TraceShapeCache::default();
        let small = TraceCacheLimits { max_files: 10, max_bytes: 1000 };
        local.insert_with_limits(PathBuf::from("a"), mk_entry(400), small);
        local.insert_with_limits(PathBuf::from("b"), mk_entry(400), small);
        // Touch "a" by re-inserting so "b" is LRU.
        local.insert_with_limits(PathBuf::from("a"), mk_entry(400), small);
        local.insert_with_limits(PathBuf::from("c"), mk_entry(400), small);
        assert!(!local.entries.contains_key(Path::new("b")), "LRU entry 'b' must be evicted under byte cap");
        assert!(local.entries.contains_key(Path::new("a")));
        assert!(local.entries.contains_key(Path::new("c")));
        assert_eq!(local.bytes, 800);

        // Oversize single entry > max_bytes must never be admitted.
        local.insert_with_limits(PathBuf::from("huge"), mk_entry(1500), small);
        assert!(!local.entries.contains_key(Path::new("huge")));
        assert_eq!(local.bytes, 800);
    }

    /// The window's transcripts were just over the cache's bound, and a pass that drops its own earlier files for its
    /// later ones leaves the next pass, in the same order, none it can use. What fits stays warm; only the rest is read
    /// again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_larger_than_the_cache_reads_only_the_overflow_again() {
        const LINE: usize = 256 * 1024;
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let defaults = TraceCacheLimits::default();
        let limits = TraceCacheLimits { max_files: 4, max_bytes: defaults.max_bytes };
        {
            let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.apply_limits(TraceCacheLimits { max_files: 0, max_bytes: 0 });
            cache.apply_limits(limits);
        }
        let scratch = ScratchDir::new("overflow");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let home = scratch.path().join("home");
        let folder = home.join("projects/-work");
        std::fs::create_dir_all(&folder).unwrap();
        let mut seats = BTreeMap::new();
        for i in 0..6 {
            let session = format!("0000000{i}-3333-4222-8333-944455550001");
            let line = padded_assistant_line(now_ts - 300.0, &format!("msg_over_{i}"), "claude-opus-5-5", LINE);
            std::fs::write(folder.join(format!("{session}.jsonl")), line).unwrap();
            seats.insert(format!("seat-{i}"), vec![session]);
        }
        let unfiltered = BTreeSet::new();
        let load = || {
            let before = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes");
            let doc = build(now_ts - 3600.0, now_ts, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
            (doc, fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes").saturating_sub(before))
        };
        let (first, cold) = load();
        let (again, warm) = load();
        trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).apply_limits(defaults);
        println!("six transcripts, a cache of four: the first load read {cold} bytes, the next {warm}");
        assert_eq!(first["otherData"]["events"]["request"], 6, "{}", first["otherData"]);
        assert_eq!(again, first);
        assert!(cold > 6 * LINE as u64, "the first load is cold, read {cold}");
        assert!(warm * 2 < cold, "four of six were held, and the next load read {warm} of {cold} bytes");
    }

    #[test]
    fn a_packed_transcript_is_drawn_as_its_plain_file_was() {
        use fleetd_infra::transcript::stored_frame;
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("packed");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let session = "77770000-1111-4222-8333-944455556666";
        let folder = scratch.path().join("home/projects/-work");
        let helpers = folder.join(session).join("subagents");
        std::fs::create_dir_all(&helpers).unwrap();
        let (lead, helper) = (folder.join(format!("{session}.jsonl")), helpers.join("agent-a1.jsonl"));
        std::fs::write(helpers.join("agent-a1.meta.json"), r#"{"agentType":"reader"}"#).unwrap();
        std::fs::write(&lead, padded_assistant_line(now_ts - 300.0, "msg_lead", "claude-opus-5-5", 4000)).unwrap();
        std::fs::write(&helper, padded_assistant_line(now_ts - 200.0, "msg_helper", "claude-opus-5-5", 4000)).unwrap();
        let seats = BTreeMap::from([("seat-p".to_owned(), vec![session.to_owned()])]);
        let home = scratch.path().join("home");
        let limits = TraceCacheLimits::default();
        let draw = |limits| build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), std::slice::from_ref(&home), None, &[], limits);
        let plain = draw(limits);
        assert_eq!(plain["otherData"]["events"]["request"], 2, "{}", plain["otherData"]);

        let twin = |path: &Path| path.with_extension("jsonl.zst");
        for path in [&lead, &helper] {
            std::fs::write(twin(path), stored_frame(&std::fs::read(path).unwrap())).unwrap();
            std::fs::remove_file(path).unwrap();
        }
        for limits in [limits, limits, TraceCacheLimits { max_files: 0, ..limits }] {
            assert_eq!(draw(limits), plain, "packed");
        }
        // What is held of a packed one goes by the packed file, so an unchanged one is not unpacked at each draw.
        draw(limits);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            let (held, disk) = (&cache.entries[&twin(&lead)], std::fs::metadata(twin(&lead)).unwrap());
            let (dev, ino, len, mtime_ns, ctime_ns, _) = chat_meta_stamp(&disk);
            assert_eq!((held.dev, held.ino, held.len, held.mtime_ns, held.ctime_ns, held.offset), (dev, ino, len, mtime_ns, ctime_ns, len));
        }

        // The session goes on: its new rows stand alone in a new plain file, empty at first.
        for (text, requests) in [(String::new(), 2), (padded_assistant_line(now_ts - 100.0, "msg_later", "claude-opus-5-5", 10), 3)] {
            std::fs::write(&lead, text).unwrap();
            let doc = draw(limits);
            assert_eq!(doc["otherData"]["events"]["request"], requests, "{}", doc["otherData"]);
        }
        std::fs::remove_file(&lead).unwrap();
        std::fs::write(twin(&lead), &stored_frame(&[b'x'; 200])[..60]).unwrap();
        let damaged = draw(limits);
        assert!(damaged["otherData"].to_string().contains("1 transcript read failure(s)"), "said, never no rows: {}", damaged["otherData"]);
    }

    #[test]
    fn trace_shape_cache_zero_limits_disable_caching_and_clear_entries() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("zero-limits");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 3600.0;
        let t1 = now_ts;
        let home = scratch.path().join("home");
        let session = "00000000-1111-4222-8333-944455556666";
        let path = home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, padded_assistant_line(now_ts - 300.0, "msg_zero_01", "claude-opus-5-5", 128)).unwrap();

        let seats = BTreeMap::from([("seat-z".to_owned(), vec![session.to_owned()])]);
        let unfiltered = BTreeSet::new();
        let defaults = TraceCacheLimits::default();

        // Populate cache under defaults.
        let baseline = build(t0, t1, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], defaults);
        assert_eq!(baseline["otherData"]["events"]["request"], 1);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(cache.entries.len(), 1);
            assert!(cache.bytes > 0);
        }

        // max_files = 0 clears existing entries and bypasses caching while still returning exact output.
        let files_zero = TraceCacheLimits { max_files: 0, max_bytes: defaults.max_bytes };
        let doc_files_zero = build(t0, t1, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], files_zero);
        assert_eq!(doc_files_zero, baseline);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(cache.entries.len(), 0, "max_files=0 must clear existing entries and insert none");
            assert_eq!(cache.bytes, 0);
        }
        let reading = crate::census_row::of("bones.trace.trace-shapes", || vec![trace_shape_cache_census()]);
        assert_eq!(reading.bound, Some(0));
        assert_eq!(reading.bound_bytes, Some(defaults.max_bytes as u64));
        assert_eq!(reading.entries, 0);
        assert_eq!(reading.bytes, Some(0));

        // Re-populate cache under defaults, then disable via max_bytes = 0.
        let _ = build(t0, t1, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], defaults);
        assert_eq!(trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).entries.len(), 1);

        let bytes_zero = TraceCacheLimits { max_files: defaults.max_files, max_bytes: 0 };
        let doc_bytes_zero = build(t0, t1, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], bytes_zero);
        assert_eq!(doc_bytes_zero, baseline);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(cache.entries.len(), 0, "max_bytes=0 must clear existing entries and insert none");
            assert_eq!(cache.bytes, 0);
        }
        let reading = crate::census_row::of("bones.trace.trace-shapes", || vec![trace_shape_cache_census()]);
        assert_eq!(reading.bound, Some(defaults.max_files));
        assert_eq!(reading.bound_bytes, Some(0));
        assert_eq!(reading.entries, 0);
        assert_eq!(reading.bytes, Some(0));

        // Restore default limits on global cache for subsequent tests.
        trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).apply_limits(defaults);
    }

    #[test]
    fn trace_shape_cache_evicts_inactive_paths_only_on_unfiltered_refresh() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let limits = TraceCacheLimits::default();
        {
            let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.apply_limits(TraceCacheLimits { max_files: 0, max_bytes: 0 });
            cache.apply_limits(limits);
        }
        let scratch = ScratchDir::new("active-set");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 3600.0;
        let t1 = now_ts;
        let home = scratch.path().join("home");
        let sess_a = "aaaaaaaa-1111-4222-8333-944455550001";
        let sess_b = "bbbbbbbb-1111-4222-8333-944455550002";
        let path_a = home.join("projects/-work").join(format!("{sess_a}.jsonl"));
        let path_b = home.join("projects/-work").join(format!("{sess_b}.jsonl"));
        std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();
        std::fs::write(&path_a, padded_assistant_line(now_ts - 300.0, "msg_seat_a", "claude-opus-5-5", 128)).unwrap();
        std::fs::write(&path_b, padded_assistant_line(now_ts - 300.0, "msg_seat_b", "claude-opus-5-5", 256)).unwrap();
        let canon_a = std::fs::canonicalize(&path_a).unwrap();
        let canon_b = std::fs::canonicalize(&path_b).unwrap();

        let seats_both = BTreeMap::from([
            ("seat-a".to_owned(), vec![sess_a.to_owned()]),
            ("seat-b".to_owned(), vec![sess_b.to_owned()]),
        ]);
        let seats_only_a = BTreeMap::from([("seat-a".to_owned(), vec![sess_a.to_owned()])]);
        let unfiltered = BTreeSet::new();

        // 1. Unfiltered refresh caches both seat-a and seat-b.
        let _ = build(t0, t1, (&seats_both, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        let (bytes_a, bytes_b) = {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.entries.contains_key(&canon_a), "seat-a must be cached");
            assert!(cache.entries.contains_key(&canon_b), "seat-b must be cached");
            let ba = cache.entries[&canon_a].bytes;
            let bb = cache.entries[&canon_b].bytes;
            assert_eq!(cache.bytes, ba + bb);
            (ba, bb)
        };

        // 2. Seat-filtered query (`--seat seat-a` through serve()) must preserve seat-b's cached entry.
        let home_for_serve = home.clone();
        let seats_for_serve = seats_only_a.clone();
        let sources = Sources {
            seats: Some(Arc::new(move || seats_for_serve.clone())),
            homes: Some(Arc::new(move || vec![home_for_serve.clone()])),
            chat_dir: None,
            lane: |s| s.to_owned(),
        };
        let args: Vec<String> = ["--since", "1h", "--seat", "seat-a", "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (_lines, rc) = serve(&sources, &[], &args, now_ts, limits, Instant::now() + READ_FOR).unwrap();
        assert_eq!(rc, 0);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.entries.contains_key(&canon_a), "seat-a must remain cached");
            assert!(
                cache.entries.contains_key(&canon_b),
                "filtered --seat query must preserve seat-b's cached entry"
            );
            assert_eq!(cache.bytes, bytes_a + bytes_b);
        }

        // 3. Unfiltered refresh where seat-b is no longer listed must evict seat-b immediately.
        let _ = build(t0, t1, (&seats_only_a, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.entries.contains_key(&canon_a), "active seat-a must remain cached");
            assert!(
                !cache.entries.contains_key(&canon_b),
                "inactive seat-b must be evicted on unfiltered refresh"
            );
            assert_eq!(cache.bytes, bytes_a, "total_bytes must drop by evicted seat-b's bytes");
            assert_eq!(cache.bytes, cache.entries.values().map(|e| e.bytes).sum::<usize>());
        }
    }

    /// The Trace page takes its window from the query (`?since=6h`, default 1h): an unfiltered refresh on a shorter
    /// window skips a listed session's transcript by mtime, and must not evict that session's cached shapes, or the
    /// longer window rescans the whole transcript cold on its next refresh.
    #[test]
    fn trace_shape_cache_keeps_listed_sessions_across_unfiltered_windows() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let limits = TraceCacheLimits::default();
        {
            let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.apply_limits(TraceCacheLimits { max_files: 0, max_bytes: 0 });
            cache.apply_limits(limits);
        }
        let scratch = ScratchDir::new("windows");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let home = scratch.path().join("home");
        let sess_a = "aaaaaaaa-2222-4222-8333-944455550001";
        let sess_b = "bbbbbbbb-2222-4222-8333-944455550002";
        let path_a = home.join("projects/-work").join(format!("{sess_a}.jsonl"));
        let path_b = home.join("projects/-work").join(format!("{sess_b}.jsonl"));
        std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();
        // seat-a last wrote 3 h ago: the 6h window lists its transcript, the 1h window skips it by mtime.
        let written_a = now_ts - 10_800.0;
        std::fs::write(&path_a, padded_assistant_line(written_a, "msg_window_a", "claude-opus-5-5", 256 * 1024)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path_a)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(written_a as u64))
            .unwrap();
        std::fs::write(&path_b, padded_assistant_line(now_ts - 300.0, "msg_window_b", "claude-opus-5-5", 128)).unwrap();
        let canon_a = std::fs::canonicalize(&path_a).unwrap();
        let canon_b = std::fs::canonicalize(&path_b).unwrap();
        let seats = BTreeMap::from([
            ("seat-a".to_owned(), vec![sess_a.to_owned()]),
            ("seat-b".to_owned(), vec![sess_b.to_owned()]),
        ]);
        let unfiltered = BTreeSet::new();
        let homes = std::slice::from_ref(&home);

        // 1. The 6h page caches both transcripts.
        let wide = build(now_ts - 21_600.0, now_ts, (&seats, &unfiltered), homes, None, &[], limits);
        assert_eq!(wide["otherData"]["events"]["request"], 2, "{}", wide["otherData"]);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.entries.contains_key(&canon_a) && cache.entries.contains_key(&canon_b));
        }

        // 2. The default 1h page over the same seats skips seat-a's transcript by mtime; seat-a is still listed.
        let narrow = build(now_ts - 3_600.0, now_ts, (&seats, &unfiltered), homes, None, &[], limits);
        assert_eq!(narrow["otherData"]["events"]["request"], 1, "{}", narrow["otherData"]);
        {
            let cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            assert!(cache.entries.contains_key(&canon_a), "a listed session's entry must outlive a shorter window");
            assert!(cache.entries.contains_key(&canon_b));
            assert_eq!(cache.bytes, cache.entries.values().map(|e| e.bytes).sum::<usize>());
        }

        // 3. The 6h page again is warm: it reads seat-a's 4 KiB tail check, never its 256 KiB transcript.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes from /proc/thread-self/io");
        let wide_again = build(now_ts - 21_600.0, now_ts, (&seats, &unfiltered), homes, None, &[], limits);
        let read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(wide_again, wide);
        assert!(read < 64 * 1024, "the 6h re-view after a 1h refresh read {read} bytes, expected < 64 KiB (a warm hit)");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trace_seek_skips_giant_snapshot_lines_with_bounded_rchar_and_exact_parity() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let limits = TraceCacheLimits::default();
        {
            let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.apply_limits(TraceCacheLimits { max_files: 0, max_bytes: 0 });
            cache.apply_limits(limits);
        }
        let scratch = ScratchDir::new("seek-giant");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 3600.0;
        let t1 = now_ts;
        let seat = "trace-seat";
        let session = "5e551000-1111-4222-8333-944455557777";
        let home = scratch.path().join("home");
        let path = home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Build an ~18 MiB transcript with multi-MiB old `file-history-snapshot` lines whose `"timestamp"` sits at
        // the very END of each line (after byte 4096, matching live Claude transcripts), plus a small ~200 KiB recent
        // window in [now - 30m, now - 1m].
        let mut f = std::fs::File::create(&path).unwrap();
        let blob_3m = "b".repeat(3 * 1024 * 1024);
        for i in 0..5 {
            let old_ts = now_ts - 28_800.0 + (i as f64) * 3000.0;
            // Alphabetical keys place "blob" (3 MiB) before "timestamp", pushing "timestamp" past byte 4096.
            let snap = json!({
                "blob": &blob_3m,
                "timestamp": iso(old_ts),
                "type": "file-history-snapshot",
            })
            .to_string();
            f.write_all(snap.as_bytes()).unwrap();
            f.write_all(b"\n").unwrap();
            f.write_all(
                padded_assistant_line(old_ts + 10.0, &format!("msg_old_{i}"), "claude-opus-5-5", 1024).as_bytes(),
            )
            .unwrap();
        }
        // Boundary lines ~3h ago (outside [t0 - 1h, t1 + 1h])
        for i in 0..8 {
            let boundary_ts = now_ts - 10_800.0 + (i as f64) * 60.0;
            f.write_all(
                padded_assistant_line(boundary_ts, &format!("msg_bound_{i}"), "claude-opus-5-5", 16 * 1024).as_bytes(),
            )
            .unwrap();
        }
        // Recent window [now - 30m, now - 1m] (~250 KiB)
        for i in 0..10 {
            let rec_ts = now_ts - 1800.0 + (i as f64) * 120.0;
            f.write_all(padded_user_line(rec_ts, 4096).as_bytes()).unwrap();
            f.write_all(
                padded_assistant_line(rec_ts + 5.0, &format!("msg_recent_{i}"), "claude-opus-5-5", 8192).as_bytes(),
            )
            .unwrap();
        }
        f.flush().unwrap();
        drop(f);

        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(file_size >= 15 * 1024 * 1024, "fixture must be >= 15 MiB, got {file_size}");

        let seats = BTreeMap::from([(seat.to_owned(), vec![session.to_owned()])]);
        let unfiltered = BTreeSet::new();

        // Cold build: galloping-from-EOF + bounded-chunk probe must skip the 15 MiB old prefix without reading it.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes");
        let cold_doc = build(t0, t1, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        eprintln!(
            "cold seek over {:.2} MiB giant-snapshot transcript read {:.2} MiB ({cold_rchar} bytes)",
            file_size as f64 / 1_048_576.0,
            cold_rchar as f64 / 1_048_576.0
        );
        assert_eq!(cold_doc["otherData"]["events"]["request"], 10, "{}", cold_doc["otherData"]);

        // Parity oracle: linear full scan from byte 0 (with cache disabled) must match byte-for-byte.
        let mut oracle_file = BufReader::new(File::open(&path).unwrap());
        let oracle_scan = scan_shapes_from(&mut oracle_file, 0, t0 - HOUR, t1 + HOUR);
        let oracle_shapes = collect_window(&oracle_scan.shapes, t0 - HOUR, t1 + HOUR);
        let cached_shapes = shapes(&path, t0, t1, limits, &mut Vec::new());
        assert_eq!(cached_shapes.req_mids(), oracle_shapes.req_mids(), "seek must match linear byte-0 scan");

        assert!(
            cold_rchar < 4 * 1024 * 1024,
            "cold /trace seek+scan over 15+ MiB giant-snapshot transcript read {} bytes ({:.2} MiB), expected < 4 MiB",
            cold_rchar,
            cold_rchar as f64 / 1_048_576.0
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trace_shape_cache_wider_window_reuses_cached_tail_without_rereading_eof() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let limits = TraceCacheLimits::default();
        {
            let mut cache = trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache.apply_limits(TraceCacheLimits { max_files: 0, max_bytes: 0 });
            cache.apply_limits(limits);
        }
        let scratch = ScratchDir::new("wider-reuse");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let seat = "trace-seat";
        let session = "5e552000-1111-4222-8333-944455558888";
        let home = scratch.path().join("home");
        let path = home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // ~1.2 MiB of earlier lines at [now - 3.5h, now - 2.5h] + ~5 MiB of recent lines at [now - 40m, now - 1m].
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..80 {
            let ts = now_ts - 12_600.0 + (i as f64) * 40.0;
            f.write_all(
                padded_assistant_line(ts, &format!("msg_early_{i:03}"), "claude-opus-5-5", 15 * 1024).as_bytes(),
            )
            .unwrap();
        }
        for i in 0..320 {
            let ts = now_ts - 2400.0 + (i as f64) * 7.0;
            f.write_all(
                padded_assistant_line(ts, &format!("msg_tail_{i:03}"), "claude-opus-5-5", 16 * 1024).as_bytes(),
            )
            .unwrap();
        }
        f.flush().unwrap();
        drop(f);

        let seats = BTreeMap::from([(seat.to_owned(), vec![session.to_owned()])]);
        let unfiltered = BTreeSet::new();

        // 1. Warm the cache with 1h window (caches the ~5 MiB recent tail).
        let narrow = build(now_ts - 3600.0, now_ts, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        assert_eq!(narrow["otherData"]["events"]["request"], 320);

        // 2. Widen to 4h window: must scan ONLY the ~1.2 MiB earlier prefix, never re-reading the ~5 MiB cached tail.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes");
        let wide = build(now_ts - 14_400.0, now_ts, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        let widen_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        eprintln!(
            "wider 1h->4h window reuse read {:.2} MiB ({widen_rchar} bytes)",
            widen_rchar as f64 / 1_048_576.0
        );
        assert_eq!(wide["otherData"]["events"]["request"], 400);

        // 3. BOF full-file hit: a second widening to 8h after already reaching byte 0 must read < 32 KiB.
        //    Run BEFORE the `max_files: 0` cold oracle below, which intentionally clears the global cache.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes");
        let wider = build(now_ts - 28_800.0, now_ts, (&seats, &unfiltered), std::slice::from_ref(&home), None, &[], limits);
        let bof_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r1);
        assert_eq!(wider["otherData"]["events"]["request"], 400);
        assert!(
            bof_rchar < 32 * 1024,
            "widening 4h->8h on BOF-covered file read {bof_rchar} bytes, expected < 32 KiB"
        );

        // Cold oracle on separate uncached copy must match byte-for-byte.
        let oracle_home = scratch.path().join("oracle-home");
        let oracle_path = oracle_home.join("projects/-work").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(oracle_path.parent().unwrap()).unwrap();
        std::fs::copy(&path, &oracle_path).unwrap();
        let cold_wide = build(
            now_ts - 14_400.0,
            now_ts,
            (&seats, &unfiltered),
            std::slice::from_ref(&oracle_home),
            None,
            &[],
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
        );
        assert_eq!(wide, cold_wide, "prefix-extended wider trace must match cold build byte-for-byte");
        assert!(
            widen_rchar < 3 * 1024 * 1024,
            "widening 1h->4h re-read {} bytes ({:.2} MiB), expected < 3 MiB (only the ~1.2 MiB prefix)",
            widen_rchar,
            widen_rchar as f64 / 1_048_576.0
        );
    }

    /// One tool call as Claude Code writes it: the request, its result and the hook records between, which no line draws.
    fn call_lines(at: f64, id: &str, pad: usize) -> String {
        let pad = "p".repeat(pad);
        let line = |v: Value| format!("{v}\n");
        let mut out = line(json!({"type": "assistant", "timestamp": iso(at), "message": {"id": format!("msg_{id}"), "model": "claude-opus-5-5",
            "content": [{"type": "tool_use", "id": format!("toolu_{id}"), "name": "REPL", "input": {"code": pad}}],
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 200, "output_tokens": 15}}}));
        for _ in 0..2 {
            out.push_str(&line(json!({"type": "attachment", "timestamp": iso(at + 1.0), "attachment": {"type": "hook_success", "stdout": pad}})));
        }
        out.push_str(&line(json!({"type": "user", "timestamp": iso(at + 1.0), "message": {"content": [{"type": "tool_result", "tool_use_id": format!("toolu_{id}"), "content": pad}]}})));
        out
    }

    /// A window of `files` transcripts of `calls` calls each, one seat's session apiece.
    fn busy_window(home: &Path, now_ts: f64, files: usize, calls: usize) -> (BTreeMap<String, Vec<String>>, Vec<PathBuf>, u64) {
        let project = home.join("projects/-work");
        std::fs::create_dir_all(&project).unwrap();
        let (mut seats, mut paths, mut bytes) = (BTreeMap::new(), Vec::new(), 0);
        for f in 0..files {
            let session = format!("busy-{f:03}");
            let text: String = (0..calls).map(|c| call_lines(now_ts - 3000.0 + c as f64 * 5.0, &format!("{f:03}_{c:04}"), 1500)).collect();
            let path = project.join(format!("{session}.jsonl"));
            std::fs::write(&path, &text).unwrap();
            bytes += text.len() as u64;
            seats.insert(format!("seat-{f:03}"), vec![session]);
            paths.push(path);
        }
        (seats, paths, bytes)
    }

    fn read_by<T>(f: impl FnOnce() -> T) -> (T, u64) {
        let before = fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes");
        let out = f();
        (out, fleetd_infra::proc::thread_read_bytes().expect("thread_read_bytes").saturating_sub(before))
    }

    fn append_call(path: &Path, at: f64, id: &str) -> u64 {
        let new = call_lines(at, id, 1500);
        std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(new.as_bytes()).unwrap();
        new.len() as u64
    }

    /// An ask nobody waits for any more ends: seven days of 27 seats read on for minutes after its caller had gone.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_trace_past_its_time_stops_reading_and_says_so() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("past-its-time");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let (seats, _, whole) = busy_window(scratch.path(), now_ts, 24, 200);
        let homes = [scratch.path().to_path_buf()];
        let limits = TraceCacheLimits { max_files: 256, max_bytes: 64 << 20 };
        let ask = |until| {
            *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
            read_by(|| build_until(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits, until))
        };
        let (all, read) = ask(Instant::now() + READ_FOR);
        assert!(all.is_ok() && read >= whole, "the whole window read {read} of {whole} bytes");
        let (late, read) = ask(Instant::now());
        let why = late.unwrap_err();
        assert!(why.contains("stopped after 0 of 24 transcripts") && why.contains("shorter --since"), "{why}");
        assert!(read < whole / 100, "a late ask read {read} of {whole} bytes");
        assert!(
            trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()).pass.is_none(),
            "timeout error must clear cache.pass via RAII guard"
        );
    }

    /// Half the cap's bytes a record hold it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_refresh_of_a_busy_window_reads_the_new_rows_not_the_window() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("busy-window");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let (files, calls) = (24, 200);
        let (seats, paths, whole) = busy_window(scratch.path(), now_ts, files, calls);
        let records = files * calls * 4;
        let limits = TraceCacheLimits { max_files: 256, max_bytes: records * (64 << 20) / 156_626 / 2 };
        let homes = [scratch.path().to_path_buf()];
        let draw = || build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits);
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
        let (cold, cold_read) = read_by(draw);
        assert_eq!(cold["otherData"]["events"]["tool call"], files * calls);
        assert!(cold_read >= whole, "the cold draw read {cold_read} of {whole} bytes: the measure sees no reads");
        let new: u64 = paths.iter().enumerate().map(|(f, p)| append_call(p, now_ts - 10.0, &format!("{f:03}_new"))).sum();
        let (warm, warm_read) = read_by(draw);
        assert_eq!(warm["otherData"]["events"]["tool call"], files * (calls + 1));
        // Each grown transcript: its new rows, and the 4 KiB tail checked before and after them.
        let ceiling = new + files as u64 * 16 * 1024;
        assert!(warm_read <= ceiling, "a refresh read {warm_read} bytes for {new} new ({whole} in the window), over {ceiling}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_restart_reads_the_kept_shapes_and_the_new_rows() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("restart");
        let kept = scratch.path().join(KEPT_REL);
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let (files, calls) = (12, 100);
        let (seats, paths, whole) = busy_window(scratch.path(), now_ts, files, calls);
        let limits = TraceCacheLimits::default();
        let homes = [scratch.path().to_path_buf()];
        let restart = || *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
        let draw = || {
            load_shapes(&kept, limits);
            let doc = build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits);
            keep_shapes(&kept, limits, whole / 2);
            doc
        };
        restart();
        draw();
        let written = std::fs::metadata(&kept).expect("the first draw keeps its shapes");
        let mut new: u64 = append_call(&paths[0], now_ts - 10.0, "000_new");
        draw();
        assert_eq!(std::fs::metadata(&kept).unwrap().modified().unwrap(), written.modified().unwrap(), "a draw of few new rows writes nothing");
        new += append_call(&paths[1], now_ts - 9.0, "001_new");
        // Another transcript at a held path is read whole, never drawn from what was kept of the old one.
        let swapped = call_lines(now_ts - 100.0, "swapped", 1500);
        std::fs::remove_file(&paths[2]).unwrap();
        std::fs::write(&paths[2], &swapped).unwrap();
        new += swapped.len() as u64;
        restart();
        let (after, read) = read_by(draw);
        restart();
        let cold = build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits);
        assert_eq!(after, cold, "the kept shapes draw what the transcripts say");
        let ceiling = written.len() + new + files as u64 * 24 * 1024;
        assert!(read <= ceiling && ceiling < whole / 2, "after a restart the draw read {read} bytes, over {ceiling} ({whole} in the window)");
    }

    /// Shapes kept by a build that says another version are not drawn, whatever they hold: here none, which would draw an
    /// empty hour and say nothing.
    #[test]
    #[cfg(target_os = "linux")]
    fn kept_shapes_of_another_version_are_a_cold_read() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("kept-version");
        let kept = scratch.path().join(KEPT_REL);
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let (files, calls) = (4, 50);
        let (seats, _paths, whole) = busy_window(scratch.path(), now_ts, files, calls);
        let limits = TraceCacheLimits::default();
        let homes = [scratch.path().to_path_buf()];
        let restart = || *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
        let draw = || {
            load_shapes(&kept, limits);
            build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits)
        };
        restart();
        let cold = draw();
        keep_shapes(&kept, limits, 1);
        let mut doc: Value = serde_json::from_slice(&fleetd_infra::checkpoint::load(&kept).unwrap().payload).unwrap();
        for held in doc["held"].as_array_mut().unwrap() {
            held["shapes"] = json!({});
        }
        let mut drawn_as = |v: Value| {
            doc["v"] = v;
            fleetd_infra::checkpoint::save(&kept, "test", &[], &serde_json::to_vec(&doc).unwrap()).unwrap();
            restart();
            read_by(draw)
        };
        let (own, _) = drawn_as(json!(KEPT_VERSION));
        assert_ne!(own, cold, "the emptied shapes of this version are the ones drawn, so the next asserts can fail");
        for other in [json!(KEPT_VERSION + 1), Value::Null] {
            let (after, read) = drawn_as(other.clone());
            assert_eq!(after, cold, "version {other} must be read cold");
            assert!(read >= whole, "version {other}: read {read} of {whole} bytes");
        }
    }

    /// A window over the cap is scanned again by every draw. Those bytes are not new, so they write no checkpoint.
    #[test]
    #[cfg(target_os = "linux")]
    fn draws_of_a_window_over_the_cap_do_not_rewrite_the_kept_shapes() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("kept-over-cap");
        let kept = scratch.path().join(KEPT_REL);
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let (files, calls) = (12, 50);
        let (seats, paths, whole) = busy_window(scratch.path(), now_ts, files, calls);
        let homes = [scratch.path().to_path_buf()];
        let limits = TraceCacheLimits { max_files: 2, max_bytes: 64 << 20 };
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
        let draw = || build(now_ts - 3600.0, now_ts, (&seats, &BTreeSet::new()), &homes, None, &[], limits);
        let stamp = || std::fs::metadata(&kept).unwrap().modified().unwrap();
        draw();
        keep_shapes(&kept, limits, whole / 2);
        let first = stamp();
        for _ in 0..3 {
            let (_, read) = read_by(draw);
            assert!(read >= whole / 2, "the window must be over the cap: a draw read {read} of {whole}");
            keep_shapes(&kept, limits, whole / 2);
            assert_eq!(stamp(), first, "a draw with no new row wrote the kept shapes again");
        }
        let new = append_call(&paths[0], now_ts - 10.0, "000_new");
        draw();
        keep_shapes(&kept, limits, new);
        assert_ne!(stamp(), first, "new rows still count toward the next write");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn short_window_trace_does_not_prune_wider_cached_window_into_cold_rescan() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("short-window-no-prune");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let path = scratch.path().join("session.jsonl");
        let limits = TraceCacheLimits::default();
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();

        // Build a ~4 MiB transcript spanning [now - 6h, now - 5m].
        let mut body = String::with_capacity(4_500_000);
        for i in 0..80 {
            let at = now_ts - 6.0 * HOUR + (i as f64) * 260.0;
            body.push_str(&padded_assistant_line(at, &format!("msg_w_{i:03}"), "claude-opus-5-5", 52_000));
        }
        std::fs::write(&path, &body).unwrap();
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));

        let mut failures = Vec::new();
        let wide1 = shapes(&path, now_ts - 6.0 * HOUR, now_ts, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(wide1.len(), 80);

        // Intervening 1h draw must not destroy the cached 6h shapes.
        let narrow = shapes(&path, now_ts - HOUR, now_ts, limits, &mut failures);
        assert!(failures.is_empty());
        assert!(!narrow.is_empty());

        let (wide2, read_after_short) = read_by(|| shapes(&path, now_ts - 6.0 * HOUR, now_ts, limits, &mut failures));
        assert!(failures.is_empty());
        assert_eq!(wide2.len(), wide1.len());
        assert!(
            read_after_short < 64 * 1024,
            "6h shapes() after an intervening 1h draw must stay warm (< 64 KiB), got {read_after_short} B"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn six_hour_live_scale_subagent_fleet_stays_warm_under_default_limits() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("live-scale-310");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let t0 = now_ts - 6.0 * HOUR;
        let t1 = now_ts;
        let limits = TraceCacheLimits::default();
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();

        let home = scratch.path().join("home");
        let project = home.join("projects/-work");
        std::fs::create_dir_all(&project).unwrap();

        let mut seats = BTreeMap::new();
        let mut lead_paths = Vec::new();
        let mut sub_paths = Vec::new();
        // 26 leads + 284 subagents = 310 transcript files (matching live 6h hub count).
        for i in 0..26usize {
            let sid = format!("60000000-0000-4000-8000-{i:012}");
            let lead = project.join(format!("{sid}.jsonl"));
            std::fs::write(
                &lead,
                padded_assistant_line(now_ts - 3600.0 + i as f64, &format!("msg_lead_{i:02}"), "claude-opus-5-5", 2048),
            )
            .unwrap();
            lead_paths.push(lead);
            seats.insert(format!("seat-{i:02}"), vec![sid.clone()]);

            let sub_dir = project.join(&sid).join("subagents");
            std::fs::create_dir_all(&sub_dir).unwrap();
            let sub_count = if i < 24 { 11 } else { 10 }; // 24*11 + 2*10 = 284 subagents
            for _j in 0..sub_count {
                let idx = sub_paths.len();
                let agent = format!("sub{idx:04}");
                let sub = sub_dir.join(format!("agent-{agent}.jsonl"));
                // Pad subagents past #256 (~80 KiB each => > 4.3 MiB overflow past 256-file cap).
                let pad = if 26 + idx >= 256 { 80 * 1024 } else { 512 };
                std::fs::write(
                    &sub,
                    padded_assistant_line(now_ts - 1800.0 + idx as f64, &format!("msg_sub_{idx:04}"), "claude-opus-5-5", pad),
                )
                .unwrap();
                sub_paths.push(sub);
            }
        }
        assert_eq!(lead_paths.len() + sub_paths.len(), 310);

        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));
        let explicit = BTreeSet::new();

        // 1. Cold draw populates cache.
        let _cold1 = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);

        // 2. Append 1 line (~2 KiB) to lead #0 and run a warm draw measuring thread rchar.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&lead_paths[0]).unwrap();
            f.write_all(padded_assistant_line(now_ts - 30.0, "msg_lead_00_append", "claude-opus-5-5", 2048).as_bytes()).unwrap();
            f.flush().unwrap();
        }
        let (warm_doc, warm_rchar) = read_by(|| {
            build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits)
        });
        eprintln!(
            "310-file 6h warm trace rchar: {} bytes ({:.2} KiB), size_of::<CompactOp>() = {} B",
            warm_rchar,
            warm_rchar as f64 / 1024.0,
            std::mem::size_of::<CompactOp>()
        );

        // Parity oracle: uncached cold build must match warm build byte-for-byte.
        let cold_oracle = build(
            t0,
            t1,
            (&seats, &explicit),
            std::slice::from_ref(&home),
            None,
            &[],
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
        );
        assert_eq!(warm_doc, cold_oracle, "warm 310-file build must match cold oracle exactly");
        assert!(
            warm_rchar < 64 * 1024,
            "warm 310-file 6h /trace after 1-line append read {warm_rchar} bytes ({:.2} MiB), expected < 64 KiB",
            warm_rchar as f64 / 1_048_576.0
        );
        assert!(
            std::mem::size_of::<CompactOp>() <= 16,
            "CompactOp inline size {} B must be <= 16 B so 1000+ transcripts fit inside trace.cache_max_bytes",
            std::mem::size_of::<CompactOp>()
        );

        // 3. Re-warm cache, then verify truncation & atomic-rename rotation on an overflow subagent (#270).
        let _rewarm = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let target_sub = &sub_paths[270];
        // Truncate to a shorter replacement record.
        std::fs::write(
            target_sub,
            padded_assistant_line(now_ts - 20.0, "msg_sub_0270_truncated", "claude-opus-5-5", 256),
        )
        .unwrap();
        let after_trunc = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let oracle_trunc = build(
            t0,
            t1,
            (&seats, &explicit),
            std::slice::from_ref(&home),
            None,
            &[],
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
        );
        assert_eq!(after_trunc, oracle_trunc, "truncation on subagent #270 must invalidate and match cold oracle");

        // Re-warm, then rotate via atomic rename (new inode).
        let _rewarm2 = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let tmp_sub = target_sub.with_extension("jsonl.rot");
        std::fs::write(
            &tmp_sub,
            format!(
                "{}{}",
                padded_assistant_line(now_ts - 15.0, "msg_sub_0270_rot_a", "claude-opus-5-5", 256),
                padded_assistant_line(now_ts - 10.0, "msg_sub_0270_rot_b", "claude-opus-5-5", 256),
            ),
        )
        .unwrap();
        std::fs::rename(&tmp_sub, target_sub).unwrap();
        let after_rot = build(t0, t1, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let oracle_rot = build(
            t0,
            t1,
            (&seats, &explicit),
            std::slice::from_ref(&home),
            None,
            &[],
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
        );
        assert_eq!(after_rot, oracle_rot, "rotation on subagent #270 must invalidate and match cold oracle");
        assert_eq!(after_rot["otherData"]["events"]["request"], 312);
    }

    // danger: refusal: byte ceiling must bound trace --json even when row count is below default_max_rows
    #[test]
    fn cap_json_doc_enforces_byte_cap_when_rows_exceed_max_bytes() {
        let mut tr = Trace::default();
        let (p_old, t_old) = tr.tid("older-seat", "lead", "lead old");
        let (p_new, t_new) = tr.tid("newer-seat", "lead", "lead new");
        for i in 0..400i64 {
            let (pid, tid) = if i < 200 { (p_old, t_old) } else { (p_new, t_new) };
            tr.add("row", json!({
                "ph": "i", "s": "t", "name": "row from", "cat": "chat",
                "pid": pid, "tid": tid, "ts": 1_700_000_000_000_000i64 + i * 1_000,
                "args": {"room": "fleet-general", "id": format!("r_{i:04}"), "from": "newer-seat", "bytes": 128}
            }));
        }
        let mut doc = tr.document(1_700_000_000.0, 1_700_000_400.0, Vec::new());
        let byte_cap = 8_192usize;
        let encoded = cap_json_doc(&mut doc, Some(10_000), DEFAULT_JSON_MAX_ROWS, byte_cap);
        assert!(encoded.len() <= byte_cap, "encoded {} B exceeded byte_cap {} B", encoded.len(), byte_cap);
        let parsed: Value = serde_json::from_str(&encoded).unwrap();
        let other = &parsed["otherData"];
        assert_eq!(other["truncated"], json!(true));
        assert_eq!(other["total_rows"], json!(400));
        let shown = other["shown_rows"].as_u64().unwrap() as usize;
        assert!(shown > 0 && shown < 400, "expected partial newest slice, got shown={shown}");
        assert_eq!(other["events"]["row"], json!(400), "exact full event count must remain intact");
        let out = parsed["traceEvents"].as_array().unwrap();
        let meta: Vec<&Value> = out.iter().filter(|e| e["ph"] == "M").collect();
        let data: Vec<&Value> = out.iter().filter(|e| e["ph"] != "M").collect();
        assert_eq!(data.len(), shown);
        assert_eq!(meta.len(), 2, "only metadata for kept newer-seat pid/tid should be retained: {meta:?}");
        assert_eq!(data.last().unwrap()["ts"], json!(1_700_000_000_000_000i64 + 399 * 1_000));
    }

    /// danger: stuck: live 24h /trace mix (queues + dup-mid streaming + tool calls/results + attachments) overflowed
    /// the 64 MiB byte cap at 137 B/shape and re-read uncached subagents cold (518 MiB/build) on every refresh.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_mix_24h_shapes_fit_in_budget_without_overflow_rescan() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("live-mix-compact");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let home = scratch.path().join("home");
        let project = home.join("projects/-work");
        std::fs::create_dir_all(&project).unwrap();
        let pad = "p".repeat(1200);
        let mut seats = BTreeMap::new();
        // 6 transcripts x 400 rounds x 7 records (~16,800 records) matching live trace-shapes.ckpt mix.
        for f in 0..6usize {
            let sid = format!("90000000-0000-4000-8000-{f:012}");
            let mut body = String::with_capacity(600_000);
            for r in 0..400usize {
                let at = now_ts - 80_000.0 + (r as f64) * 180.0;
                let mid = format!("msg_{f}_{r:04}");
                let tid = format!("toolu_{f}_{r:04}");
                body.push_str(&format!("{}\n", json!({"type":"queue-operation","timestamp":iso(at),"operation":"enqueue"})));
                body.push_str(&format!("{}\n", json!({"type":"queue-operation","timestamp":iso(at + 1.0),"operation":"dequeue"})));
                body.push_str(&format!("{}\n", json!({"type":"assistant","timestamp":iso(at + 2.0),"message":{"id":&mid,"model":"claude-opus-5-6","content":[{"type":"text","text":&pad}],"usage":{"input_tokens":10,"cache_read_input_tokens":200,"output_tokens":15}}})));
                body.push_str(&format!("{}\n", json!({"type":"assistant","timestamp":iso(at + 3.0),"message":{"id":&mid,"model":"claude-opus-5-6","content":[{"type":"tool_use","id":&tid,"name":"Bash","input":{"cmd":"ls"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":200,"output_tokens":20}}})));
                body.push_str(&format!("{}\n", json!({"type":"attachment","timestamp":iso(at + 4.0),"attachment":{"type":"hook_additional_context","hookEvent":"PostToolUse"}})));
                body.push_str(&format!("{}\n", json!({"type":"user","timestamp":iso(at + 5.0),"message":{"content":[{"type":"tool_result","tool_use_id":&tid,"content":"ok"}]}})));
            }
            std::fs::write(project.join(format!("{sid}.jsonl")), &body).unwrap();
            seats.insert(format!("seat-{f}"), vec![sid]);
        }
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));
        // Proportional cap: ~65 B/shape (64 MiB for ~1M live shapes); old 137 B/shape overflows and rescans cold.
        let limits = TraceCacheLimits { max_files: 64, max_bytes: 1_024 * 1024 };
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();
        let explicit = BTreeSet::new();
        let first = build(now_ts - 86_400.0, now_ts, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits);
        let (second, warm_rchar) = read_by(|| {
            build(now_ts - 86_400.0, now_ts, (&seats, &explicit), std::slice::from_ref(&home), None, &[], limits)
        });
        let oracle = build(
            now_ts - 86_400.0,
            now_ts,
            (&seats, &explicit),
            std::slice::from_ref(&home),
            None,
            &[],
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
        );
        assert_eq!(second, oracle, "compact shape cache must match uncached cold oracle byte-for-byte");
        assert_eq!(first, oracle);
        assert!(
            warm_rchar < 64 * 1024,
            "warm 24h refresh under 1 MiB budget read {warm_rchar} B (expected < 64 KiB)"
        );
    }

    /// danger: stuck: unstamped telemetry lines in seek overshoot clear prefix_end and force full cold rescans when widening /trace windows
    #[test]
    #[cfg(target_os = "linux")]
    fn unstamped_telemetry_in_seek_overshoot_preserves_prefix_end_for_window_widening() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("unstamped-prefix-end");
        let now_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
        let path = scratch.path().join("agent-sub.jsonl");
        let limits = TraceCacheLimits::default();
        *trace_shape_cache().lock().unwrap_or_else(|p| p.into_inner()) = TraceShapeCache::default();

        // Older prefix (~1.0 MiB) spanning [now - 6h, now - 2h05m] with unstamped api-request-blob,
        // data-flow-records, and summary lines interleaved right inside the 64 KiB seek overshoot.
        let mut body = String::with_capacity(3_400_000);
        let blob_line = format!("{}\n", json!({"type": "api-request-blob", "blob": "b".repeat(2_000)}));
        let flow_line = format!("{}\n", json!({"type": "data-flow-records", "records": ["r".repeat(2_000)]}));
        let summary_line = format!("{}\n", json!({"type": "summary", "summary": "checkpoint"}));
        for i in 0..20usize {
            let at = now_ts - 6.0 * HOUR + (i as f64) * 650.0;
            body.push_str(&padded_assistant_line(at, &format!("msg_old_{i:03}"), "claude-opus-5-6", 45_000));
        }
        // Place unstamped telemetry right before a small pre-window record at the boundary so the
        // 64 KiB seek overshoot is guaranteed to visit unstamped lines before an earlier timestamp.
        body.push_str(&blob_line);
        body.push_str(&flow_line);
        body.push_str(&summary_line);
        body.push_str(&padded_assistant_line(now_ts - 2.05 * HOUR, "msg_old_edge", "claude-opus-5-6", 200));
        // Recent suffix (~2.0 MiB) spanning [now - 1h50m, now - 5m].
        for i in 0..40usize {
            let at = now_ts - 1.8 * HOUR + (i as f64) * 150.0;
            body.push_str(&padded_assistant_line(at, &format!("msg_new_{i:03}"), "claude-opus-5-6", 50_000));
        }
        std::fs::write(&path, &body).unwrap();
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));

        let mut failures = Vec::new();
        let narrow = shapes(&path, now_ts - HOUR, now_ts, limits, &mut failures);
        assert!(failures.is_empty());
        assert_eq!(narrow.len(), 40);

        let pe = trace_shape_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries
            .get(&path)
            .and_then(|e| e.prefix_end);
        assert!(
            pe.is_some_and(|p| p > 0),
            "prefix_end must stay Some(>0) despite unstamped lines in seek overshoot, got {pe:?}"
        );

        let (wide, read_wide) = read_by(|| shapes(&path, now_ts - 6.0 * HOUR, now_ts, limits, &mut failures));
        assert!(failures.is_empty());
        let oracle = shapes(
            &path,
            now_ts - 6.0 * HOUR,
            now_ts,
            TraceCacheLimits { max_files: 0, max_bytes: 0 },
            &mut failures,
        );
        assert_eq!(wide.len(), oracle.len(), "extended prefix must match cold oracle count");
        assert!(
            read_wide < 1_800_000,
            "widening 1h -> 6h must extend prefix only (< 1.8 MB, not full 3 MB cold rescan), got {read_wide} B"
        );
    }
}
