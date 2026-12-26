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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::heap::Reading;
use serde_json::Value;

pub const K_TAIL_HOLD_BYTES: &str = "punt.tail_hold_bytes";
pub const K_TAIL_HOLD_VERIFY_BYTES: &str = "punt.tail_hold_verify_bytes";
pub const K_TAIL_HOLD_IDLE_S: &str = "punt.tail_hold_idle_s";

/// Catalog default for `punt.tail_hold_bytes` (64 MiB: 8 full 8 MiB windows; the seats past them keep their last 256 KiB).
pub const DEFAULT_HOLD_BYTES: usize = 64 * 1024 * 1024;
/// Hard ceiling on cache budget so heap census always carries a finite upper bound.
const MAX_HOLD_BYTES: usize = 512 * 1024 * 1024;
/// Catalog default for `punt.tail_hold_verify_bytes` (4 KiB overlap check).
pub const DEFAULT_VERIFY_BYTES: usize = 4096;
/// Catalog max for `punt.tail_hold_verify_bytes` (1 MiB).
const MAX_VERIFY_BYTES: usize = 1024 * 1024;
/// Secondary entry count bound alongside the byte budget.
const MAX_ENTRIES: usize = 256;
/// Catalog default for `punt.tail_hold_idle_s` (3 min): finished subagents and idle seats evict soon, while active
/// seats firing hooks every few seconds stay hot.
pub const DEFAULT_IDLE_S: u64 = 180;
/// [`DEFAULT_IDLE_S`] as the TTL [`read_tail_with`] takes.
pub const DEFAULT_IDLE: Option<Duration> = Some(Duration::from_secs(DEFAULT_IDLE_S));
/// Catalog max for `punt.tail_hold_idle_s` (1 day).
const MAX_IDLE_S: u64 = 86_400;
const RACY_NS: i64 = 2_000_000_000;

/// One bounded transcript tail read.
#[derive(Clone, Debug)]
pub struct TailRead {
    bytes: Arc<Vec<u8>>,
    slice_start: usize,
    /// Byte offset in the file where `as_slice()[0]` begins.
    pub file_start: u64,
    /// True when the file was longer than the requested tail window (`file_start > 0`).
    pub truncated: bool,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
}

impl TailRead {
    /// The requested tail bytes (`&self.bytes[self.slice_start..]`).
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.slice_start..]
    }
}

#[derive(Clone)]
struct Entry {
    dev: u64,
    ino: u64,
    size: u64,
    file_start: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled_proof: bool,
    last_access: Instant,
    bytes: Arc<Vec<u8>>,
}

impl Entry {
    fn heap_bytes(&self) -> usize {
        self.bytes.capacity()
    }
}

/// Per-entry ceiling: half the hold budget. One oversized read can evict at most half the held
/// windows, and any window the operator sized `punt.prompt_tail_bytes` to is cached as long as
/// `punt.tail_hold_bytes` holds two of them (the default holds 8 shipped windows).
fn max_entry(budget: usize) -> usize {
    budget / 2
}

#[derive(Default)]
struct TailCache {
    tick: u64,
    total_bytes: usize,
    last_budget: usize,
    /// The `punt.tail_hold_idle_s` the last read carried (`None`: no idle eviction), so the census
    /// sweep prunes by the configured TTL without settings of its own.
    last_idle: Option<Duration>,
    entries: HashMap<PathBuf, (u64, Entry)>,
    order: BTreeMap<u64, PathBuf>,
}

/// Suffix size retained when trimming oversized multi-MiB entries under `punt.tail_hold_bytes`
/// pressure before evicting active seats to 0 bytes (29 seats x 256 KiB = 7.4 MiB << 64 MiB cap).
const TRIM_SUFFIX_BYTES: usize = 256 << 10;

