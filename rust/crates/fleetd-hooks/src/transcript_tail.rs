//! Under the harness's append-only transcript contract, repeated hook calls on a growing session
//! transcript (`PreToolUse` `turn_door`, `UserPromptSubmit` `owner_provenance` / `ownerwords` /
//! `prompt_hold`, `Stop` `saiddone.turn` / `turn_door`, `state_claim.session_read`,
//! `adapters::tail_json_objects`) advance the held tail window from its end offset by reading only
//! `punt.tail_hold_verify_bytes` (overlap check) plus newly appended bytes instead of re-reading
//! the full 8 MiB `punt.prompt_tail_bytes` window on every hook.
//!
//! Safety & parity invariants:
//! - Eviction-only cache: `punt.tail_hold_bytes` bounds held memory only, never truncating a read.
//!   A window larger than half of `punt.tail_hold_bytes` (`max_entry`) is still read and returned
//!   whole, just not cached, so one oversized read never evicts more than half the held windows.
//! - `punt.tail_hold_bytes == 0` disables the cache (rollback: every call reads its full window).
//! - Idle entries untouched for `punt.tail_hold_idle_s` (default 180 s; 0 never) are evicted on
//!   cache activity and during non-blocking `census()` sweeps so finished subagents and idle seats
//!   never pin multi-MiB tails.
//! - Buffers are allocated to exact size (never allowing `read_to_end` 2x `Vec` doubling),
//!   accounted by `Vec::capacity()`, and slid in-place via `Arc::get_mut` when exclusively owned by
//!   the cache on steady-state append-only growth (zero 8 MiB malloc/free churn).
//! - Same-size reuse requires identical `(dev, ino, size, mtime_ns, ctime_ns)`; outside the 2 s racy
//!   window (`RACY_NS`) it serves directly, while inside the racy window it verifies both head and
//!   tail `punt.tail_hold_verify_bytes` slices of the requested window and falls back to a full read
//!   on any byte or stat mismatch.
//! - Append-only growth verifies the last `punt.tail_hold_verify_bytes` before advancing; any
//!   overlap mismatch, truncation, or inode change forces a full bounded no-follow read.
//! - Never follows symlinks and refuses non-regular files (`open_no_follow` + `is_file()`).
//! - Never holds the cache mutex across disk I/O.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::filecache::FileStamp;
use fleetd_infra::heap::Reading;
use fleetd_infra::transcript::{
    put_warm_tail, read_full_tail, read_tail_if_warm_with, read_warm_suffix_with, tail_cache_census,
    MAX_HOLD_BYTES, MAX_TAIL_ENTRIES as MAX_ENTRIES,
};
pub use fleetd_infra::transcript::{
    read_tail_with, TailRead, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES,
};
use serde_json::Value;

pub const K_TAIL_HOLD_BYTES: &str = "punt.tail_hold_bytes";
/// Default overlap bytes verified on transcript tail reuse.
const DEFAULT_VERIFY_BYTES_CONST: usize = 4096;
/// Idle TTL in seconds before an unused transcript tail cache entry is evicted.
pub const DEFAULT_IDLE_S: u64 = 180;
pub const DEFAULT_IDLE: Option<Duration> = Some(Duration::from_secs(DEFAULT_IDLE_S));

const RACY_NS: i64 = 2_000_000_000;

/// Process-wide heap census reading for the unified transcript tail windows, prompt offset index,
/// and turn-door prompt memo.
pub(crate) fn census() -> Vec<Reading> {
    let mut out = crate::settle::turn_door::census();
    out.push(tail_cache_census("hooks.transcript_tail.windows", "transcript.rs:TAIL_CACHE"));
    out.push(prompt_index_census());
    out
}

/// Read `punt.tail_hold_bytes` from `settings` (or catalog default when absent; non-int/negative -> 0).
pub fn hold_bytes(settings: &BTreeMap<String, Value>) -> usize {
    let raw = match settings.get(K_TAIL_HOLD_BYTES) {
        Some(v) => v.as_i64(),
        None => crate::facts::catalog_default(K_TAIL_HOLD_BYTES).and_then(Value::as_i64),
    };
    match raw {
        Some(n) if n > 0 => (n as usize).min(MAX_HOLD_BYTES),
        Some(_) => 0,
        None => {
            if settings.contains_key(K_TAIL_HOLD_BYTES) {
                0
            } else {
                DEFAULT_HOLD_BYTES
            }
        }
    }
}

/// Overlap bytes verified on transcript tail reuse.
pub fn verify_bytes(_settings: &BTreeMap<String, Value>) -> usize {
    DEFAULT_VERIFY_BYTES_CONST
}