impl TailCache {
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
                    self.total_bytes = self.total_bytes.saturating_sub(entry.heap_bytes());
                }
            }
        }
    }

    fn touch_and_clone(
        &mut self,
        path: &Path,
        budget: usize,
        idle: Option<Duration>,
        now: Instant,
    ) -> Option<Entry> {
        self.prune_idle(now, idle);
        self.last_budget = budget;
        if self.total_bytes > budget || self.entries.len() > MAX_ENTRIES {
            self.evict_to(budget);
        }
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
            self.total_bytes = self.total_bytes.saturating_sub(entry.heap_bytes());
        }
    }

    /// Shrink oldest oversized entries (`> TRIM_SUFFIX_BYTES`) down to their trailing 256 KiB
    /// suffix before evicting whole seats to 0 bytes, keeping 29+ active seats warm inside the
    /// `punt.tail_hold_bytes` cap while preserving full 8 MiB windows when headroom exists.
    fn trim_oversized_to(&mut self, target_bytes: usize) {
        if target_bytes == 0 || self.total_bytes <= target_bytes {
            return;
        }
        for path in self.order.values() {
            if self.total_bytes <= target_bytes {
                break;
            }
            let Some((_, entry)) = self.entries.get_mut(path) else {
                continue;
            };
            let old_cap = entry.heap_bytes();
            if old_cap <= TRIM_SUFFIX_BYTES {
                continue;
            }
            let keep = TRIM_SUFFIX_BYTES.min(entry.bytes.len());
            let cut = entry.bytes.len() - keep;
            let mut trimmed = Vec::with_capacity(keep);
            trimmed.extend_from_slice(&entry.bytes[cut..]);
            let new_cap = trimmed.capacity();
            entry.bytes = Arc::new(trimmed);
            entry.file_start = entry.file_start.saturating_add(cut as u64);
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_cap)
                .saturating_add(new_cap);
        }
    }

    fn evict_to(&mut self, budget: usize) {
        self.trim_oversized_to(budget);
        while self.total_bytes > budget || self.entries.len() > MAX_ENTRIES {
            let Some((_, oldest_path)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, entry)) = self.entries.remove(&oldest_path) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.heap_bytes());
            }
        }
    }

    fn put(&mut self, path: PathBuf, entry: Entry, budget: usize, idle: Option<Duration>, now: Instant) {
        self.prune_idle(now, idle);
        self.last_budget = budget;
        self.remove(&path);
        let cap = entry.heap_bytes();
        if budget == 0 || cap > max_entry(budget) {
            self.evict_to(budget);
            return;
        }
        if self.total_bytes.saturating_add(cap) > budget {
            self.trim_oversized_to(budget.saturating_sub(cap));
        }
        while self.total_bytes.saturating_add(cap) > budget || self.entries.len() >= MAX_ENTRIES {
            let Some((_, oldest_path)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, old)) = self.entries.remove(&oldest_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.heap_bytes());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, path.clone());
        self.entries.insert(path, (self.tick, entry));
        self.total_bytes = self.total_bytes.saturating_add(cap);
    }

    #[allow(clippy::too_many_arguments)]
    fn slide_in_place(
        &mut self,
        path: &Path,
        drop_front: usize,
        kept_len: usize,
        appended: &[u8],
        size: u64,
        mtime_ns: i64,
        ctime_ns: i64,
        settled_proof: bool,
        budget: usize,
        idle: Option<Duration>,
        now: Instant,
    ) -> Arc<Vec<u8>> {
        self.last_budget = budget;
        let old_tick = self.entries.get(path).expect("verified present").0;
        self.tick = self.tick.wrapping_add(1);
        if let Some(k) = self.order.remove(&old_tick) {
            self.order.insert(self.tick, k);
        }
        let slot = self.entries.get_mut(path).expect("verified present");
        slot.0 = self.tick;
        let old_cap = slot.1.heap_bytes();
        let buf = Arc::get_mut(&mut slot.1.bytes).expect("exclusive cache buffer");
        if drop_front > 0 {
            if kept_len > 0 {
                buf.copy_within(drop_front.., 0);
            }
            buf.truncate(kept_len);
        }
        buf.extend_from_slice(appended);
        let new_cap = buf.capacity();
        if new_cap != old_cap {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_cap)
                .saturating_add(new_cap);
        }
        slot.1.size = size;
        slot.1.file_start = size - buf.len() as u64;
        slot.1.mtime_ns = mtime_ns;
        slot.1.ctime_ns = ctime_ns;
        slot.1.settled_proof = settled_proof;
        slot.1.last_access = now;
        let out = Arc::clone(&slot.1.bytes);
        self.prune_idle(now, idle);
        if self.total_bytes > budget || self.entries.len() > MAX_ENTRIES {
            self.evict_to(budget);
        }
        out
    }
}

static CACHE: OnceLock<Mutex<TailCache>> = OnceLock::new();

fn cache() -> &'static Mutex<TailCache> {
    CACHE.get_or_init(Default::default)
}