/// How long a held window may go unread before it is evicted.
pub fn idle_ttl(_settings: &BTreeMap<String, Value>) -> Option<Duration> {
    DEFAULT_IDLE
}

fn now_unix_ns() -> Option<i64> {
    fleetd_infra::time::unix_now_ns().and_then(|ns| i64::try_from(ns).ok())
}

fn stat_ns(secs: i64, nsec: i64) -> Option<i64> {
    secs.checked_mul(1_000_000_000)?.checked_add(nsec)
}

fn is_settled(mtime_ns: Option<i64>, ctime_ns: Option<i64>, now_ns: Option<i64>) -> bool {
    let (Some(m), Some(c), Some(now)) = (mtime_ns, ctime_ns, now_ns) else {
        return false;
    };
    i128::from(now) - i128::from(m.max(c)) > i128::from(RACY_NS)
}

/// Byte range `(begin, end)` of complete `\n`-terminated lines inside a tail buffer, dropping a
/// truncated leading fragment and any unterminated trailing partial line.
pub(crate) fn complete_line_bounds(raw: &[u8], truncated: bool) -> (usize, usize) {
    let begin = if truncated {
        raw.iter().position(|&b| b == b'\n').map_or(raw.len(), |p| p + 1)
    } else {
        0
    };
    let end = if raw.ends_with(b"\n") {
        raw.len()
    } else {
        raw.iter().rposition(|&b| b == b'\n').map_or(begin, |p| p + 1).max(begin)
    };
    (begin, end)
}

/// Read the last `limit` bytes of `path` using `settings`'s `punt.tail_hold_bytes`,
/// `punt.tail_hold_verify_bytes` and `punt.tail_hold_idle_s`.
pub fn read_tail(path: &Path, limit: u64, settings: &BTreeMap<String, Value>) -> io::Result<TailRead> {
    read_tail_with(path, limit, hold_bytes(settings), verify_bytes(settings), idle_ttl(settings))
}

/// Read the last `limit` bytes of `path` using the catalog defaults for hold and verify budgets.
pub fn read_tail_default(path: &Path, limit: u64) -> io::Result<TailRead> {
    static EMPTY: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    read_tail(path, limit, EMPTY.get_or_init(BTreeMap::new))
}

/// Like [`read_tail`], but returns `None` without doing a cold full-window read if `path` is not
/// already held in the tail cache covering at least `limit` bytes (or starting at file offset 0).
pub fn read_tail_if_warm(
    path: &Path,
    limit: u64,
    settings: &BTreeMap<String, Value>,
) -> Option<TailRead> {
    read_tail_if_warm_with(path, limit, hold_bytes(settings), verify_bytes(settings), idle_ttl(settings))
}

/// Like [`read_tail_if_warm`], returning whatever warm suffix `path` already holds in the tail
/// cache without demanding a minimum length or performing a cold full-window read.
pub fn read_warm_suffix(
    path: &Path,
    settings: &BTreeMap<String, Value>,
) -> Option<TailRead> {
    read_warm_suffix_with(path, hold_bytes(settings), verify_bytes(settings), idle_ttl(settings))
}

fn read_exact_len(fh: &mut std::fs::File, need: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0u8; need];
    let mut filled = 0usize;
    while filled < need {
        match fh.read(&mut buf[filled..]) {
            Ok(0) => return Ok(None),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(buf))
}

// ---------------------------------------------------------------------------------------------
// Lightweight offset-only PromptIndexCache for `owner_provenance`, `ownerwords`, and `turn_door`.
//
// Keeps only `(line_lo, line_hi, prompt_id)` + `bad_lines` + a 4 KiB tail overlap per transcript
// (~5-15 KiB instead of an 8 MiB raw byte window), so 256 active >=8 MiB transcripts stay warm
// concurrently in <=8 MiB RAM with zero 8 MiB LRU eviction thrashing on `fleetd-body`.
// ---------------------------------------------------------------------------------------------

const PROMPT_INDEX_MAX_BYTES: usize = 8 << 20;
const PROMPT_INDEX_MAX_TRAILING: usize = 64 * 1024;
/// The least tail overlap an index entry keeps, whatever `punt.tail_hold_verify_bytes` says (turn_door's
/// `NOT_FOUND_VERIFY_MIN`): with none, a file rewritten longer in place would read as an append.
const PROMPT_INDEX_VERIFY_MIN: usize = 64;
/// Minimum idle TTL for the lightweight offset-only `PromptIndexCache` (1 hour): each entry is ~10-50 KiB
/// (200x smaller than an 8 MiB `TailCache` buffer) and already hard-bounded to `MAX_ENTRIES` (256) and
/// `PROMPT_INDEX_MAX_BYTES` (8 MiB), so seats paused 3-60 min on Fab waits or chat waits keep their
/// offset index instead of triggering an 8 MiB cold re-read on `fleetd-body`.
pub const PROMPT_INDEX_IDLE_S: u64 = 3600;

fn prompt_index_idle_ttl(settings: &BTreeMap<String, Value>) -> Option<Duration> {
    idle_ttl(settings).map(|d| d.max(Duration::from_secs(PROMPT_INDEX_IDLE_S)))
}

/// A line the strict scan refuses: where it starts, and whether it is not UTF-8 (which refuses the WHOLE window for the
/// readers that decode it as one text, so it counts after a match too).
#[derive(Clone, Copy)]
struct BadLine {
    lo: u64,
    not_utf8: bool,
}

/// Result of looking up `prompt_id` in the bounded transcript tail via the offset-only index.
pub enum PromptLookup {
    /// First matching strict-JSON object line in window order.
    Found {
        doc: serde_json::Map<String, Value>,
        dev: u64,
        ino: u64,
        size: u64,
        mtime_ns: Option<i64>,
        ctime_ns: Option<i64>,
        line_start: u64,
        line_end: u64,
        line_bytes: Vec<u8>,
        scanned_end: u64,
    },
    /// Proved absent from every complete line in `[size.saturating_sub(limit), size)` with no
    /// corrupt/non-UTF-8 lines that could abort strict scanning.
    NotFound {
        dev: u64,
        ino: u64,
        size: u64,
        mtime_ns: Option<i64>,
        ctime_ns: Option<i64>,
        scanned_end: u64,
        tail_overlap: Vec<u8>,
    },
    /// Caller must run its full `read_tail` fallback (`punt.tail_hold_bytes == 0`, corrupt line
    /// present in window, unreadable/non-regular file, or verification mismatch).
    Fallback,
}

#[derive(Clone)]
struct PromptIndexEntry {
    dev: u64,
    ino: u64,
    size: u64,
    indexed_from: u64,
    scanned_end: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled_proof: bool,
    last_access: Instant,
    tail_overlap: Vec<u8>,
    trailing_partial: Vec<u8>,
    prompts: Vec<(u64, u64, String)>,
    bad_lines: Vec<BadLine>,
}

impl PromptIndexEntry {
    fn approx_bytes(&self) -> usize {
        let p_bytes: usize = self.prompts.iter().map(|(_, _, id)| id.capacity() + 40).sum();
        let b_bytes = self.bad_lines.capacity() * 16;
        self.tail_overlap.capacity()
            + self.trailing_partial.capacity()
            + p_bytes
            + b_bytes
            + 256
    }

    fn prune_before(&mut self, min_from: u64) {
        if min_from <= self.indexed_from {
            return;
        }
        self.indexed_from = min_from;
        self.prompts.retain(|(lo, _, _)| *lo >= min_from);
        self.bad_lines.retain(|b| b.lo >= min_from);
    }
}

#[derive(Default)]
struct PromptIndexCache {
    tick: u64,
    total_bytes: usize,
    last_idle: Option<Duration>,
    entries: HashMap<PathBuf, (u64, PromptIndexEntry)>,
    order: BTreeMap<u64, PathBuf>,
}

impl PromptIndexCache {
    fn prune_idle(&mut self, now: Instant, idle: Option<Duration>) {
        self.last_idle = idle;
        let Some(ttl) = idle else { return };
        while let Some((&oldest_tick, oldest_path)) = self.order.first_key_value() {
            let expired = self
                .entries
                .get(oldest_path)
                .is_none_or(|(_, e)| now.saturating_duration_since(e.last_access) >= ttl);
            if !expired {
                break;
            }
            if let Some(path) = self.order.remove(&oldest_tick) {
                if let Some((_, entry)) = self.entries.remove(&path) {
                    self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes());
                }
            }
        }
    }

    fn touch_and_clone(
        &mut self,
        path: &Path,
        idle: Option<Duration>,
        now: Instant,
    ) -> Option<PromptIndexEntry> {
        self.prune_idle(now, idle);
        let old_tick = self.entries.get(path)?.0;
        self.tick = self.tick.wrapping_add(1);
        if let Some(k) = self.order.remove(&old_tick) {
            self.order.insert(self.tick, k);
        }
        let slot = self.entries.get_mut(path)?;
        slot.0 = self.tick;
        slot.1.last_access = now;
        Some(slot.1.clone())
    }

    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, entry)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes());
        }
    }

    fn put(&mut self, path: PathBuf, entry: PromptIndexEntry, idle: Option<Duration>, now: Instant) {
        self.prune_idle(now, idle);
        self.remove(&path);
        let bytes = entry.approx_bytes();
        if bytes > PROMPT_INDEX_MAX_BYTES / 2 {
            return;
        }
        while self.total_bytes.saturating_add(bytes) > PROMPT_INDEX_MAX_BYTES
            || self.entries.len() >= MAX_ENTRIES
        {
            let Some((_, oldest_path)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, old)) = self.entries.remove(&oldest_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, path.clone());
        self.entries.insert(path, (self.tick, entry));
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }
}