/// Process-wide heap census reading for the held transcript tail windows, prompt offset index,
/// and turn-door prompt memo.
pub(crate) fn census() -> Vec<Reading> {
    let mut out = crate::settle::turn_door::census();
    if let Some(c) = CACHE.get() {
        let reading = Reading::new(
            "hooks.transcript_tail.windows",
            "transcript_tail.rs:CACHE",
            "punt.tail_hold_bytes LRU transcript tails (punt.tail_hold_idle_s idle TTL)",
        )
        .bound(MAX_ENTRIES)
        .bound_bytes(MAX_HOLD_BYTES as u64);
        let reading = match fleetd_infra::heap::peek(c) {
            Ok(mut held) => {
                let idle = held.last_idle;
                held.prune_idle(Instant::now(), idle);
                let bound = if held.last_budget > 0 {
                    held.last_budget.min(MAX_HOLD_BYTES) as u64
                } else {
                    DEFAULT_HOLD_BYTES as u64
                };
                let meta_overhead = held.entries.len() * 192;
                reading
                    .bound(MAX_ENTRIES)
                    .bound_bytes(bound)
                    .entries(held.entries.len())
                    .bytes(held.total_bytes.saturating_add(meta_overhead) as u64)
            }
            Err(why) => reading.skipped(why),
        };
        out.push(reading);
    }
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

/// Read `punt.tail_hold_verify_bytes` from `settings` (or catalog default when absent).
pub fn verify_bytes(settings: &BTreeMap<String, Value>) -> usize {
    let raw = match settings.get(K_TAIL_HOLD_VERIFY_BYTES) {
        Some(v) => v.as_i64(),
        None => crate::facts::catalog_default(K_TAIL_HOLD_VERIFY_BYTES).and_then(Value::as_i64),
    };
    match raw {
        Some(n) if n >= 0 => (n as usize).min(MAX_VERIFY_BYTES),
        Some(_) => 0,
        None => DEFAULT_VERIFY_BYTES,
    }
}

/// Read `punt.tail_hold_idle_s` from `settings` (or catalog default when absent): how long a held
/// window may go unread before it is evicted. `None` (0 or negative) never evicts for idleness.
pub fn idle_ttl(settings: &BTreeMap<String, Value>) -> Option<Duration> {
    let raw = match settings.get(K_TAIL_HOLD_IDLE_S) {
        Some(v) => v.as_i64(),
        None => crate::facts::catalog_default(K_TAIL_HOLD_IDLE_S).and_then(Value::as_i64),
    };
    match raw {
        Some(n) if n > 0 => Some(Duration::from_secs((n as u64).min(MAX_IDLE_S))),
        Some(_) => None,
        None => DEFAULT_IDLE,
    }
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
/// Used by streaming callers (e.g. `powercompact::condense` withdrawal scans) to reuse an
/// already-warm tail window with zero redundant multi-MiB reads while keeping cold scans streaming.
pub fn read_tail_if_warm(
    path: &Path,
    limit: u64,
    settings: &BTreeMap<String, Value>,
) -> Option<TailRead> {
    read_tail_if_warm_with(path, limit, hold_bytes(settings), verify_bytes(settings), idle_ttl(settings))
}

fn read_tail_if_warm_with(
    path: &Path,
    limit: u64,
    budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> Option<TailRead> {
    if budget == 0 || limit == 0 {
        return None;
    }
    let want_len = usize::try_from(limit).ok()?;
    let covers = CACHE.get().is_some_and(|c| {
        c.lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(path)
            .is_some_and(|(_, e)| e.file_start == 0 || e.bytes.len() >= want_len)
    });
    if !covers {
        return None;
    }
    read_tail_with(path, limit, budget, verify_len, idle).ok()
}

/// Like [`read_tail_if_warm`], returning whatever warm suffix `path` already holds in the tail
/// cache without demanding a minimum length or performing a cold full-window read. Wide-window
/// streaming callers (such as a 16 MiB PreCompact withdrawal scan when an 8 MiB tail is already
/// warm) can stream only the uncovered prefix `[window_start .. tail.file_start)` and scan the
/// warm suffix from memory.
pub fn read_warm_suffix(
    path: &Path,
    settings: &BTreeMap<String, Value>,
) -> Option<TailRead> {
    let budget = hold_bytes(settings);
    if budget == 0 {
        return None;
    }
    let held_len = CACHE.get().and_then(|c| {
        c.lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(path)
            .map(|(_, e)| e.bytes.len() as u64)
    })?;
    if held_len == 0 {
        return None;
    }
    read_tail(path, held_len, settings).ok()
}

/// Read the last `limit` bytes of `path` with explicit `hold_budget`, `verify_len` and `idle` TTL
/// (`None`: no idle eviction).
pub fn read_tail_with(
    path: &Path,
    limit: u64,
    hold_budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> io::Result<TailRead> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    let meta = fh.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    let dev = meta.dev();
    let ino = meta.ino();
    let size = meta.len();
    if fleetd_infra::transcript::is_packed(path) {
        if limit == 0 {
            return Ok(TailRead {
                bytes: Arc::new(Vec::new()),
                slice_start: 0,
                file_start: size,
                truncated: size > 0,
                dev,
                ino,
                size,
            });
        }
        let (bytes, truncated) = fleetd_infra::transcript::tail(path, limit)?;
        return Ok(TailRead {
            bytes: Arc::new(bytes),
            slice_start: 0,
            file_start: if truncated { 1 } else { 0 },
            truncated,
            dev,
            ino,
            size,
        });
    }
    let want_len_u64 = size.min(limit);
    let want_len = usize::try_from(want_len_u64).unwrap_or(usize::MAX);
    if want_len == 0 {
        return Ok(TailRead {
            bytes: Arc::new(Vec::new()),
            slice_start: 0,
            file_start: size,
            truncated: size > 0,
            dev,
            ino,
            size,
        });
    }

    let mtime_opt = stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_opt = stat_ns(meta.ctime(), meta.ctime_nsec());
    let now_opt = now_unix_ns();
    let settled = is_settled(mtime_opt, ctime_opt, now_opt);

    // Rollback arm: hold_budget == 0 disables the cache completely and reads the full window.
    if hold_budget == 0 {
        if let Some(c) = CACHE.get() {
            c.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        }
        return read_full(&mut fh, dev, ino, size, limit);
    }

    let now = Instant::now();
    let cached = cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .touch_and_clone(path, hold_budget, idle, now);

    if let Some(entry) = cached {
        if entry.dev == dev && entry.ino == ino {
            // Case 1: same size, stat matches, and proof was taken outside the racy window.
            if size == entry.size
                && entry.bytes.len() >= want_len
                && entry.settled_proof
                && mtime_opt == Some(entry.mtime_ns)
                && ctime_opt == Some(entry.ctime_ns)
            {
                let slice_start = entry.bytes.len() - want_len;
                let file_start = size - want_len_u64;
                return Ok(TailRead {
                    bytes: entry.bytes,
                    slice_start,
                    file_start,
                    truncated: file_start > 0,
                    dev,
                    ino,
                    size,
                });
            }

            // Case 1b: same size and identical (mtime, ctime) inside the racy window (or before a
            // settled proof was recorded) — verify a bounded head+tail probe (up to 256 B each,
            // capped by `verify_len` and `want_len / 2`) so both small subagent transcripts and
            // multi-MiB tails stay warm without re-reading the window on every Stop / PreToolUse.
            if size == entry.size
                && entry.bytes.len() >= want_len
                && mtime_opt == Some(entry.mtime_ns)
                && ctime_opt == Some(entry.ctime_ns)
                && verify_len > 0
                && want_len > 128
            {
                let slice_start = entry.bytes.len() - want_len;
                let file_start = size - want_len_u64;
                let vlen = verify_len.min(256).min(want_len / 2);
                let vlen_u64 = vlen as u64;
                let head_ok = fh.seek(SeekFrom::Start(file_start)).is_ok()
                    && read_exact_len(&mut fh, vlen).ok().flatten().is_some_and(|buf| {
                        buf.as_slice() == &entry.bytes[slice_start..slice_start + vlen]
                    });
                let tail_ok = head_ok
                    && fh.seek(SeekFrom::Start(size - vlen_u64)).is_ok()
                    && read_exact_len(&mut fh, vlen).ok().flatten().is_some_and(|buf| {
                        buf.as_slice() == &entry.bytes[entry.bytes.len() - vlen..]
                    });
                let still_same = tail_ok
                    && fh.metadata().is_ok_and(|m| m.len() == size && m.dev() == dev && m.ino() == ino);
                if still_same {
                    if settled && !entry.settled_proof {
                        if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                            let mut promoted = entry.clone();
                            promoted.mtime_ns = m;
                            promoted.ctime_ns = c;
                            promoted.settled_proof = true;
                            promoted.last_access = now;
                            cache()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .put(path.to_path_buf(), promoted, hold_budget, idle, now);
                        }
                    }
                    return Ok(TailRead {
                        bytes: entry.bytes,
                        slice_start,
                        file_start,
                        truncated: file_start > 0,
                        dev,
                        ino,
                        size,
                    });
                }
            }

            // Case 1c: same size and identical (mtime, ctime), requesting a wider window than
            // currently held (e.g. 2 MiB prompt tail or 8 MiB warm tail widened to 8 MiB + 1 for
            // PreCompact) — read only the missing prefix `[new_file_start .. entry.file_start)`
            // plus an overlap probe, verify the held suffix, and prepend without re-reading it.
            if size == entry.size
                && !entry.bytes.is_empty()
                && entry.bytes.len() < want_len
                && entry.file_start == size.saturating_sub(entry.bytes.len() as u64)
                && mtime_opt == Some(entry.mtime_ns)
                && ctime_opt == Some(entry.ctime_ns)
                && (entry.settled_proof || (verify_len > 0 && entry.bytes.len() > 128))
            {
                let new_file_start = size - want_len_u64;
                if entry.file_start > new_file_start {
                    let prefix_len = want_len - entry.bytes.len();
                    let vlen = verify_len.min(256).min(entry.bytes.len());
                    if let Some(read_len) = prefix_len.checked_add(vlen) {
                        let prefix_ok = if fh.seek(SeekFrom::Start(new_file_start)).is_ok() {
                            read_exact_len(&mut fh, read_len)
                                .ok()
                                .flatten()
                                .filter(|buf| buf[prefix_len..] == entry.bytes[..vlen])
                                .and_then(|buf| {
                                    let tail_ok = entry.settled_proof
                                        || (fh.seek(SeekFrom::Start(size - vlen as u64)).is_ok()
                                            && read_exact_len(&mut fh, vlen)
                                                .ok()
                                                .flatten()
                                                .is_some_and(|t| {
                                                    t.as_slice()
                                                        == &entry.bytes[entry.bytes.len() - vlen..]
                                                }));
                                    let still_same = tail_ok
                                        && fh.metadata().is_ok_and(|m| {
                                            m.len() == size
                                                && m.dev() == dev
                                                && m.ino() == ino
                                                && stat_ns(m.mtime(), m.mtime_nsec()) == mtime_opt
                                                && stat_ns(m.ctime(), m.ctime_nsec()) == ctime_opt
                                        });
                                    still_same.then_some(buf)
                                })
                        } else {
                            None
                        };
                        if let Some(prefix_and_overlap) = prefix_ok {
                            let mut merged = Vec::with_capacity(want_len);
                            merged.extend_from_slice(&prefix_and_overlap[..prefix_len]);
                            merged.extend_from_slice(&entry.bytes);
                            if merged.capacity() > merged.len() {
                                merged.shrink_to_fit();
                            }
                            let merged = Arc::new(merged);
                            let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
                            if merged.capacity() <= max_entry(hold_budget) {
                                if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                    guard.put(
                                        path.to_path_buf(),
                                        Entry {
                                            dev,
                                            ino,
                                            size,
                                            file_start: new_file_start,
                                            mtime_ns: m,
                                            ctime_ns: c,
                                            settled_proof: entry.settled_proof || settled,
                                            last_access: now,
                                            bytes: Arc::clone(&merged),
                                        },
                                        hold_budget,
                                        idle,
                                        now,
                                    );
                                } else {
                                    guard.remove(path);
                                    guard.evict_to(hold_budget);
                                }
                            } else {
                                guard.remove(path);
                                guard.evict_to(hold_budget);
                            }
                            return Ok(TailRead {
                                bytes: merged,
                                slice_start: 0,
                                file_start: new_file_start,
                                truncated: new_file_start > 0,
                                dev,
                                ino,
                                size,
                            });
                        }
                    }
                }
            }

            // Case 2: append-only growth — read only verify_len overlap + newly appended bytes.
            if size > entry.size {
                let delta = size - entry.size;
                let new_window_start = size.saturating_sub(limit);
                if delta < limit && entry.file_start <= new_window_start {
                    let vlen = (verify_len as u64).min(entry.bytes.len() as u64);
                    let need_u64 = vlen.saturating_add(delta);
                    if let Ok(need) = usize::try_from(need_u64) {
                        if fh.seek(SeekFrom::Start(entry.size - vlen)).is_ok() {
                            if let Ok(Some(patch)) = read_exact_len(&mut fh, need) {
                                let vlen_us = vlen as usize;
                                let old_tail = &entry.bytes[entry.bytes.len() - vlen_us..];
                                if &patch[..vlen_us] == old_tail {
                                    // Preserve wider cached windows (e.g. 8 MiB) when a narrower
                                    // reader (e.g. 4 MiB) advances the same transcript; never clamp
                                    // the returned bytes by `hold_budget` (cache is eviction-only —
                                    // `put` drops the entry if `merged.capacity() > max_entry`).
                                    let keep_cap = (entry.bytes.len() as u64).max(limit);
                                    let combined = (entry.bytes.len() as u64).saturating_add(delta);
                                    let drop_front =
                                        combined.saturating_sub(keep_cap) as usize;
                                    let kept_len = entry.bytes.len() - drop_front;
                                    let appended = &patch[vlen_us..];
                                    let new_len = kept_len + appended.len();
                                    let max_entry = max_entry(hold_budget);

                                    // Fast path: when no external TailRead holds this Arc and the
                                    // sliding window fits inside the existing exact-sized buffer
                                    // (steady-state 8 MiB windows), slide in-place to eliminate
                                    // 8 MiB malloc/free churn on every hook append.
                                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                        if new_len <= max_entry
                                            && entry.bytes.capacity() <= max_entry
                                            && new_len <= entry.bytes.capacity()
                                        {
                                            let mut guard = cache()
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            let can_reuse = guard.entries.get(path).is_some_and(
                                                |(_, slot)| {
                                                    slot.size == entry.size
                                                        && Arc::ptr_eq(&slot.bytes, &entry.bytes)
                                                },
                                            ) && Arc::strong_count(&entry.bytes) == 2;
                                            if can_reuse {
                                                drop(entry);
                                                let merged = guard.slide_in_place(
                                                    path,
                                                    drop_front,
                                                    kept_len,
                                                    appended,
                                                    size,
                                                    m,
                                                    c,
                                                    settled,
                                                    hold_budget,
                                                    idle,
                                                    now,
                                                );
                                                let slice_start =
                                                    merged.len().saturating_sub(want_len);
                                                let file_start =
                                                    size - (merged.len() - slice_start) as u64;
                                                return Ok(TailRead {
                                                    bytes: merged,
                                                    slice_start,
                                                    file_start,
                                                    truncated: file_start > 0,
                                                    dev,
                                                    ino,
                                                    size,
                                                });
                                            }
                                        }
                                    }

                                    let kept_old = &entry.bytes[drop_front..];
                                    let mut merged = Vec::with_capacity(new_len);
                                    merged.extend_from_slice(kept_old);
                                    merged.extend_from_slice(appended);
                                    if merged.capacity() > merged.len() {
                                        merged.shrink_to_fit();
                                    }
                                    let merged = Arc::new(merged);
                                    let file_start_held = size - merged.len() as u64;
                                    let slice_start = merged.len().saturating_sub(want_len);
                                    let file_start = size - (merged.len() - slice_start) as u64;
                                    let mut guard =
                                        cache().lock().unwrap_or_else(|e| e.into_inner());
                                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                        guard.put(
                                            path.to_path_buf(),
                                            Entry {
                                                dev,
                                                ino,
                                                size,
                                                file_start: file_start_held,
                                                mtime_ns: m,
                                                ctime_ns: c,
                                                settled_proof: settled,
                                                last_access: now,
                                                bytes: Arc::clone(&merged),
                                            },
                                            hold_budget,
                                            idle,
                                            now,
                                        );
                                    } else {
                                        guard.remove(path);
                                        guard.evict_to(hold_budget);
                                    }
                                    return Ok(TailRead {
                                        bytes: merged,
                                        slice_start,
                                        file_start,
                                        truncated: file_start > 0,
                                        dev,
                                        ino,
                                        size,
                                    });
                                }
                            }
                        }
                    }
                } else if delta < limit
                    && entry.file_start > new_window_start
                    && !entry.bytes.is_empty()
                    && entry.file_start == entry.size.saturating_sub(entry.bytes.len() as u64)
                    && verify_len > 0
                    && entry.bytes.len() > 128
                {
                    // Case 2b: append-only growth combined with a wider window request (e.g. a 256 KiB
                    // trimmed or progressive-step suffix widened after a small append). Read only the
                    // uncovered prefix + head overlap and tail overlap + delta, verify both against
                    // `entry.bytes`, and splice without re-reading the already-held suffix.
                    let prefix_len_u64 = entry.file_start - new_window_start;
                    let vlen_head = verify_len.min(256).min(entry.bytes.len());
                    let vlen_tail = verify_len.min(entry.bytes.len());
                    if let (Ok(prefix_len), Ok(delta_us)) = (usize::try_from(prefix_len_u64), usize::try_from(delta)) {
                        if let (Some(head_read_len), Some(tail_read_len)) =
                            (prefix_len.checked_add(vlen_head), vlen_tail.checked_add(delta_us))
                        {
                            let prefix_ok = fh.seek(SeekFrom::Start(new_window_start)).is_ok()
                                .then(|| read_exact_len(&mut fh, head_read_len).ok().flatten())
                                .flatten()
                                .filter(|buf| buf[prefix_len..] == entry.bytes[..vlen_head]);
                            let tail_ok = prefix_ok.and_then(|prefix_buf| {
                                fh.seek(SeekFrom::Start(entry.size - vlen_tail as u64)).ok()?;
                                let tail_buf = read_exact_len(&mut fh, tail_read_len).ok().flatten()?;
                                if tail_buf[..vlen_tail] != entry.bytes[entry.bytes.len() - vlen_tail..] {
                                    return None;
                                }
                                let still_same = fh.metadata().is_ok_and(|m| {
                                    m.len() == size
                                        && m.dev() == dev
                                        && m.ino() == ino
                                        && stat_ns(m.mtime(), m.mtime_nsec()) == mtime_opt
                                        && stat_ns(m.ctime(), m.ctime_nsec()) == ctime_opt
                                });
                                still_same.then_some((prefix_buf, tail_buf))
                            });
                            if let Some((prefix_buf, tail_buf)) = tail_ok {
                                let mut merged = Vec::with_capacity(want_len);
                                merged.extend_from_slice(&prefix_buf[..prefix_len]);
                                merged.extend_from_slice(&entry.bytes);
                                merged.extend_from_slice(&tail_buf[vlen_tail..]);
                                if merged.capacity() > merged.len() {
                                    merged.shrink_to_fit();
                                }
                                let merged = Arc::new(merged);
                                let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
                                if merged.capacity() <= max_entry(hold_budget) {
                                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                        guard.put(
                                            path.to_path_buf(),
                                            Entry {
                                                dev,
                                                ino,
                                                size,
                                                file_start: new_window_start,
                                                mtime_ns: m,
                                                ctime_ns: c,
                                                settled_proof: settled,
                                                last_access: now,
                                                bytes: Arc::clone(&merged),
                                            },
                                            hold_budget,
                                            idle,
                                            now,
                                        );
                                    } else {
                                        guard.remove(path);
                                        guard.evict_to(hold_budget);
                                    }
                                } else {
                                    guard.remove(path);
                                    guard.evict_to(hold_budget);
                                }
                                return Ok(TailRead {
                                    bytes: merged,
                                    slice_start: 0,
                                    file_start: new_window_start,
                                    truncated: new_window_start > 0,
                                    dev,
                                    ino,
                                    size,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // Case 3: full bounded tail read (miss, racy same-size, truncation, inode change, overlap mismatch).
    let got = read_full(&mut fh, dev, ino, size, limit)?;
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if got.bytes.capacity() <= max_entry(hold_budget) && got.bytes.len() == want_len {
        if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
            guard.put(
                path.to_path_buf(),
                Entry {
                    dev,
                    ino,
                    size,
                    file_start: got.file_start,
                    mtime_ns: m,
                    ctime_ns: c,
                    settled_proof: settled,
                    last_access: now,
                    bytes: Arc::clone(&got.bytes),
                },
                hold_budget,
                idle,
                now,
            );
        } else {
            guard.remove(path);
        }
    } else {
        guard.remove(path);
        guard.evict_to(hold_budget);
    }
    Ok(got)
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

fn read_full(
    fh: &mut std::fs::File,
    dev: u64,
    ino: u64,
    size: u64,
    limit: u64,
) -> io::Result<TailRead> {
    let start = size.saturating_sub(limit);
    fh.seek(SeekFrom::Start(start))?;
    let cap = usize::try_from(size.min(limit)).unwrap_or(0);
    let limit_us = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut raw = vec![0u8; cap];
    let mut filled = 0usize;
    while filled < cap {
        match fh.read(&mut raw[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    raw.truncate(filled);
    // If the file grew between metadata() and read() while below `limit`, capture the extra bytes
    // via a stack probe so EOF never triggers Vec::reserve doubling on `raw`.
    if filled == cap && filled < limit_us {
        let mut probe = [0u8; 8192];
        while filled < limit_us {
            let want = probe.len().min(limit_us - filled);
            match fh.read(&mut probe[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&probe[..n]);
                    filled += n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    if raw.capacity() > raw.len() {
        raw.shrink_to_fit();
    }
    Ok(TailRead {
        bytes: Arc::new(raw),
        slice_start: 0,
        file_start: start,
        truncated: start > 0,
        dev,
        ino,
        size,
    })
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
                    let Ok(full) = read_full(&mut fh, dev, ino, size, limit) else {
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
                        cache().lock().unwrap_or_else(|e| e.into_inner()).put(
                            path.to_path_buf(),
                            Entry {
                                dev,
                                ino,
                                size,
                                file_start: got.file_start,
                                mtime_ns: m,
                                ctime_ns: c,
                                settled_proof: settled,
                                last_access: now,
                                bytes: Arc::clone(&got.bytes),
                            },
                            hold_budget,
                            tail_idle,
                            now,
                        );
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

    fn fake_entry(bytes: Vec<u8>, now: Instant) -> Entry {
        let len = bytes.len() as u64;
        Entry {
            dev: 1,
            ino: 1,
            size: len,
            file_start: 0,
            mtime_ns: 1,
            ctime_ns: 1,
            settled_proof: true,
            last_access: now,
            bytes: Arc::new(bytes),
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
    fn total_byte_cap_and_lru_keep_hot_transcripts_bounded() {
        let mut tc = TailCache::default();
        let now = Instant::now();
        let budget = 10_000usize;
        let hot = PathBuf::from("/tmp/hot.jsonl");
        tc.put(hot.clone(), fake_entry(vec![b'h'; 4_000], now), budget, IDLE, now);
        tc.put(PathBuf::from("/tmp/cold-1.jsonl"), fake_entry(vec![b'a'; 4_000], now), budget, IDLE, now);
        assert_eq!(tc.total_bytes, 8_000);
        assert_eq!(tc.entries.len(), 2);

        // Touch hot so cold-1 becomes LRU.
        assert!(tc.touch_and_clone(&hot, budget, IDLE, now).is_some());

        // Inserting cold-2 (4_000) exceeds budget (10_000) -> evicts cold-1, keeps hot.
        tc.put(PathBuf::from("/tmp/cold-2.jsonl"), fake_entry(vec![b'b'; 4_000], now), budget, IDLE, now);
        assert!(tc.total_bytes <= budget, "total_bytes {} exceeded budget {budget}", tc.total_bytes);
        assert!(tc.entries.contains_key(&hot), "hot transcript must survive LRU eviction");
        assert!(!tc.entries.contains_key(Path::new("/tmp/cold-1.jsonl")), "cold-1 must be evicted");

        // Hammer with 400 small entries -> MAX_ENTRIES (256) strictly holds.
        let mut big = TailCache::default();
        for i in 0..400 {
            big.put(
                PathBuf::from(format!("/tmp/f-{i}.jsonl")),
                fake_entry(vec![b'x'; 64], now),
                DEFAULT_HOLD_BYTES,
                IDLE,
                now,
            );
            assert!(big.entries.len() <= MAX_ENTRIES);
            assert!(big.total_bytes <= DEFAULT_HOLD_BYTES);
        }
        assert_eq!(big.entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn per_entry_cap_refuses_giant_window_without_evicting_hot_entries() {
        let mut tc = TailCache::default();
        let now = Instant::now();
        let budget = 32 * 1024 * 1024;
        let hot = PathBuf::from("/tmp/hot-seat.jsonl");
        tc.put(hot.clone(), fake_entry(vec![b'h'; 1024], now), budget, IDLE, now);

        // An entry larger than half the budget must be refused without evicting hot seats.
        let mut giant = Vec::with_capacity(max_entry(budget) + 4096);
        giant.resize(max_entry(budget) + 4096, b'g');
        tc.put(PathBuf::from("/tmp/giant.jsonl"), fake_entry(giant, now), budget, IDLE, now);
        assert!(tc.entries.contains_key(&hot), "giant uncached entry must not evict hot entries");
        assert!(!tc.entries.contains_key(Path::new("/tmp/giant.jsonl")));
        assert_eq!(tc.total_bytes, 1024);

        // And read_tail_with still returns the full requested slice (eviction-only contract).
        let scratch = Scratch::new("giant-read");
        let p = scratch.0.join("oversized.jsonl");
        let len = max_entry(DEFAULT_HOLD_BYTES) + 4096;
        fs::write(&p, vec![b'z'; len]).unwrap();
        let got = read_tail_with(&p, len as u64, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(got.as_slice().len(), len);
        assert_eq!(got.bytes.capacity(), len, "oversized read_full must still have exact capacity");
    }

    #[test]
    fn idle_ttl_evicts_stale_entries_and_keeps_active_hot_entries() {
        let mut tc = TailCache::default();
        let t0 = Instant::now();
        let budget = 64 * 1024;
        let stale_a = PathBuf::from("/tmp/stale-a.jsonl");
        let stale_b = PathBuf::from("/tmp/stale-b.jsonl");
        let active_c = PathBuf::from("/tmp/active-c.jsonl");

        tc.put(stale_a.clone(), fake_entry(vec![b'a'; 8_192], t0), budget, IDLE, t0);
        tc.put(stale_b.clone(), fake_entry(vec![b'b'; 8_192], t0), budget, IDLE, t0);
        let half = t0 + Duration::from_secs(DEFAULT_IDLE_S / 2);
        tc.put(active_c.clone(), fake_entry(vec![b'c'; 4_096], half), budget, IDLE, half);
        assert_eq!(tc.entries.len(), 3);
        assert_eq!(tc.total_bytes, 20_480);

        // Refresh active_c shortly before the end of IDLE, then advance past it for stale_a/stale_b.
        let late = t0 + Duration::from_secs(DEFAULT_IDLE_S * 9 / 10);
        assert!(tc.touch_and_clone(&active_c, budget, IDLE, late).is_some());
        tc.prune_idle(t0 + Duration::from_secs(DEFAULT_IDLE_S + 1), IDLE);

        assert!(!tc.entries.contains_key(&stale_a), "stale_a must evict after IDLE_TTL");
        assert!(!tc.entries.contains_key(&stale_b), "stale_b must evict after IDLE_TTL");
        assert!(tc.entries.contains_key(&active_c), "recently touched active_c must remain cached");
        assert_eq!(tc.entries.len(), 1);
        assert_eq!(tc.total_bytes, 4_096);
    }

    #[test]
    fn read_full_and_append_have_zero_spare_vec_capacity() {
        let scratch = Scratch::new("exact-cap");
        let p = scratch.0.join("exact.jsonl");
        let limit = 64 * 1024u64;

        // Case A: file smaller than limit.
        fs::write(&p, vec![b'a'; 50_000]).unwrap();
        let r1 = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(r1.as_slice().len(), 50_000);
        assert_eq!(r1.bytes.capacity(), r1.bytes.len(), "small read_full must not over-allocate");

        // Case B: file larger than limit (where take(limit).read_to_end can 2x-double Vec).
        fs::write(&p, vec![b'b'; 128 * 1024]).unwrap();
        let r2 = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(r2.as_slice().len(), limit as usize);
        assert_eq!(r2.bytes.capacity(), limit as usize, "capped read_full must not double Vec capacity");

        // Case C: append-only growth keeps exact capacity.
        drop(r2);
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&vec![b'c'; 1024]).unwrap();
        f.flush().unwrap();
        let r3 = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(r3.as_slice().len(), limit as usize);
        assert_eq!(r3.bytes.capacity(), limit as usize, "append-only growth must keep exact capacity");
        assert!(r3.as_slice().ends_with(&vec![b'c'; 1024]));
    }

    #[test]
    fn steady_state_append_reuses_buffer_in_place_without_realloc() {
        let scratch = Scratch::new("inplace-slide");
        let p = scratch.0.join("slide.jsonl");
        let limit = 64 * 1024u64;
        fs::write(&p, vec![b'x'; 128 * 1024]).unwrap();

        let first = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let ptr_before = first.bytes.as_ptr() as usize;
        // Release external TailRead so the cache holds the sole Arc reference.
        drop(first);

        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"APPEND_ONE_LINE\n").unwrap();
        f.flush().unwrap();

        let second = read_tail_with(&p, limit, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let ptr_after = second.bytes.as_ptr() as usize;
        assert_eq!(
            ptr_before, ptr_after,
            "steady-state sliding window must reuse the existing buffer in-place (zero malloc/free churn)"
        );
        assert!(second.as_slice().ends_with(b"APPEND_ONE_LINE\n"));
        assert_eq!(second.bytes.capacity(), limit as usize);

        // When an external TailRead IS held across an append, the held snapshot must never mutate.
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
        assert_ne!(held_snapshot.bytes.as_ptr(), third.bytes.as_ptr());
    }

    #[test]
    fn shrinking_budget_trims_cache_on_hit_and_census_reports_bounded() {
        let mut tc = TailCache::default();
        let now = Instant::now();
        let p1 = PathBuf::from("/tmp/s1.jsonl");
        let p2 = PathBuf::from("/tmp/s2.jsonl");
        let p3 = PathBuf::from("/tmp/s3.jsonl");
        tc.put(p1.clone(), fake_entry(vec![b'1'; 4_000], now), 16_000, IDLE, now);
        tc.put(p2.clone(), fake_entry(vec![b'2'; 4_000], now), 16_000, IDLE, now);
        tc.put(p3.clone(), fake_entry(vec![b'3'; 4_000], now), 16_000, IDLE, now);
        assert_eq!(tc.total_bytes, 12_000);

        // Lowering budget live to 5_000 must immediately trim on touch_and_clone.
        let hit = tc.touch_and_clone(&p3, 5_000, IDLE, now);
        assert!(hit.is_some(), "newest entry p3 should survive budget shrink");
        assert!(tc.total_bytes <= 5_000, "total_bytes {} exceeded shrunk budget", tc.total_bytes);
        assert_eq!(tc.entries.len(), 1);

        // Verify live heap census reports finite entry + byte bounds.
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
    }

    #[test]
    fn idle_ttl_setting_evicts_at_its_value_and_zero_never_evicts() {
        let settings = |v: Value| BTreeMap::from([(K_TAIL_HOLD_IDLE_S.to_string(), v)]);
        assert_eq!(idle_ttl(&BTreeMap::new()), Some(Duration::from_secs(DEFAULT_IDLE_S)));
        assert_eq!(idle_ttl(&settings(Value::from(0))), None, "0 turns idle eviction off");
        let short = idle_ttl(&settings(Value::from(30)));
        assert_eq!(short, Some(Duration::from_secs(30)));

        let budget = 64 * 1024;
        let t0 = Instant::now();
        let p = PathBuf::from("/tmp/idle-setting.jsonl");

        // 30 s: an entry unread for 31 s is gone on the next cache touch.
        let mut tc = TailCache::default();
        tc.put(p.clone(), fake_entry(vec![b'a'; 4_096], t0), budget, short, t0);
        assert!(tc.touch_and_clone(&p, budget, short, t0 + Duration::from_secs(31)).is_none());
        assert_eq!(tc.total_bytes, 0);

        // 0: an entry unread for a whole day stays held, and the census sweep keeps it too.
        let mut tc = TailCache::default();
        tc.put(p.clone(), fake_entry(vec![b'a'; 4_096], t0), budget, short, t0);
        assert!(tc.touch_and_clone(&p, budget, None, t0 + Duration::from_secs(1)).is_some());
        let day = t0 + Duration::from_secs(86_400);
        let idle = tc.last_idle;
        assert_eq!(idle, None, "the census sweep reads the TTL the last read carried");
        tc.prune_idle(day, idle);
        assert!(tc.touch_and_clone(&p, budget, None, day).is_some());
        assert_eq!(tc.total_bytes, 4_096);
    }

    #[test]
    fn window_above_8mib_within_hold_budget_is_served_from_cache() {
        // An operator who raises punt.prompt_tail_bytes past the old 8 MiB literal still gets the
        // held window: the second read of the unchanged file is the cached buffer, not a reread.
        let scratch = Scratch::new("raised-window");
        let p = scratch.0.join("raised.jsonl");
        let len = 12 * 1024 * 1024;
        fs::write(&p, vec![b'r'; len]).unwrap();
        let first = read_tail_with(&p, len as u64, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        let second = read_tail_with(&p, len as u64, DEFAULT_HOLD_BYTES, 4096, IDLE).unwrap();
        assert_eq!(second.as_slice().len(), len);
        assert!(
            Arc::ptr_eq(&first.bytes, &second.bytes),
            "a 12 MiB window inside a 128 MiB hold must be served from cache"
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

        // 5 immediate repeat reads of a fresh 6 KiB file (<= 2 * 4096): must verify a small bounded
        // head+tail probe instead of falling through to Case 3 and reading 5 * 6000 = 30,000 bytes!
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let again = read_tail_with(&p, 65_536, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, IDLE).unwrap();
            assert_eq!(again.as_slice().len(), 6_000);
            assert!(Arc::ptr_eq(&first.bytes, &again.bytes));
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