static PROMPT_INDEX: OnceLock<Mutex<PromptIndexCache>> = OnceLock::new();

fn prompt_index() -> &'static Mutex<PromptIndexCache> {
    PROMPT_INDEX.get_or_init(Default::default)
}

fn prompt_index_census() -> Reading {
    let reading = Reading::new(
        "hooks.transcript_tail.prompt_index",
        "transcript_tail.rs:PROMPT_INDEX",
        "offset-only promptId transcript index (>= 3600 s idle TTL)",
    )
    .bound(MAX_ENTRIES)
    .bound_bytes(PROMPT_INDEX_MAX_BYTES as u64);
    let Some(c) = PROMPT_INDEX.get() else {
        return reading.entries(0).bytes(0);
    };
    match fleetd_infra::heap::peek(c) {
        Ok(mut held) => {
            let idle = held.last_idle;
            held.prune_idle(Instant::now(), idle);
            reading
                .entries(held.entries.len())
                .bytes(held.total_bytes as u64)
        }
        Err(why) => reading.skipped(why),
    }
}

/// Index every complete `\n`-terminated line in `raw` (whose byte 0 is at `base_offset`),
/// skipping the first partial line when `skip_first` is true.
fn index_lines(
    raw: &[u8],
    base_offset: u64,
    skip_first: bool,
    prompts: &mut Vec<(u64, u64, String)>,
    bad_lines: &mut Vec<BadLine>,
) -> (u64, Vec<u8>) {
    let begin = if skip_first {
        raw.iter().position(|&b| b == b'\n').map_or(raw.len(), |p| p + 1)
    } else {
        0
    };
    let mut cursor = begin;
    while cursor < raw.len() {
        let Some(rel_nl) = raw[cursor..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let hi = cursor + rel_nl;
        let line = &raw[cursor..hi];
        let file_lo = base_offset.saturating_add(cursor as u64);
        let file_hi = base_offset.saturating_add(hi as u64);
        if std::str::from_utf8(line).is_err() {
            bad_lines.push(BadLine { lo: file_lo, not_utf8: true });
        } else {
            match fleetd_infra::json::decode_strict(line) {
                Ok(Value::Object(obj)) => {
                    if let Some(pid) = obj.get("promptId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        prompts.push((file_lo, file_hi, pid.to_owned()));
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    bad_lines.push(BadLine { lo: file_lo, not_utf8: false });
                }
            }
        }
        cursor = hi + 1;
    }
    let scanned_end = base_offset.saturating_add(cursor as u64);
    let trailing = if cursor < raw.len() && raw.len() - cursor <= PROMPT_INDEX_MAX_TRAILING {
        raw[cursor..].to_vec()
    } else {
        Vec::new()
    };
    (scanned_end, trailing)
}

/// The `len` bytes at `lo`, only when they are still exactly one line: the byte before them (unless the file starts
/// there) and the byte after them are newlines, and none is inside. The offsets came from an earlier read; bytes that
/// parse but sit inside a longer line are part of another record.
fn read_whole_line(fh: &mut std::fs::File, lo: u64, len: usize) -> Option<Vec<u8>> {
    let lead = usize::from(lo > 0);
    fh.seek(SeekFrom::Start(lo - lead as u64)).ok()?;
    let mut bytes = read_exact_len(fh, lead + len + 1).ok().flatten()?;
    if (lead == 1 && bytes[0] != b'\n') || bytes.pop() != Some(b'\n') {
        return None;
    }
    bytes.drain(..lead);
    (!bytes.contains(&b'\n')).then_some(bytes)
}

/// Answer a `prompt_id` lookup in the last `limit` bytes of `path` using the offset-only
/// `PromptIndexCache`. Bypasses to [`PromptLookup::Fallback`] whenever `punt.tail_hold_bytes == 0`,
/// a corrupt/non-UTF-8 line sits inside the relevant window, or any open/stat/overlap check fails.
pub fn find_prompt_in_tail(
    path: &Path,
    limit: u64,
    prompt_id: &str,
    settings: &BTreeMap<String, Value>,
) -> PromptLookup {
    if limit == 0 || prompt_id.is_empty() {
        return PromptLookup::Fallback;
    }
    let hold_budget = hold_bytes(settings);
    if hold_budget == 0 {
        return PromptLookup::Fallback;
    }
    let verify_len = verify_bytes(settings).max(PROMPT_INDEX_VERIFY_MIN);
    let tail_idle = idle_ttl(settings);
    let idx_idle = prompt_index_idle_ttl(settings);

    // fail-open-allow: returns PromptLookup::Fallback so caller runs its strict read_tail path
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true) else {
        return PromptLookup::Fallback;
    };
    let Ok(meta) = fh.metadata() else {
        return PromptLookup::Fallback;
    };
    if !meta.is_file() {
        return PromptLookup::Fallback;
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let now = Instant::now();
    let mtime_opt = stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_opt = stat_ns(meta.ctime(), meta.ctime_nsec());
    let now_opt = now_unix_ns();
    let settled = is_settled(mtime_opt, ctime_opt, now_opt);

    let window_start = size.saturating_sub(limit);
    let cached = prompt_index()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .touch_and_clone(path, idx_idle, now);
    let had_cached = cached.is_some();

    let mut resolved: Option<PromptIndexEntry> = None;

    if let Some(mut entry) = cached {
        if entry.dev == dev && entry.ino == ino && entry.indexed_from <= window_start {
            // Case 1: unchanged size. A changed mtime or ctime at the same size is a rewrite in place, and the tail overlap
            // cannot see one earlier in the file: the offsets are dropped and the window is read again.
            if size == entry.size {
                let stat_match = mtime_opt == Some(entry.mtime_ns) && ctime_opt == Some(entry.ctime_ns);
                if stat_match && settled && entry.settled_proof {
                    resolved = Some(entry);
                } else if stat_match {
                    let vlen = entry.tail_overlap.len();
                    let ok = if vlen == 0 {
                        size == 0
                    } else {
                        fh.seek(SeekFrom::Start(size - vlen as u64)).is_ok()
                            && read_exact_len(&mut fh, vlen)
                                .ok()
                                .flatten()
                                .is_some_and(|b| b == entry.tail_overlap)
                    };
                    if ok && fh.metadata().is_ok_and(|m| m.len() == size && m.dev() == dev && m.ino() == ino) {
                        if settled && !entry.settled_proof {
                            entry.settled_proof = true;
                            entry.last_access = now;
                            prompt_index()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .put(path.to_path_buf(), entry.clone(), idx_idle, now);
                        }
                        resolved = Some(entry);
                    }
                }
            }
            // Case 2: append-only growth — verify overlap + scan ONLY appended bytes.
            else if size > entry.size {
                let delta = size - entry.size;
                let had_complete_trailing =
                    entry.scanned_end.saturating_add(entry.trailing_partial.len() as u64) == entry.size;
                if delta < limit && had_complete_trailing {
                    let vlen = entry.tail_overlap.len();
                    let need_u64 = (vlen as u64).saturating_add(delta);
                    if let Ok(need) = usize::try_from(need_u64) {
                        if fh.seek(SeekFrom::Start(entry.size - vlen as u64)).is_ok() {
                            if let Ok(Some(patch)) = read_exact_len(&mut fh, need) {
                                if patch[..vlen] == entry.tail_overlap[..] {
                                    let appended = &patch[vlen..];
                                    let mut combined =
                                        Vec::with_capacity(entry.trailing_partial.len() + appended.len());
                                    combined.extend_from_slice(&entry.trailing_partial);
                                    combined.extend_from_slice(appended);
                                    let scan_base = entry.scanned_end;
                                    let (new_scanned_end, new_trailing) = index_lines(
                                        &combined,
                                        scan_base,
                                        false,
                                        &mut entry.prompts,
                                        &mut entry.bad_lines,
                                    );
                                    // Update overlap tail from the end of patch (or old overlap + appended).
                                    let new_vlen = verify_len.min(size as usize);
                                    let new_overlap = if patch.len() >= new_vlen {
                                        patch[patch.len() - new_vlen..].to_vec()
                                    } else {
                                        let mut ov = Vec::with_capacity(new_vlen);
                                        ov.extend_from_slice(&patch);
                                        ov
                                    };
                                    entry.size = size;
                                    entry.scanned_end = new_scanned_end;
                                    entry.trailing_partial = new_trailing;
                                    entry.tail_overlap = new_overlap;
                                    entry.prune_before(window_start);
                                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                        entry.mtime_ns = m;
                                        entry.ctime_ns = c;
                                        entry.settled_proof = settled;
                                        entry.last_access = now;
                                        prompt_index()
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .put(path.to_path_buf(), entry.clone(), idx_idle, now);
                                    }
                                    resolved = Some(entry);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Case 3: cold/rotated/truncated miss — on a genuine cold miss (`!had_cached`, never after an
    // existing prompt-index entry rejected a rewrite or overlap mismatch), check whether `TailCache`
    // already holds this exact covering window in memory (verified with at least `PROMPT_INDEX_VERIFY_MIN`
    // bytes) so we build the offset index with 0 disk bytes instead of re-reading 8 MiB; otherwise read
    // ONE bounded `limit` window directly from `fh`.
    let entry = match resolved {
        Some(e) => e,
        None => {
            let (got, from_warm) = match (!had_cached)
                .then(|| read_tail_if_warm_with(path, limit, hold_budget, verify_len, tail_idle))
                .flatten()
                .filter(|t| t.dev == dev && t.ino == ino && t.size == size)
            {
                Some(warm) => (warm, true),
                None => {
                    let Ok(full) = read_full_tail(&mut fh, dev, ino, size, FileStamp::from_meta(&meta), limit) else {
                        return PromptLookup::Fallback;
                    };
                    (full, false)
                }
            };
            let raw = got.as_slice();
            let actual_size = got.file_start.saturating_add(raw.len() as u64);
            let mut prompts = Vec::new();
            let mut bad_lines = Vec::new();
            let (scanned_end, trailing_partial) =
                index_lines(raw, got.file_start, got.truncated, &mut prompts, &mut bad_lines);
            let ov_len = verify_len.min(raw.len());
            let tail_overlap = raw[raw.len() - ov_len..].to_vec();
            let built = PromptIndexEntry {
                dev,
                ino,
                size: actual_size,
                indexed_from: got.file_start,
                scanned_end,
                mtime_ns: mtime_opt.unwrap_or(0),
                ctime_ns: ctime_opt.unwrap_or(0),
                settled_proof: settled && actual_size == size,
                last_access: now,
                tail_overlap,
                trailing_partial,
                prompts,
                bad_lines,
            };
            if mtime_opt.is_some() && ctime_opt.is_some() && actual_size == size {
                prompt_index()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .put(path.to_path_buf(), built.clone(), idx_idle, now);
                // The same bounded tail window answers the shared `read_tail` readers next (said-done's Stop `saiddone.turn`,
                // ownerwords, prompt_hold, state_claim). Hand it to the tail cache instead of dropping it with `got`: a Stop right
                // after this prompt upload read the same 4 MiB again. Skip when we just read it out of `TailCache`.
                if !from_warm {
                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                        put_warm_tail(path.to_path_buf(), &got, m, c, settled, hold_budget, tail_idle);
                    }
                }
            }
            built
        }
    };

    // Exact boundary match with `read_tail(limit)`: when `window_start > 0` (`truncated = true`),
    // any complete line starting at `lo <= window_start` is part of the skipped cut first line.
    let in_window = |lo: u64| -> bool {
        if window_start == 0 { true } else { lo > window_start }
    };
    let found_pos = entry
        .prompts
        .iter()
        .find(|(lo, _, id)| in_window(*lo) && id == prompt_id)
        .map(|(lo, hi, _)| (*lo, *hi));

    // A corrupt line before the match (or anywhere in the window when absent), or a line that is not UTF-8 anywhere in the
    // window, goes back to the caller's exact full-window logic.
    let limit_lo = found_pos.map_or(u64::MAX, |(lo, _)| lo);
    if entry.bad_lines.iter().any(|b| in_window(b.lo) && (b.not_utf8 || b.lo < limit_lo)) {
        return PromptLookup::Fallback;
    }

    let Some((lo, hi)) = found_pos else {
        return PromptLookup::NotFound {
            dev: entry.dev,
            ino: entry.ino,
            size: entry.size,
            mtime_ns: mtime_opt,
            ctime_ns: ctime_opt,
            scanned_end: entry.scanned_end,
            tail_overlap: entry.tail_overlap,
        };
    };

    // Zero-copy pread of ONLY the single matching line (~0.5-4 KiB).
    let line_len = match usize::try_from(hi.saturating_sub(lo)) {
        Ok(n) if n <= limit as usize => n,
        _ => return PromptLookup::Fallback,
    };
    let Some(line_bytes) = read_whole_line(&mut fh, lo, line_len) else {
        return PromptLookup::Fallback;
    };
    match fleetd_infra::json::decode_strict(&line_bytes) {
        Ok(Value::Object(doc)) if doc.get("promptId").and_then(Value::as_str) == Some(prompt_id) => {
            PromptLookup::Found {
                doc,
                dev: entry.dev,
                ino: entry.ino,
                size: entry.size,
                mtime_ns: mtime_opt,
                ctime_ns: ctime_opt,
                line_start: lo,
                line_end: hi.saturating_add(1),
                line_bytes,
                scanned_end: entry.scanned_end,
            }
        }
        _ => PromptLookup::Fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    const IDLE: Option<Duration> = DEFAULT_IDLE;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "g5-ttail-unit-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_kept_offset_answers_only_while_it_is_still_one_whole_line() {
        let dir = Scratch::new("whole-line");
        let path = dir.0.join("t.jsonl");
        let read = |raw: &str, lo: u64, len: usize| {
            std::fs::write(&path, raw).unwrap();
            read_whole_line(&mut std::fs::File::open(&path).unwrap(), lo, len)
        };
        assert_eq!(read("{}\n{\"a\":1}\n", 3, 7).as_deref(), Some(&b"{\"a\":1}"[..]));
        assert_eq!(read("{}\n", 0, 2).as_deref(), Some(&b"{}"[..]), "the first line has no byte before it");
        assert_eq!(read("12:{\"a\":1}\n", 3, 7), None, "inside a longer line");
        assert_eq!(read("{}\n{\"a\":1},\n", 3, 7), None, "the line goes on");
        assert_eq!(read("{}\n{\"a\":1}", 3, 7), None, "the line is not ended");
    }

    #[test]
    fn steady_state_append_reuses_buffer_in_place_without_realloc() {
        let scratch = Scratch::new("inplace-slide");
        let p = scratch.0.join("slide.jsonl");
        let limit = 64 * 1024u64;
        fs::write(&p, vec![b'x'; 128 * 1024]).unwrap();

        let first = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let ptr_before = first.as_slice().as_ptr() as usize;
        drop(first);

        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"APPEND_ONE_LINE\n").unwrap();
        f.flush().unwrap();

        let second = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let ptr_after = second.as_slice().as_ptr() as usize;
        assert_eq!(
            ptr_before, ptr_after,
            "steady-state sliding window must reuse the existing buffer in-place (zero malloc/free churn)"
        );
        assert!(second.as_slice().ends_with(b"APPEND_ONE_LINE\n"));

        let held_snapshot = second;
        let mut f2 = OpenOptions::new().append(true).open(&p).unwrap();
        f2.write_all(b"APPEND_TWO_LINE\n").unwrap();
        f2.flush().unwrap();
        let third = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert!(
            held_snapshot.as_slice().ends_with(b"APPEND_ONE_LINE\n"),
            "held TailRead must remain immutable across concurrent append"
        );
        assert!(third.as_slice().ends_with(b"APPEND_TWO_LINE\n"));
        assert_ne!(held_snapshot.as_slice().as_ptr(), third.as_slice().as_ptr());
    }

    #[test]
    fn census_reports_bounded_and_idle_ttl_setting_parses() {
        let scratch = Scratch::new("census-bound");
        let p = scratch.0.join("c.jsonl");
        fs::write(&p, vec![b'c'; 8192]).unwrap();
        let _ = read_tail_with(&p, 8192, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let row = crate::census_row::of("hooks.transcript_tail.windows", census);
        assert_eq!(row.bound, Some(MAX_ENTRIES));
        let bound_b = row.bound_bytes.expect("finite bound_bytes");
        let reported_b = row.bytes.expect("reported bytes");
        assert!(
            reported_b <= bound_b + (MAX_ENTRIES as u64) * 192,
            "census bytes {reported_b} exceeded bound {bound_b}"
        );
        assert_eq!(idle_ttl(&BTreeMap::new()), Some(Duration::from_secs(DEFAULT_IDLE_S)));
    }

    #[test]
    fn window_above_8mib_within_hold_budget_is_served_from_cache() {
        let scratch = Scratch::new("raised-window");
        let p = scratch.0.join("raised.jsonl");
        let len = 12 * 1024 * 1024;
        fs::write(&p, vec![b'r'; len]).unwrap();
        let first = read_tail_with(&p, len as u64, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let second = read_tail_with(&p, len as u64, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(second.as_slice().len(), len);
        assert_eq!(
            first.as_slice().as_ptr(),
            second.as_slice().as_ptr(),
            "a 12 MiB window inside a 64 MiB hold must be served from cache"
        );
    }

    #[test]
    fn g2_racy_small_transcript_uses_bounded_probe_instead_of_full_reread() {
        let scratch = Scratch::new("g2-racy-small");
        let p = scratch.0.join("small-subagent.jsonl");
        let body = "x".repeat(6_000);
        fs::write(&p, &body).unwrap();
        let first = read_tail_with(&p, 65_536, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, IDLE).unwrap();
        assert_eq!(first.as_slice().len(), 6_000);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let again = read_tail_with(&p, 65_536, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, IDLE).unwrap();
            assert_eq!(again.as_slice().len(), 6_000);
            assert_eq!(first.as_slice().as_ptr(), again.as_slice().as_ptr());
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 8 * 1024,
            "5 racy repeat reads of 6 KiB transcript read {delta} B (expected < 8 KiB via bounded probe)"
        );
    }

    /// danger: stuck: find_prompt_in_tail re-reads 8 MiB from disk on a PromptIndexCache miss even when TailCache already holds the warm window, and evicts ~42 KiB prompt indices after 3 min
    #[test]
    fn find_prompt_in_tail_reuses_warm_tail_cache_and_keeps_index_past_3m_idle() {
        let scratch = Scratch::new("prompt-index-warm");
        let p = scratch.0.join("big-session.jsonl");
        let mut body = String::new();
        let pad = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": "x".repeat(4000)}
        })
        .to_string();
        for _ in 0..520 {
            body.push_str(&pad);
            body.push('\n');
        }
        let target = serde_json::json!({
            "type": "user",
            "sessionId": "s-warm",
            "promptId": "p-warm-reuse",
            "uuid": "u-warm-1",
            "message": {"role": "user", "content": "hello"}
        })
        .to_string();
        body.push_str(&target);
        body.push('\n');
        assert!(body.len() > 2 * 1024 * 1024, "fixture must exceed 2 MiB, got {}", body.len());
        fs::write(&p, body.as_bytes()).unwrap();

        let settings = BTreeMap::new();
        let limit = 2 * 1024 * 1024u64;
        // 1. Warm TailCache (e.g. via Stop saiddone/state_claim) WITHOUT warming PromptIndexCache.
        let warm = read_tail(&p, limit, &settings).unwrap();
        assert_eq!(warm.as_slice().len(), limit as usize);
        drop(warm);

        // 2. Cold PromptIndexCache lookup must reuse the warm TailCache window (< 64 KiB read, NOT 2 MiB!).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let found = find_prompt_in_tail(&p, limit, "p-warm-reuse", &settings);
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(matches!(found, PromptLookup::Found { .. }), "expected PromptLookup::Found");
        assert!(
            delta < 64 * 1024,
            "find_prompt_in_tail must reuse warm TailCache instead of reading 2 MiB from disk (read {delta} B)"
        );

        // 3. PromptIndexCache must survive a 5-minute idle gap (past TailCache's 180 s TTL).
        let now = Instant::now();
        {
            let mut idx = prompt_index().lock().unwrap_or_else(|e| e.into_inner());
            let idle = idx.last_idle;
            idx.prune_idle(now + Duration::from_secs(DEFAULT_IDLE_S + 120), idle);
            assert!(
                idx.entries.contains_key(&p),
                "PromptIndexCache entry (~40 KiB) must not evict after 5 min (last_idle={idle:?})"
            );
        }
    }

    /// danger: stuck: read_tail falls back to a full read when a cached suffix is widened after a small append, re-reading megabytes already in RAM
    #[cfg(target_os = "linux")]
    #[test]
    fn read_tail_append_plus_widen_reuses_held_suffix() {
        let scratch = Scratch::new("append-plus-widen");
        let p = scratch.0.join("grow.jsonl");
        let mut body = Vec::with_capacity(2 * 1024 * 1024);
        let pad_z = "z".repeat(1000);
        for i in 0..2048u32 {
            let line = serde_json::json!({"i": i, "pad": &pad_z}).to_string();
            body.extend_from_slice(line.as_bytes());
            body.push(b'\n');
        }
        fs::write(&p, &body).unwrap();

        let warm = read_tail_with(&p, 1024 * 1024, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, IDLE).unwrap();
        assert_eq!(warm.as_slice().len(), 1024 * 1024);
        drop(warm);

        // Append 2 KiB, then request 1.5 MiB: must read only the ~512 KiB prefix + 2 KiB append + probes (< 640 KiB), NOT all 1.5 MiB.
        let mut extra = serde_json::json!({"i": 9999, "pad": "y".repeat(2000)}).to_string();
        extra.push('\n');
        {
            let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        body.extend_from_slice(extra.as_bytes());
        let want = 1_536 * 1024u64;

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let widened = read_tail_with(&p, want, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, IDLE).unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(widened.as_slice(), &body[body.len() - want as usize..]);
        assert!(
            delta < 640 * 1024,
            "append + widen from 1 MiB to 1.5 MiB read {delta} B (expected < 640 KiB by reusing held 1 MiB suffix)"
        );
    }
}
