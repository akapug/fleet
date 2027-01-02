//! A Claude Code session transcript, read without following a link: where a session's transcript is
//! ([`newest_transcript`]) and the model the session last ANSWERED with ([`served_model`]): the newest main-chain
//! assistant row's `message.model` in the transcript's tail. A sidechain (a subagent's) row and a `model` attachment never
//! count: an attachment is what Claude Code SELECTED (a proxy seat's is its Claude-side alias, and a session-start one can
//! be older than the rows after it), while an assistant row is what the provider served (a proxy writes its upstream id).
//!
//! PACKED TRANSCRIPTS. A cold-file cleaner replaces an idle session's `<session>.jsonl` with `<session>.jsonl.zst`:
//! the same bytes, mtime and mode, and no plain file. [`newest_transcript`] names whichever is there, [`open`],
//! [`tail`] and [`head`] read either, and a packed one that does not decode is an error, never no lines. A reader
//! that needs the plain NAME on disk, which `claude --resume` does, puts it back first ([`restore`]). The cleaner
//! removes a plain file only under the flock of its `projects/<project>` folder, and only while its ctime and that
//! of its session's own transcript are the ones it read.

use crate::filecache::FileStamp;
use serde_json::Value;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Cursor, Error, ErrorKind, Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::os::unix::fs::{FileExt, MetadataExt as _, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default tail bytes a reader that holds no settings reads.
pub const TAIL_BYTES: usize = 64 * 1024;
const MODEL_MEMO_CAP: usize = 2048;
/// Shared bounded cache for decoded tails of packed (`.jsonl.zst`) transcripts so every crate
/// (`fleetd-seats`, `fleetd-console`, `fleetd-bones`, `fleetd-store`, `fleetd-infra`) shares one
/// decompression per unchanged `.zst` instead of re-decompressing hundreds of MB on every call.
const PACKED_TAIL_CACHE_MAX_BYTES: u64 = 32 << 20;
const PACKED_TAIL_CACHE_MAX_PATHS: usize = 256;
const PACKED_TAIL_WINDOW_CAP: u64 = 4 << 20;
/// For large `.zst` files (>= 4 MiB compressed), retain at least 1 MiB (`OBSERVED_TAIL`) on the
/// first decode so a 256 KiB tail read followed by a 1 MiB observed-context read never decodes twice.
const PACKED_LARGE_ZST_BYTES: u64 = 4 << 20;
const PACKED_LARGE_MIN_STORE: u64 = 1 << 20;

const MODEL_MEMO_PROBE_BYTES: usize = 64;

struct ModelMemoEntry {
    seq: u64,
    stamp: FileStamp,
    /// Byte offset right after the last newline-terminated line folded into `models`.
    cursor_offset: u64,
    /// Up to 64 bytes immediately before `cursor_offset` to verify append-only growth on same `(dev, ino)`.
    tail_probe: Vec<u8>,
    /// Unique main-chain assistant models (newest first) with each model's newest `line_start` byte offset.
    models: Vec<(String, u64)>,
}

#[derive(Default)]
struct ModelMemo {
    seq: u64,
    entries: HashMap<(PathBuf, usize), ModelMemoEntry>,
}

static MODEL_MEMO: LazyLock<Mutex<ModelMemo>> = LazyLock::new(|| Mutex::new(ModelMemo::default()));

#[derive(Clone)]
struct PackedTailEntry {
    packed_stamp: FileStamp,
    plain_stamp: Option<FileStamp>,
    compressed_bytes: u64,
    total_len: u64,
    window: Arc<[u8]>,
    seq: u64,
}

#[derive(Default)]
struct PackedTailCache {
    seq: u64,
    bytes: u64,
    entries: HashMap<PathBuf, PackedTailEntry>,
}

static PACKED_TAIL_CACHE: LazyLock<Mutex<PackedTailCache>> =
    LazyLock::new(|| Mutex::new(PackedTailCache::default()));

/// Stamp pair `(packed_stamp, plain_stamp)` for cache lookup/validation. Returns `None` when no
/// regular packed file exists or when the plain sibling is a non-file / unreadable (bypass cache).
fn packed_stamps(plain: &Path, packed: &Path) -> Option<(FileStamp, Option<FileStamp>, u64)> {
    if !is_packed(packed) {
        return None;
    }
    let packed_meta = std::fs::symlink_metadata(packed).ok()?;
    if !packed_meta.file_type().is_file() {
        return None;
    }
    let plain_stamp = match std::fs::symlink_metadata(plain) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Ok(m) if m.file_type().is_file() => Some(FileStamp::from_meta(&m)),
        _ => return None,
    };
    Some((FileStamp::from_meta(&packed_meta), plain_stamp, packed_meta.len()))
}

fn evict_packed_tail(packed: &Path) {
    let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(gone) = cache.entries.remove(packed) {
        cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
    }
}

fn store_packed_tail(packed: &Path, mut entry: PackedTailEntry) {
    let new_bytes = entry.window.len() as u64;
    if new_bytes > PACKED_TAIL_CACHE_MAX_BYTES {
        return;
    }
    let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.seq = cache.seq.wrapping_add(1);
    entry.seq = cache.seq;
    if let Some(old) = cache.entries.remove(packed) {
        cache.bytes = cache.bytes.saturating_sub(old.window.len() as u64);
    }
    while cache.bytes + new_bytes > PACKED_TAIL_CACHE_MAX_BYTES
        || cache.entries.len() >= PACKED_TAIL_CACHE_MAX_PATHS
    {
        // Cost-aware LRU: among the older half of entries (or all entries if <= 2), evict the one
        // with the smallest compressed `.zst` first so tiny cold files never evict 200-650 MB ones.
        let mut by_age: Vec<(u64, u64, PathBuf)> = cache
            .entries
            .iter()
            .map(|(k, e)| (e.seq, e.compressed_bytes, k.clone()))
            .collect();
        if by_age.is_empty() {
            break;
        }
        by_age.sort_unstable_by_key(|(seq, _, _)| *seq);
        let pool = (by_age.len() / 2).max(1);
        let victim = by_age[..pool]
            .iter()
            .min_by_key(|(seq, comp, _)| (*comp, *seq))
            .map(|(_, _, p)| p.clone());
        let Some(victim) = victim else { break };
        if let Some(gone) = cache.entries.remove(&victim) {
            cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
        }
    }
    cache.bytes += new_bytes;
    cache.entries.insert(packed.to_path_buf(), entry);
}

/// Shared bounded LRU incremental cache of plain transcripts' tail windows (`hooks.transcript_tail.windows`)
/// shared across every crate (`fleetd-hooks`, `fleetd-tasks`, `fleetd-planner`, `fleetd-seats`, `fleetd-infra`),
/// replacing the former duplicate `PLAIN_TAIL_CACHE` so transcript tails are never held twice.
pub const DEFAULT_HOLD_BYTES: usize = 32 * 1024 * 1024;
/// The end of a prompt search's window that is held on: the widest window the Stop readers ask for (`state_claim`).
const WARM_TAIL_BYTES: usize = 4 << 20;
pub const MAX_HOLD_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_VERIFY_BYTES: usize = 4096;
pub const MAX_TAIL_ENTRIES: usize = 256;
const PLAIN_TAIL_IDLE: Duration = crate::filecache::DEFAULT_IDLE_TTL;
const TAIL_RACY_NS: i64 = 2_000_000_000;
const TRIM_SUFFIX_BYTES: usize = 256 << 10;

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
    pub stamp: FileStamp,
}

impl TailRead {
    /// The requested tail bytes (`&self.bytes[self.slice_start..]`).
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.slice_start..]
    }
}

#[derive(Clone)]
struct TailEntry {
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

impl TailEntry {
    fn heap_bytes(&self) -> usize {
        self.bytes.capacity()
    }
}

fn max_tail_entry(budget: usize) -> usize {
    budget / 2
}

#[derive(Default)]
struct TailCache {
    tick: u64,
    total_bytes: usize,
    last_budget: usize,
    last_idle_set: bool,
    last_idle: Option<Duration>,
    entries: HashMap<PathBuf, (u64, TailEntry)>,
    order: BTreeMap<u64, PathBuf>,
}

impl TailCache {
    fn prune_idle(&mut self, now: Instant, idle: Option<Duration>, record_idle: bool) {
        if record_idle {
            self.last_idle_set = true;
            self.last_idle = idle;
        }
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
        record_idle: bool,
        now: Instant,
    ) -> Option<TailEntry> {
        self.prune_idle(now, idle, record_idle);
        self.last_budget = budget;
        if let Some(old_tick) = self.entries.get(path).map(|(t, _)| *t) {
            self.tick = self.tick.wrapping_add(1);
            if let Some(k) = self.order.remove(&old_tick) {
                self.order.insert(self.tick, k);
            }
            if let Some(slot) = self.entries.get_mut(path) {
                slot.0 = self.tick;
                slot.1.last_access = now;
            }
        }
        if self.total_bytes > budget || self.entries.len() > MAX_TAIL_ENTRIES {
            self.evict_to(budget);
        }
        self.entries.get(path).map(|(_, e)| e.clone())
    }

    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, entry)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(entry.heap_bytes());
        }
    }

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
        while self.total_bytes > budget || self.entries.len() > MAX_TAIL_ENTRIES {
            let Some((_, oldest_path)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, entry)) = self.entries.remove(&oldest_path) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.heap_bytes());
            }
        }
    }

    fn put(
        &mut self,
        path: PathBuf,
        entry: TailEntry,
        budget: usize,
        idle: Option<Duration>,
        record_idle: bool,
        now: Instant,
    ) {
        self.prune_idle(now, idle, record_idle);
        self.last_budget = budget;
        self.remove(&path);
        let cap = entry.heap_bytes();
        if budget == 0 || cap > max_tail_entry(budget) {
            self.evict_to(budget);
            return;
        }
        if self.total_bytes.saturating_add(cap) > budget {
            self.trim_oversized_to(budget.saturating_sub(cap));
        }
        while self.total_bytes.saturating_add(cap) > budget || self.entries.len() >= MAX_TAIL_ENTRIES {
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
        record_idle: bool,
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
        self.prune_idle(now, idle, record_idle);
        if self.total_bytes > budget || self.entries.len() > MAX_TAIL_ENTRIES {
            self.evict_to(budget);
        }
        out
    }
}

static TAIL_CACHE: OnceLock<Mutex<TailCache>> = OnceLock::new();

fn tail_cache() -> &'static Mutex<TailCache> {
    TAIL_CACHE.get_or_init(|| {
        crate::heap::sweep_static(tail_cache, |held| {
            let idle = if held.last_idle_set { held.last_idle } else { Some(PLAIN_TAIL_IDLE) };
            held.prune_idle(Instant::now(), idle, false);
        });
        Mutex::default()
    })
}

/// Seconds and nanoseconds to nanoseconds, or None on overflow.
pub fn tail_stat_ns(secs: i64, nsec: i64) -> Option<i64> {
    secs.checked_mul(1_000_000_000)?.checked_add(nsec)
}

fn tail_is_settled(mtime_ns: Option<i64>, ctime_ns: Option<i64>) -> bool {
    let (Some(m), Some(c), Some(now)) = (
        mtime_ns,
        ctime_ns,
        crate::time::unix_now_ns().and_then(|ns| i64::try_from(ns).ok()),
    ) else {
        return false;
    };
    i128::from(now) - i128::from(m.max(c)) > i128::from(TAIL_RACY_NS)
}

fn read_exact_tail_len(fh: &mut File, need: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0u8; need];
    let mut filled = 0usize;
    while filled < need {
        match fh.read(&mut buf[filled..]) {
            Ok(0) => return Ok(None),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(buf))
}

pub fn read_full_tail(
    fh: &mut File,
    dev: u64,
    ino: u64,
    size: u64,
    stamp: FileStamp,
    limit: u64,
) -> std::io::Result<TailRead> {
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
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    raw.truncate(filled);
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
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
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
        stamp,
    })
}

/// Insert the last [`WARM_TAIL_BYTES`] of an already-read tail window into the unified cache (e.g. from a prompt-index
/// cold scan).
pub fn put_warm_tail(
    path: PathBuf,
    tail: &TailRead,
    mtime_ns: i64,
    ctime_ns: i64,
    settled_proof: bool,
    hold_budget: usize,
    idle: Option<Duration>,
) {
    let now = Instant::now();
    let cut = tail.bytes.len().saturating_sub(WARM_TAIL_BYTES);
    let bytes = if cut == 0 { Arc::clone(&tail.bytes) } else { Arc::new(tail.bytes[cut..].to_vec()) };
    tail_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
        path,
        TailEntry {
            dev: tail.dev,
            ino: tail.ino,
            size: tail.size,
            file_start: tail.file_start + cut as u64,
            mtime_ns,
            ctime_ns,
            settled_proof,
            last_access: now,
            bytes,
        },
        hold_budget,
        idle,
        true,
        now,
    );
}

/// Return a warm cached tail covering at least `limit` bytes (or starting at offset 0) without a cold read.
pub fn read_tail_if_warm_with(
    path: &Path,
    limit: u64,
    budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> Option<TailRead> {
    if limit == 0 {
        return None;
    }
    read_warm(path, Some(limit), budget, verify_len, idle)
}

/// Return whatever warm suffix `path` already holds in the unified tail cache without a cold read.
pub fn read_warm_suffix_with(
    path: &Path,
    budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> Option<TailRead> {
    read_warm(path, None, budget, verify_len, idle)
}

/// A `[start..end)` span of an append-only transcript the shared warm tail window vouches for: `gap()` bytes `[start..start+gap)` still to read from the file itself, then `warm()`'s bytes covering `[start+gap..end)`.
pub struct WarmSpan {
    tail: TailRead,
    gap: u64,
    lo: usize,
    hi: usize,
}

impl WarmSpan {
    /// Bytes `[start..start+gap)` the caller still reads itself (0 when the warm window reaches `start`).
    pub fn gap(&self) -> u64 {
        self.gap
    }

    /// The warm bytes for `[start + gap .. end)` — a subslice of the cache's window, no copy.
    pub fn warm(&self) -> &[u8] {
        &self.tail.as_slice()[self.lo..self.hi]
    }
}

pub fn span_read<'a, R: Read + ?Sized>(file: &'a mut R, length: u64, span: Option<&'a WarmSpan>) -> impl Read + 'a {
    let (read_len, warm) = match span {
        Some(w) => (w.gap(), w.warm()),
        None => (length, &[][..]),
    };
    (&mut *file).take(read_len).chain(Cursor::new(warm))
}

/// The warm half of [`read_warm_suffix_with`]'s window clipped to `[start..end)` of the file `id` names
/// (dev, inode — the same check every tail reader makes). A read-only check: it holds the widest budget so
/// touching it never evicts entries other callers parked under a larger one, and it prunes only at the
/// shared idle default every infra reader falls back to. None when no warm window reaches the span —
/// the caller then reads the file itself, exactly as before.
pub fn warm_span(path: &Path, id: (u64, u64), start: u64, end: u64) -> Option<WarmSpan> {
    if start >= end {
        return None;
    }
    let tail = read_warm_suffix_with(
        path,
        MAX_HOLD_BYTES,
        DEFAULT_VERIFY_BYTES,
        Some(crate::filecache::DEFAULT_IDLE_TTL),
    )?;
    if (tail.dev, tail.ino) != id || tail.size < end || tail.file_start >= end {
        return None;
    }
    let fs = tail.file_start;
    let (gap, lo, hi) = if fs <= start {
        (0u64, start - fs, end - fs)
    } else {
        (fs - start, 0u64, end - fs)
    };
    let (Ok(lo), Ok(hi)) = (usize::try_from(lo), usize::try_from(hi)) else {
        return None;
    };
    if hi > tail.as_slice().len() {
        return None;
    }
    Some(WarmSpan {
        tail,
        gap,
        lo,
        hi,
    })
}

enum TailSource {
    Warm(TailEntry),
    ReadThrough { record_idle: bool },
}

fn read_warm(
    path: &Path,
    limit: Option<u64>,
    budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> Option<TailRead> {
    if budget == 0 || is_packed(path) {
        return None;
    }
    // Don't promote a non-covering entry. A touch can itself expire, trim or evict it, so
    // require coverage on the returned snapshot too. Never hold the lock across file I/O.
    let covers = |entry: &TailEntry| {
        !entry.bytes.is_empty() && (entry.file_start == 0 || limit.is_none_or(|n| n <= entry.bytes.len() as u64))
    };
    let entry = {
        let mut cache = TAIL_CACHE.get()?.lock().unwrap_or_else(|e| e.into_inner());
        if !covers(&cache.entries.get(path)?.1) {
            return None;
        }
        cache.touch_and_clone(path, budget, idle, true, Instant::now()).filter(covers)?
    };
    let limit = limit.unwrap_or(entry.bytes.len() as u64);
    read_tail_inner(path, limit, budget, verify_len, idle, TailSource::Warm(entry)).ok()
}

/// Read the last `limit` bytes of `path` using the unified bounded incremental tail cache.
pub fn read_tail_with(
    path: &Path,
    limit: u64,
    hold_budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
) -> std::io::Result<TailRead> {
    read_tail_inner(path, limit, hold_budget, verify_len, idle, TailSource::ReadThrough { record_idle: true })
}

fn read_tail_inner(
    path: &Path,
    limit: u64,
    hold_budget: usize,
    verify_len: usize,
    idle: Option<Duration>,
    source: TailSource,
) -> std::io::Result<TailRead> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = crate::fs::open_no_follow(path, &mut opts, true)?;
    let meta = fh.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, format!("not a regular file: {}", path.display())));
    }
    let stamp = FileStamp::from_meta(&meta);
    let (dev, ino, size) = (stamp.dev, stamp.ino, stamp.len);
    // Only read_warm requests this mode. A stale snapshot is a cache miss (None), including
    // truncation to zero, which would otherwise succeed in the empty-window fast path.
    let warm_only = matches!(source, TailSource::Warm(_));
    if warm_only && size == 0 {
        return Err(ErrorKind::NotFound.into());
    }
    let make_read = |bytes: Arc<Vec<u8>>, slice_start: usize, file_start: u64| TailRead {
        bytes,
        slice_start,
        file_start,
        truncated: file_start > 0,
        dev,
        ino,
        size,
        stamp,
    };
    if is_packed(path) {
        if limit == 0 {
            return Ok(make_read(Arc::new(Vec::new()), 0, size));
        }
        let (bytes, truncated) = tail(path, limit)?;
        return Ok(make_read(Arc::new(bytes), 0, u64::from(truncated)));
    }
    let want_len_u64 = size.min(limit);
    let want_len = usize::try_from(want_len_u64).unwrap_or(usize::MAX);
    if want_len == 0 {
        return Ok(make_read(Arc::new(Vec::new()), 0, size));
    }

    let mtime_opt = tail_stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_opt = tail_stat_ns(meta.ctime(), meta.ctime_nsec());
    let settled = tail_is_settled(mtime_opt, ctime_opt);

    if hold_budget == 0 {
        if let Some(c) = TAIL_CACHE.get() {
            c.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        }
        return read_full_tail(&mut fh, dev, ino, size, stamp, limit);
    }

    let now = Instant::now();
    let (cached, record_idle) = match source {
        TailSource::Warm(entry) => (Some(entry), true),
        TailSource::ReadThrough { record_idle } => {
            let entry = tail_cache().lock().unwrap_or_else(|e| e.into_inner())
                .touch_and_clone(path, hold_budget, idle, record_idle, now);
            (entry, record_idle)
        }
    };
    let store_entry = |bytes: &Arc<Vec<u8>>, file_start: u64, settled_proof: bool, allow: bool| {
        let mut guard = tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        if allow && bytes.capacity() <= max_tail_entry(hold_budget) {
            if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                guard.put(
                    path.to_path_buf(),
                    TailEntry { dev, ino, size, file_start, mtime_ns: m, ctime_ns: c, settled_proof, last_access: now, bytes: Arc::clone(bytes) },
                    hold_budget,
                    idle,
                    record_idle,
                    now,
                );
                return;
            }
        }
        guard.remove(path);
        guard.evict_to(hold_budget);
    };

    if let Some(entry) = cached {
        if entry.dev == dev && entry.ino == ino {
            if size == entry.size
                && entry.bytes.len() >= want_len
                && entry.settled_proof
                && mtime_opt == Some(entry.mtime_ns)
                && ctime_opt == Some(entry.ctime_ns)
            {
                let slice_start = entry.bytes.len() - want_len;
                return Ok(make_read(entry.bytes, slice_start, size - want_len_u64));
            }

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
                let head_ok = fh.seek(SeekFrom::Start(file_start)).is_ok()
                    && read_exact_tail_len(&mut fh, vlen).ok().flatten().is_some_and(|b| b.as_slice() == &entry.bytes[slice_start..slice_start + vlen]);
                let tail_ok = head_ok
                    && fh.seek(SeekFrom::Start(size - vlen as u64)).is_ok()
                    && read_exact_tail_len(&mut fh, vlen).ok().flatten().is_some_and(|b| b.as_slice() == &entry.bytes[entry.bytes.len() - vlen..]);
                if tail_ok && fh.metadata().is_ok_and(|m| m.len() == size && m.dev() == dev && m.ino() == ino) {
                    if settled && !entry.settled_proof {
                        store_entry(&entry.bytes, entry.file_start, true, true);
                    }
                    return Ok(make_read(entry.bytes, slice_start, file_start));
                }
            }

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
                        let prefix_ok = fh.seek(SeekFrom::Start(new_file_start)).is_ok()
                            .then(|| read_exact_tail_len(&mut fh, read_len).ok().flatten())
                            .flatten()
                            .filter(|buf| buf[prefix_len..] == entry.bytes[..vlen])
                            .and_then(|buf| {
                                let tail_ok = entry.settled_proof
                                    || (fh.seek(SeekFrom::Start(size - vlen as u64)).is_ok()
                                        && read_exact_tail_len(&mut fh, vlen).ok().flatten().is_some_and(|t| t.as_slice() == &entry.bytes[entry.bytes.len() - vlen..]));
                                let still_same = tail_ok && fh.metadata().is_ok_and(|m| {
                                    m.len() == size && m.dev() == dev && m.ino() == ino
                                        && tail_stat_ns(m.mtime(), m.mtime_nsec()) == mtime_opt
                                        && tail_stat_ns(m.ctime(), m.ctime_nsec()) == ctime_opt
                                });
                                still_same.then_some(buf)
                            });
                        if let Some(prefix_and_overlap) = prefix_ok {
                            let mut merged = Vec::with_capacity(want_len);
                            merged.extend_from_slice(&prefix_and_overlap[..prefix_len]);
                            merged.extend_from_slice(&entry.bytes);
                            merged.shrink_to_fit();
                            let merged = Arc::new(merged);
                            store_entry(&merged, new_file_start, entry.settled_proof || settled, true);
                            return Ok(make_read(merged, 0, new_file_start));
                        }
                    }
                }
            }

            if size > entry.size {
                let delta = size - entry.size;
                let new_window_start = size.saturating_sub(limit);
                if delta < limit && entry.file_start <= new_window_start {
                    let vlen = (verify_len as u64).min(entry.bytes.len() as u64);
                    if let Ok(need) = usize::try_from(vlen.saturating_add(delta)) {
                        if fh.seek(SeekFrom::Start(entry.size - vlen)).is_ok() {
                            if let Ok(Some(patch)) = read_exact_tail_len(&mut fh, need) {
                                let vlen_us = vlen as usize;
                                if patch[..vlen_us] == entry.bytes[entry.bytes.len() - vlen_us..] {
                                    let keep_cap = (entry.bytes.len() as u64).max(limit);
                                    let drop_front = (entry.bytes.len() as u64).saturating_add(delta).saturating_sub(keep_cap) as usize;
                                    let kept_len = entry.bytes.len() - drop_front;
                                    let appended = &patch[vlen_us..];
                                    let new_len = kept_len + appended.len();
                                    let max_entry = max_tail_entry(hold_budget);

                                    if let (Some(m), Some(c)) = (mtime_opt, ctime_opt) {
                                        if new_len <= max_entry && entry.bytes.capacity() <= max_entry && new_len <= entry.bytes.capacity() {
                                            let mut guard = tail_cache().lock().unwrap_or_else(|e| e.into_inner());
                                            let can_reuse = guard.entries.get(path).is_some_and(|(_, slot)| {
                                                slot.size == entry.size && Arc::ptr_eq(&slot.bytes, &entry.bytes)
                                            }) && Arc::strong_count(&entry.bytes) == 2;
                                            if can_reuse {
                                                drop(entry);
                                                let merged = guard.slide_in_place(path, drop_front, kept_len, appended, size, m, c, settled, hold_budget, idle, record_idle, now);
                                                let slice_start = merged.len().saturating_sub(want_len);
                                                let file_start = size - (merged.len() - slice_start) as u64;
                                                return Ok(make_read(merged, slice_start, file_start));
                                            }
                                        }
                                    }

                                    let mut merged = Vec::with_capacity(new_len);
                                    merged.extend_from_slice(&entry.bytes[drop_front..]);
                                    merged.extend_from_slice(appended);
                                    merged.shrink_to_fit();
                                    let merged = Arc::new(merged);
                                    let slice_start = merged.len().saturating_sub(want_len);
                                    let file_start = size - (merged.len() - slice_start) as u64;
                                    store_entry(&merged, size - merged.len() as u64, settled, true);
                                    return Ok(make_read(merged, slice_start, file_start));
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
                    let prefix_len_u64 = entry.file_start - new_window_start;
                    let vlen_head = verify_len.min(256).min(entry.bytes.len());
                    let vlen_tail = verify_len.min(entry.bytes.len());
                    if let (Ok(prefix_len), Ok(delta_us)) = (usize::try_from(prefix_len_u64), usize::try_from(delta)) {
                        if let (Some(head_read_len), Some(tail_read_len)) = (prefix_len.checked_add(vlen_head), vlen_tail.checked_add(delta_us)) {
                            let prefix_ok = fh.seek(SeekFrom::Start(new_window_start)).is_ok()
                                .then(|| read_exact_tail_len(&mut fh, head_read_len).ok().flatten())
                                .flatten()
                                .filter(|buf| buf[prefix_len..] == entry.bytes[..vlen_head]);
                            let tail_ok = prefix_ok.and_then(|prefix_buf| {
                                fh.seek(SeekFrom::Start(entry.size - vlen_tail as u64)).ok()?;
                                let tail_buf = read_exact_tail_len(&mut fh, tail_read_len).ok().flatten()?;
                                if tail_buf[..vlen_tail] != entry.bytes[entry.bytes.len() - vlen_tail..] {
                                    return None;
                                }
                                let still_same = fh.metadata().is_ok_and(|m| {
                                    m.len() == size && m.dev() == dev && m.ino() == ino
                                        && tail_stat_ns(m.mtime(), m.mtime_nsec()) == mtime_opt
                                        && tail_stat_ns(m.ctime(), m.ctime_nsec()) == ctime_opt
                                });
                                still_same.then_some((prefix_buf, tail_buf))
                            });
                            if let Some((prefix_buf, tail_buf)) = tail_ok {
                                let mut merged = Vec::with_capacity(want_len);
                                merged.extend_from_slice(&prefix_buf[..prefix_len]);
                                merged.extend_from_slice(&entry.bytes);
                                merged.extend_from_slice(&tail_buf[vlen_tail..]);
                                merged.shrink_to_fit();
                                let merged = Arc::new(merged);
                                store_entry(&merged, new_window_start, settled, true);
                                return Ok(make_read(merged, 0, new_window_start));
                            }
                        }
                    }
                }
            }
        }
    }

    if warm_only {
        return Err(ErrorKind::NotFound.into());
    }
    let got = read_full_tail(&mut fh, dev, ino, size, stamp, limit)?;
    store_entry(&got.bytes, got.file_start, settled, got.bytes.len() == want_len);
    Ok(got)
}

/// The last `max` bytes of the plain transcript file `path` names — backed by the ONE shared
/// incremental tail cache ([`TAIL_CACHE`], 10-minute idle TTL) so `fleetd-hooks`, `fleetd-tasks`,
/// `fleetd-planner`, and `fleetd-infra` never hold the same transcript tails twice.
pub fn tail_window(path: &Path, max: u64) -> std::io::Result<Option<(Vec<u8>, FileStamp)>> {
    let plain = plain_name(path);
    let pre = std::fs::symlink_metadata(&plain)?;
    if !pre.file_type().is_file() {
        return Ok(None);
    }
    if max == 0 || pre.len() == 0 {
        return Ok(Some((Vec::new(), FileStamp::from_meta(&pre))));
    }
    let idle = TAIL_CACHE
        .get()
        .and_then(|c| c.lock().ok().and_then(|g| g.last_idle_set.then_some(g.last_idle)))
        .unwrap_or(Some(PLAIN_TAIL_IDLE));
    let got = read_tail_inner(&plain, max, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, idle, TailSource::ReadThrough { record_idle: false })?;
    Ok(Some((got.as_slice().to_vec(), got.stamp)))
}

/// `transcripts.SESSION`: `[A-Za-z0-9_-]+`, so a session id is one path component and never a way out of `projects/*/`.
pub fn session_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A config home a transcript may be read under: absolute, with no `.` or `..` component, and a directory.
pub fn config_home(home: &str) -> bool {
    let path = Path::new(home);
    home.starts_with('/')
        && path.components().all(|c| matches!(c, std::path::Component::RootDir | std::path::Component::Normal(_)))
        && path.is_dir()
}

/// The tools a Code Mode script runs in (Claude Code 2.1.330: Eo="REPL", _Z="Eval").
pub const REPL_TOOLS: [&str; 2] = ["REPL", "Eval"];
/// The informational row a resumed session gets when Code Mode is on but the session is pinned to the ordinary tools.
pub const CODE_MODE_OFF_NOTE: &str = "isn't using it, so it continues with the ordinary tools";

/// Whether `path` names a transcript a cold-file cleaner has packed.
pub fn is_packed(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.as_encoded_bytes().ends_with(b".jsonl.zst"))
}

/// The session (or agent) a transcript's file name is for, plain or packed.
pub fn stem(name: &str) -> Option<&str> {
    name.strip_suffix(".zst").unwrap_or(name).strip_suffix(".jsonl")
}

/// The name `plain` has once it is packed.
fn packed_name(plain: &Path) -> PathBuf {
    let mut name = plain.as_os_str().to_owned();
    name.push(".zst");
    name.into()
}

/// The name a transcript has as a plain file; a plain one's own.
pub fn plain_name(path: &Path) -> PathBuf {
    if is_packed(path) { path.with_extension("") } else { path.to_path_buf() }
}

/// `session`'s transcript in one project folder: the plain file, else the packed one. While both are there the plain one
/// is the one its session writes. A link or any other non-file never counts.
pub fn in_folder(folder: &Path, session: &str) -> Option<(PathBuf, std::fs::Metadata)> {
    let plain = folder.join(format!("{session}.jsonl"));
    let packed = packed_name(&plain);
    [plain, packed].into_iter().find_map(|path| {
        let meta = std::fs::symlink_metadata(&path).ok()?;
        meta.file_type().is_file().then_some((path, meta))
    })
}

/// One project folder: its stamp when it was listed (none while it may still change under that stamp, so it is listed
/// again) and the sessions its files name (none when it does not list: then it is asked itself).
struct ProjectFolder {
    stamp: Option<FileStamp>,
    sessions: Option<HashSet<String>>,
}

type Projects = BTreeMap<OsString, Arc<ProjectFolder>>;

/// The `projects` trees looked in, by real path: the homes of many seats are links to one tree. A refresh costs one stat
/// a folder and lists again only the folders whose stamp moved.
static PROJECTS: Mutex<BTreeMap<PathBuf, Arc<Projects>>> = Mutex::new(BTreeMap::new());
/// Trees kept; past it all are dropped and read again.
const PROJECTS_MAX: usize = 64;
/// A pass that holds [`list_once`] for longer looks again: a session begun meanwhile is found.
const LISTED_FOR: Duration = Duration::from_secs(1);

/// What a [`list_once`] guard's thread has read since the guard began.
#[derive(Default)]
struct Look {
    /// Each home's `projects` path to its real one.
    real: HashMap<PathBuf, PathBuf>,
    /// Each real tree and when it was refreshed.
    trees: HashMap<PathBuf, (Instant, Arc<Projects>)>,
    /// Each sub-agent folder's files.
    agents: HashMap<PathBuf, (Instant, Rc<Vec<AgentFile>>)>,
}

thread_local! {
    static LOOK: RefCell<Option<Look>> = const { RefCell::new(None) };
}

/// Ends the look [`list_once`] began; one taken inside another ends nothing.
pub struct ListOnce {
    inner: bool,
    /// The look is its thread's own.
    _thread: PhantomData<*const ()>,
}

impl Drop for ListOnce {
    fn drop(&mut self) {
        if !self.inner {
            LOOK.set(None);
        }
    }
}

/// Until the guard drops, this thread refreshes each tree of project folders once ([`newest_transcript`]) and lists
/// each sub-agent folder once ([`agent_files`]). For a pass that asks for every seat: asked one by one, each of a
/// pass's 66 questions cost two stats in each of 958 folders.
pub fn list_once() -> ListOnce {
    let inner = LOOK.with_borrow_mut(|look| {
        let inner = look.is_some();
        look.get_or_insert_default();
        inner
    });
    ListOnce { inner, _thread: PhantomData }
}

fn sessions_in(folder: &Path) -> Option<HashSet<String>> {
    let mut held = HashSet::new();
    for entry in std::fs::read_dir(folder).ok()? {
        held.extend(entry.ok()?.file_name().to_str().and_then(stem).map(str::to_owned));
    }
    Some(held)
}

/// The tree at `real` as it stands now. No lock is held while the folders are read.
fn refreshed(real: &Path) -> Option<Arc<Projects>> {
    let kept = || PROJECTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Ok(entries) = std::fs::read_dir(real) else {
        kept().remove(real);
        return None;
    };
    let before = kept().get(real).cloned().unwrap_or_default();
    let mut tree = Projects::new();
    for entry in entries.flatten() {
        let (name, path) = (entry.file_name(), entry.path());
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let Some(meta) = std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_dir) else { continue };
        let stamp = FileStamp::from_meta(&meta);
        let folder = before.get(&name).filter(|folder| folder.stamp == Some(stamp)).cloned();
        let folder = folder.unwrap_or_else(|| Arc::new(ProjectFolder { stamp: stamp.settled().then_some(stamp), sessions: sessions_in(&path) }));
        tree.insert(name, folder);
    }
    let (tree, mut kept) = (Arc::new(tree), kept());
    if kept.len() >= PROJECTS_MAX && !kept.contains_key(real) {
        kept.clear();
    }
    kept.insert(real.to_path_buf(), tree.clone());
    Some(tree)
}

/// The folders under `projects` that hold a file of `session`'s name, by the caller's own path to them.
fn folders_of(projects: &Path, session: &str) -> Option<Vec<PathBuf>> {
    let real = LOOK.with_borrow(|look| look.as_ref()?.real.get(projects).cloned());
    let real = real.or_else(|| std::fs::canonicalize(projects).ok())?;
    let looked = LOOK.with_borrow(|look| look.as_ref()?.trees.get(&real).filter(|(at, _)| at.elapsed() < LISTED_FOR).map(|(_, tree)| tree.clone()));
    let tree = looked.or_else(|| refreshed(&real))?;
    LOOK.with_borrow_mut(|look| {
        if let Some(look) = look {
            look.trees.entry(real.clone()).and_modify(|held| if !Arc::ptr_eq(&held.1, &tree) { *held = (Instant::now(), tree.clone()) }).or_insert_with(|| (Instant::now(), tree.clone()));
            look.real.entry(projects.to_path_buf()).or_insert(real);
        }
    });
    let named = tree.iter().filter(|(_, folder)| folder.sessions.as_ref().is_none_or(|held| held.contains(session)));
    Some(named.map(|(name, _)| projects.join(name)).collect())
}

/// `transcripts.newest_transcript(home, session)`: the newest regular file `<home>/projects/*/<session>.jsonl`, or its
/// packed twin ([`in_folder`]), by mtime; dot-folders and non-files (a link included) never count.
pub fn newest_transcript(home: &str, session: &str) -> Option<PathBuf> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for folder in folders_of(&Path::new(home).join("projects"), session)? {
        let Some((candidate, st)) = in_folder(&folder, session) else { continue };
        let mtime = st.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(best, _)| mtime > *best) {
            newest = Some((mtime, candidate));
        }
    }
    newest.map(|(_, path)| path)
}

/// One sub-agent's transcript: `agent-<id>.jsonl`, or its packed twin where no plain file is.
#[derive(Clone, Debug)]
pub struct AgentFile {
    pub id: String,
    pub path: PathBuf,
    /// The entry's own, never a link's target.
    pub meta: std::fs::Metadata,
}

/// The sub-agent transcripts in `folder`, by id. A file gone since it was listed is left out; `TimedOut` past `deadline`.
pub fn agent_files(folder: &Path, deadline: Option<Instant>) -> std::io::Result<Rc<Vec<AgentFile>>> {
    let held = LOOK.with_borrow(|look| look.as_ref()?.agents.get(folder).filter(|(at, _)| at.elapsed() < LISTED_FOR).map(|(_, files)| files.clone()));
    if let Some(files) = held {
        return Ok(files);
    }
    let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix("agent-").and_then(stem) else { continue };
        if !name.ends_with(".zst") || !by_id.contains_key(id) {
            by_id.insert(id.to_owned(), entry.path());
        }
    }
    let mut files = Vec::with_capacity(by_id.len());
    for (id, path) in by_id {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(ErrorKind::TimedOut.into());
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => files.push(AgentFile { id, path, meta }),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }
    let files = Rc::new(files);
    LOOK.with_borrow_mut(|look| {
        if let Some(look) = look {
            look.agents.insert(folder.to_path_buf(), (Instant::now(), files.clone()));
        }
    });
    Ok(files)
}

/// The Antigravity (`agy`) transcript for `session` under `home`:
/// `<home>/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript.jsonl`, regular file only.
pub fn agy_transcript(home: &str, session: &str) -> Option<PathBuf> {
    if !config_home(home) || !session_id(session) {
        return None;
    }
    let path = Path::new(home)
        .join(".gemini/antigravity-cli/brain")
        .join(session)
        .join(".system_generated/logs/transcript.jsonl");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    meta.file_type().is_file().then_some(path)
}

/// `newest_assistant_model`'s per-line test: the line decodes to an assistant row off the sidechain whose `message.model`
/// reads trimmed, non-empty and not `<synthetic>`, OR an Antigravity `PLANNER_RESPONSE` row whose `model` reads trimmed,
/// non-empty and not `<synthetic>`.
pub fn assistant_model(line: &str) -> Option<String> {
    if !line.contains("\"model\"") {
        return None;
    }
    let Value::Object(row) = crate::json::decode::<Value>(line.as_bytes()).ok()? else { return None };
    let model = match row.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            if row.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
                return None;
            }
            row.get("message")?.get("model")?.as_str()?.trim()
        }
        Some("PLANNER_RESPONSE") => row.get("model")?.as_str()?.trim(),
        _ => return None,
    };
    (!model.is_empty() && model != "<synthetic>").then(|| model.to_owned())
}

/// The model `session` last answered with, read from the last `tail_bytes` of its newest transcript under `home` (a
/// longer file's first partial line and an unterminated last line dropped). None when the home or the session id is not
/// one a transcript may be read under ([`config_home`], [`session_id`]), no transcript is there, or none of its tail's
/// main-chain assistant rows names a model.
pub fn served_model(home: &str, session: &str, tail_bytes: usize) -> Option<String> {
    served_model_matching(home, session, tail_bytes, |_| true)
}

struct TailModels {
    models: Vec<(String, u64)>,
    cursor_offset: u64,
    tail_probe: Vec<u8>,
}

/// Parse unique newest-first main-chain assistant models and their `line_start` offsets from complete
/// newline-terminated lines in `bytes` (starting at `base_offset`).
fn extract_tail_models(bytes: &[u8], base_offset: u64, drop_first_partial: bool) -> TailModels {
    let Some(last_nl) = bytes.iter().rposition(|&b| b == b'\n') else {
        return TailModels { models: Vec::new(), cursor_offset: base_offset, tail_probe: Vec::new() };
    };
    let complete_end = last_nl + 1;
    let start_rel = if drop_first_partial {
        bytes[..complete_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(complete_end, |p| p + 1)
    } else {
        0
    };
    let mut spans: Vec<(u64, &[u8])> = Vec::new();
    let mut pos = start_rel;
    while pos < complete_end {
        let nl = bytes[pos..complete_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(complete_end, |rel| pos + rel);
        spans.push((base_offset + pos as u64, &bytes[pos..nl]));
        pos = nl + 1;
    }
    let mut models: Vec<(String, u64)> = Vec::new();
    for (line_start, raw) in spans.into_iter().rev() {
        let text = String::from_utf8_lossy(raw);
        if let Some(model) = assistant_model(&text) {
            if !models.iter().any(|(m, _)| m == &model) {
                models.push((model, line_start));
            }
        }
    }
    let cursor_offset = base_offset + complete_end as u64;
    let probe_start = complete_end.saturating_sub(MODEL_MEMO_PROBE_BYTES);
    let tail_probe = bytes[probe_start..complete_end].to_vec();
    TailModels { models, cursor_offset, tail_probe }
}

fn try_incremental_model_update(
    path: &Path,
    stamp: FileStamp,
    tail: usize,
    prev_cursor: u64,
    prev_probe: &[u8],
    prev_models: &[(String, u64)],
) -> Option<TailModels> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = crate::fs::open_no_follow(path, &mut opts, true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || FileStamp::from_meta(&meta) != stamp {
        return None;
    }
    let probe_len = prev_probe.len();
    if probe_len == 0 || prev_cursor < probe_len as u64 || stamp.len <= prev_cursor {
        return None;
    }
    let mut check = vec![0u8; probe_len];
    file.read_exact_at(&mut check, prev_cursor - probe_len as u64).ok()?;
    if check != prev_probe {
        return None;
    }
    let delta_len = usize::try_from(stamp.len - prev_cursor).ok()?;
    let mut delta = vec![0u8; delta_len];
    file.read_exact_at(&mut delta, prev_cursor).ok()?;
    let TailModels { models: mut merged, cursor_offset: new_cursor, tail_probe: delta_probe } =
        extract_tail_models(&delta, prev_cursor, false);
    let new_begin = stamp.len.saturating_sub(tail as u64);
    for (model, line_start) in prev_models {
        if (new_begin == 0 || *line_start > new_begin) && !merged.iter().any(|(m, _)| m == model) {
            merged.push((model.clone(), *line_start));
        }
    }
    let new_probe = if new_cursor == prev_cursor {
        prev_probe.to_vec()
    } else if delta_probe.len() >= MODEL_MEMO_PROBE_BYTES || new_cursor <= MODEL_MEMO_PROBE_BYTES as u64 {
        delta_probe
    } else {
        let need_prev = MODEL_MEMO_PROBE_BYTES - delta_probe.len();
        let take_prev = prev_probe.len().min(need_prev);
        let mut combined = Vec::with_capacity(take_prev + delta_probe.len());
        combined.extend_from_slice(&prev_probe[prev_probe.len() - take_prev..]);
        combined.extend_from_slice(&delta_probe);
        combined
    };
    Some(TailModels { models: merged, cursor_offset: new_cursor, tail_probe: new_probe })
}

fn store_model_memo(key: (PathBuf, usize), stamp: FileStamp, cursor_offset: u64, tail_probe: Vec<u8>, models: Vec<(String, u64)>) {
    let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
    if memo.entries.len() >= MODEL_MEMO_CAP && !memo.entries.contains_key(&key) {
        let mut by_age: Vec<(u64, (PathBuf, usize))> = memo
            .entries
            .iter()
            .map(|(k, e)| (e.seq, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(s, _)| *s);
        let drop_n = by_age.len() / 2;
        for (_, old_key) in by_age.into_iter().take(drop_n) {
            memo.entries.remove(&old_key);
        }
    }
    let seq = memo.seq.wrapping_add(1);
    memo.seq = seq;
    memo.entries.insert(key, ModelMemoEntry { seq, stamp, cursor_offset, tail_probe, models });
}

/// Like [`served_model`], but skip any model rejected by `accepts` and keep looking within the same tail.
pub fn served_model_matching(home: &str, session: &str, tail_bytes: usize, accepts: impl FnMut(&str) -> bool) -> Option<String> {
    if !config_home(home) || !session_id(session) {
        return None;
    }
    let path = newest_transcript(home, session)?;
    served_model_in_file(path, tail_bytes, accepts)
}

/// Like [`served_model_matching`], for an Antigravity (`agy`) session transcript under `home`.
pub fn served_model_matching_agy(home: &str, session: &str, tail_bytes: usize, accepts: impl FnMut(&str) -> bool) -> Option<String> {
    let path = agy_transcript(home, session)?;
    served_model_in_file(path, tail_bytes, accepts)
}

fn served_model_in_file(path: PathBuf, tail_bytes: usize, mut accepts: impl FnMut(&str) -> bool) -> Option<String> {
    let tail = tail_bytes.max(1);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = FileStamp::from_meta(&meta);
    let key = (path.clone(), tail);
    let incremental = {
        let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
        let seq = memo.seq.wrapping_add(1);
        memo.seq = seq;
        if let Some(entry) = memo.entries.get_mut(&key) {
            if entry.stamp == stamp {
                entry.seq = seq;
                return entry.models.iter().find(|(m, _)| accepts(m)).map(|(m, _)| m.clone());
            }
            if !is_packed(&path)
                && entry.stamp.dev == stamp.dev
                && entry.stamp.ino == stamp.ino
                && entry.cursor_offset > 0
                && !entry.tail_probe.is_empty()
                && stamp.len > entry.cursor_offset
                && stamp.len - entry.cursor_offset < tail as u64
            {
                Some((entry.cursor_offset, entry.tail_probe.clone(), entry.models.clone()))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((prev_cursor, prev_probe, prev_models)) = incremental {
        if let Some(TailModels { models, cursor_offset: new_cursor, tail_probe: new_probe }) =
            try_incremental_model_update(&path, stamp, tail, prev_cursor, &prev_probe, &prev_models)
        {
            let answer = models.iter().find(|(m, _)| accepts(m)).map(|(m, _)| m.clone());
            store_model_memo(key, stamp, new_cursor, new_probe, models);
            return answer;
        }
    }
    let (bytes, cut) = self::tail(&path, tail as u64).ok()?;
    let base_offset = if cut { stamp.len.saturating_sub(bytes.len() as u64) } else { 0 };
    let TailModels { models, cursor_offset, tail_probe } = extract_tail_models(&bytes, base_offset, cut);
    let answer = models.iter().find(|(m, _)| accepts(m)).map(|(m, _)| m.clone());
    let (stored_cursor, stored_probe) = if is_packed(&path) { (0, Vec::new()) } else { (cursor_offset, tail_probe) };
    store_model_memo(key, stamp, stored_cursor, stored_probe, models);
    answer
}

/// The sample immediately before a carry's cut. A trailing partial record can extend the sample.
pub const MANIFEST_CUT_BYTES: u64 = 4096;
/// Capture refuses a longer sample even if the caller has a larger scan budget.
pub const MAX_ANCHOR_BYTES: u64 = 1 << 20;

/// Capture and both readers bind the same bytes, including the newline before a partial record.
pub fn manifest_cut_start(cut: u64, offset: u64) -> u64 {
    cut.saturating_sub(MANIFEST_CUT_BYTES).min(offset.saturating_sub(1))
}

/// A file may have been rewritten in place since capture, even at the same inode and length.
pub fn manifest_cut_matches(start: u64, offset: u64, anchor: &[u8], expected: Option<&str>) -> bool {
    let line_start = start + anchor.iter().rposition(|b| *b == b'\n').map_or(0, |p| p as u64 + 1);
    offset == line_start && expected.is_some_and(|digest| crate::crypto::sha256_hex(anchor) == digest)
}

/// The bytes a transcript line must hold to be a compact boundary: a reader tests it before decoding the line.
pub const BOUNDARY_NEEDLE: &str = "\"compact_boundary\"";

/// A transcript record's own `timestamp` (ISO 8601 as Claude Code writes it, milliseconds included) as UTC epoch seconds.
pub fn record_epoch(rec: &serde_json::Map<String, Value>) -> Option<f64> {
    let ts = rec.get("timestamp").and_then(Value::as_str)?.trim();
    crate::time::UtcTimestamp::parse_rfc3339(ts)
        .or_else(|| crate::time::UtcTimestamp::parse_iso_utc(ts))
        .map(crate::time::UtcTimestamp::as_unix_f64)
}

/// The compaction a record marks: `Some(at)` for a `system`/`compact_boundary` record (its own time, None when it
/// states none that reads), None for any other record. Powercompact's carry (`fleetd-hooks` attach `since`) and the
/// stack's memory layer (`fleetd-bones` needs `read_memory`) count a fold by this one test.
pub fn compact_boundary(rec: &serde_json::Map<String, Value>) -> Option<Option<f64>> {
    (rec.get("type").and_then(Value::as_str) == Some("system")
        && rec.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
    .then(|| record_epoch(rec))
}

/// Open a transcript, following final links to a regular file while refusing FIFOs, devices, directories and link loops
/// without blocking.
pub fn open(transcript: impl AsRef<Path>) -> std::io::Result<File> {
    open_own(&crate::fs::shared_target(transcript.as_ref())?)
}

/// [`open`], refusing a final link. A transcript that is packed, in part or whole ([`Source`]), opens as its plain bytes in a
/// file of its own that has no name, so a caller seeks and stats it as the transcript it was.
pub fn open_own(path: &Path) -> std::io::Result<File> {
    match Source::of(path)? {
        Source::Plain(plain) => open_regular(&plain),
        packed => unpacked(&packed),
    }
}

/// The last `max` bytes of a transcript and whether it was cut, as [`crate::fs::read_no_follow`]'s tail read answers them.
pub fn tail(path: &Path, max: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let plain = plain_name(path);
    if std::fs::symlink_metadata(&plain).is_ok_and(|m| m.is_file() && m.len() > max) && !tail_is_packed(&plain, true) {
        return tail_window(&plain, max).and_then(|hit| {
            hit.map(|(bytes, stamp)| (bytes, stamp.len > max))
                .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "transcript is not a regular file"))
        });
    }
    tail_and_length(path, max).map(|(held, length)| (held, length > max))
}

/// Stream a transcript's decoded bytes (plain, packed `.jsonl.zst`, or joined) in bounded 64 KiB
/// chunks without buffering a multi-MiB tail or inserting into `PACKED_TAIL_CACHE`.
/// Calls `on_chunk(offset, chunk)` for each chunk read and returns the total decoded byte length.
pub fn stream_chunks(path: &Path, mut on_chunk: impl FnMut(u64, &[u8])) -> std::io::Result<u64> {
    let source = Source::of(path)?;
    let mut reader = source.reader()?;
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        on_chunk(total, &buf[..n]);
        total = total.saturating_add(n as u64);
    }
}

/// The last `max` bytes of a transcript and how many it holds in all. A packed one is decoded past, never written
/// out: with [`open_own`], a new front wrote every idle seat's packed session to the disk to read 256 KiB of each.
pub fn tail_and_length(path: &Path, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let plain = plain_name(path);
    let packed = packed_name(&plain);
    let before = packed_stamps(&plain, &packed);
    if let Some((ps, pls, _)) = before {
        let hit = {
            let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            cache.seq = cache.seq.wrapping_add(1);
            let seq = cache.seq;
            cache
                .entries
                .get_mut(&packed)
                .filter(|e| {
                    e.packed_stamp == ps
                        && e.plain_stamp == pls
                        && (e.window.len() as u64 >= max || e.window.len() as u64 == e.total_len)
                })
                .map(|e| {
                    e.seq = seq;
                    (Arc::clone(&e.window), e.total_len)
                })
        };
        if let Some((window, total_len)) = hit {
            let want = (max.min(total_len) as usize).min(window.len());
            return Ok((window[window.len() - want..].to_vec(), total_len));
        }
    }
    let source = Source::of(path)?;
    match &source {
        Source::Plain(plain_path) => {
            if before.is_some() {
                evict_packed_tail(&packed);
            }
            let mut file = open_regular(plain_path)?;
            let length = file.metadata()?.len();
            file.seek(SeekFrom::Start(length.saturating_sub(max)))?;
            let mut held = Vec::new();
            file.take(length.min(max)).read_to_end(&mut held)?;
            Ok((held, length))
        }
        Source::Packed(p) | Source::Joined(p, _) => {
            let decode_max = match before {
                Some((_, _, comp)) if max <= PACKED_TAIL_WINDOW_CAP && comp >= PACKED_LARGE_ZST_BYTES => {
                    max.max(PACKED_LARGE_MIN_STORE)
                }
                _ => max,
            };
            let (held, total_len) = match last(source.reader()?, decode_max) {
                Ok(v) => v,
                Err(e) => {
                    evict_packed_tail(p);
                    return Err(e);
                }
            };
            if let (Some((ps, pls, comp)), Some((aps, apls, _))) = (before, packed_stamps(&plain, p)) {
                if ps == aps && pls == apls {
                    let keep = held.len().min(PACKED_TAIL_WINDOW_CAP as usize);
                    let window = Arc::from(&held[held.len() - keep..]);
                    store_packed_tail(
                        p,
                        PackedTailEntry {
                            packed_stamp: ps,
                            plain_stamp: pls,
                            compressed_bytes: comp,
                            total_len,
                            window,
                            seq: 0,
                        },
                    );
                }
            }
            let want = (max.min(total_len) as usize).min(held.len());
            Ok((held[held.len() - want..].to_vec(), total_len))
        }
    }
}

/// The last `max` bytes of `source` and how many it held, holding at most those and one read (1 MiB) at a time.
fn last(mut source: impl Read, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    let (mut held, mut length) = (Vec::new(), 0);
    loop {
        let n = (&mut source).take((max as u64).clamp(1 << 16, 1 << 20)).read_to_end(&mut held)?;
        length += n as u64;
        if held.len() > max {
            held.drain(..held.len() - max);
        }
        if n == 0 {
            return Ok((held, length));
        }
    }
}

/// Whether some of a transcript's rows are packed, so that its plain file, if any, is not all of it.
pub fn partly_packed(path: &Path) -> bool {
    !matches!(Source::of(path), Ok(Source::Plain(_)))
}

/// Whether a tail read from the plain file at `plain` alone, `cut` at its start or not, misses packed rows. A cut one is the
/// transcript's own end whatever is packed beside it, unless the file is an unfinished copy of the packed one.
pub fn tail_is_packed(plain: &Path, cut: bool) -> bool {
    if !cut {
        return partly_packed(plain);
    }
    let packed = packed_name(plain);
    if !is_packed(&packed) || !std::fs::symlink_metadata(&packed).is_ok_and(|m| m.is_file()) {
        return false;
    }
    // The header alone settles it for a file as long as the packed one, which each restored session has.
    let short = || {
        let mut part = open_regular(plain)?;
        let whole = Unpack::open(&packed)?.stated().max(START_BYTES);
        Ok::<_, Error>(part.metadata()?.len() < whole && matches!(beside(&mut part, &packed)?, Beside::Short(_)))
    };
    short().unwrap_or(false) // fail-open-allow: the plain file answers for itself where the packed one does not read
}

/// The first `max` bytes of a transcript; a packed one is decoded no further than that.
pub fn head(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let source = Source::of(path)?;
    if let Source::Plain(plain) = &source {
        return crate::fs::read_head(plain, max);
    }
    let mut bytes = Vec::new();
    source.reader()?.take(max).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The first `head_max` and last `tail_max` plain bytes of a `.zst` transcript file, decoded in-process
/// up to `limit` decoded bytes without spawning a `zstd` child process or buffering the full file.
pub fn zst_head_and_tail(path: &Path, head_max: u64, tail_max: u64, limit: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut reader = Unpack::open(path)?.take(limit);
    let head_cap = usize::try_from(head_max).unwrap_or(usize::MAX);
    let tail_cap = usize::try_from(tail_max).unwrap_or(usize::MAX);
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if head.len() < head_cap {
            let take = chunk.len().min(head_cap - head.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if tail_cap > 0 {
            if chunk.len() >= tail_cap {
                tail.clear();
                tail.extend_from_slice(&chunk[chunk.len() - tail_cap..]);
            } else {
                tail.extend_from_slice(chunk);
                if tail.len() > tail_cap.saturating_mul(2) {
                    tail.drain(..tail.len() - tail_cap);
                }
            }
        }
    }
    if tail.len() > tail_cap {
        tail.drain(..tail.len() - tail_cap);
    }
    Ok((head, tail))
}

/// Put `session`'s plain transcript back whole ([`Source`]), and those of its sub-agents that are packed, for a reader that
/// finds them by their plain names. Ok(None) when the session's own is whole already, or none is there. The packed files stay. A plain
/// file takes the mtime and mode of the newest part it is made of, so the session is as old as it was. All of it under the
/// project folder's flock, so a cleaner at work there is waited for and what it removed is put back.
pub fn restore(home: &str, session: &str) -> std::io::Result<Option<PathBuf>> {
    let Some(found) = newest_transcript(home, session) else { return Ok(None) };
    let plain = plain_name(&found);
    let folder = File::open(plain.parent().unwrap_or(Path::new(".")))?;
    while let Err(why) = folder.lock() {
        if why.kind() != ErrorKind::Interrupted {
            return Err(why);
        }
    }
    let back = restore_held(&plain);
    // Said, not left to the close: a process another thread forks meanwhile holds a copy of the descriptor.
    let _ = folder.unlock();
    Ok(back?.then_some(plain))
}

/// [`restore`]'s work, its project folder locked.
fn restore_held(plain: &Path) -> std::io::Result<bool> {
    let back = put_back(plain)?;
    let mut folders = vec![plain.with_extension("").join("subagents")];
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries.map_err(|e| named(&folder, &e))?,
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() && is_packed(&entry.path()) {
                put_back(&plain_name(&entry.path()))?;
            }
        }
    }
    Ok(back)
}

/// No cleaner packs a file written within 14 days (its compress_after_days); a day less, so that one
/// that chose the file just now finds it marked. Younger files stay as they are: a new ctime makes `cv index` read them again.
const COLD: std::time::Duration = std::time::Duration::from_secs(13 * 86400);

/// Change the ctime of a whole plain file, and nothing else: a cleaner that chose it before this resume then leaves it. One
/// that cannot be marked (a link, another user's file) is none the cleaner takes.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn mark(plain: &Path) -> std::io::Result<()> {
    let file = open_regular(plain)?;
    let meta = file.metadata()?;
    if meta.modified()?.elapsed().is_ok_and(|age| age > COLD) {
        file.set_permissions(meta.permissions())?;
    }
    Ok(())
}

/// Make the file at `plain` whole; false when it was. It appears whole or not at all. A file that came meanwhile is never
/// written over, and what is appended to a part while its whole takes its place is carried over.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn put_back(plain: &Path) -> std::io::Result<bool> {
    let packed = packed_name(plain);
    // Twice: a file that came while its whole was made is judged as the part it is.
    for _ in 0..2 {
        let mut part = match std::fs::symlink_metadata(plain) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Ok(m) if !m.is_file() => return Ok(false),
            _ => Some(open_regular(plain)?),
        };
        let is_whole = !is_packed(&packed) || !std::fs::symlink_metadata(&packed).is_ok_and(|m| m.is_file());
        let held = match &mut part {
            _ if is_whole => Beside::Whole,
            None => Beside::Short(0),
            Some(part) => beside(part, &packed)?,
        };
        if matches!(held, Beside::Whole) {
            if part.is_some() {
                let _ = mark(plain);
            }
            return Ok(false);
        }
        let mut scratch = plain.as_os_str().to_owned();
        scratch.push(format!(".restoring-{}-{}", std::process::id(), next_scratch()));
        let scratch = PathBuf::from(scratch);
        let placed = make_whole(plain, &packed, part, &held, &scratch);
        let _ = std::fs::remove_file(&scratch);
        if placed.map_err(|e| named(&packed, &e))? {
            if let Some(folder) = plain.parent() {
                crate::fs::sync_dir(folder)?;
            }
            return Ok(true);
        }
    }
    Err(Error::new(ErrorKind::AlreadyExists, format!("{}: it came and went while its packed rows were put back", plain.display())))
}

/// [`put_back`]'s file, made under the name `scratch` and then given the name `plain`; false when a file came there that was
/// not when it began.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn make_whole(plain: &Path, packed: &Path, part: Option<File>, held: &Beside, scratch: &Path) -> std::io::Result<bool> {
    let meta = match &part {
        Some(part) => part.metadata()?,
        None => std::fs::symlink_metadata(packed)?,
    };
    // Appended to: once it has its name, its session may write to it while the last rows of the part are carried over.
    let mut file = std::fs::OpenOptions::new().append(true).create_new(true).mode(0o600).open(scratch)?;
    let newer = matches!(held, Beside::Newer);
    let mut older = Unpack::open(packed)?;
    older.end_row = newer;
    std::io::copy(&mut older, &mut file)?;
    let mut part = part;
    if let (true, Some(part)) = (newer, &mut part) {
        std::io::copy(part, &mut file)?;
    }
    file.set_permissions(meta.permissions())?;
    file.set_modified(meta.modified()?)?;
    file.sync_all()?;
    let Some(mut part) = part else {
        return match std::fs::hard_link(scratch, plain) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            linked => linked.map(|()| true),
        };
    };
    std::fs::rename(scratch, plain)?;
    let mut late = Vec::new();
    if let Beside::Short(copied) = held {
        part.seek(SeekFrom::Start(*copied))?;
        part.read_to_end(&mut late)?;
        let mut rest = Unpack::open(packed)?;
        std::io::copy(&mut rest.by_ref().take(*copied), &mut std::io::sink())?;
        if agree(&mut &late[..], &mut rest)?.is_some() {
            late.clear(); // its writer went on copying the packed rows, which are all there
        } else if older.last != b'\n' {
            late.insert(0, b'\n');
        }
    } else {
        part.read_to_end(&mut late)?;
    }
    if !late.is_empty() {
        std::io::Write::write_all(&mut file, &late)?; // in one write, so no row of the session comes between two halves of another
        file.sync_all()?;
    }
    Ok(true)
}

fn next_scratch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How much of the start of two files says whether one goes on from the other or holds the same rows.
const START_BYTES: u64 = 64 * 1024;

/// The files that hold a transcript's rows.
enum Source {
    /// One plain file, the packed one beside it (if any) an older copy of its start.
    Plain(PathBuf),
    /// One packed file: nothing plain is there, or no more than the packed one's own start.
    Packed(PathBuf),
    /// The packed older rows, then the plain newer ones: a session that went on after it was packed appends to its plain
    /// name, which begins a new file.
    Joined(PathBuf, PathBuf),
}

/// What a plain file is to the packed one beside it.
enum Beside {
    /// All of the transcript, the packed one an older copy of its start.
    Whole,
    /// An unfinished copy of the packed one: so many of its first bytes, and nothing else.
    Short(u64),
    /// The rows that came after the packed ones, or no row yet.
    Newer,
}

/// Judge `plain` by the packed file, and leave it at its start. Past [`START_BYTES`] it is read on only when it is shorter
/// than the packed one's header says that one is; a header that does not say, or a first frame of several, leaves it whole.
fn beside(plain: &mut File, packed: &Path) -> std::io::Result<Beside> {
    plain.seek(SeekFrom::Start(0))?;
    let mut newer = Vec::new();
    plain.by_ref().take(START_BYTES).read_to_end(&mut newer)?;
    let mut unpack = Unpack::open(packed)?;
    let stated = unpack.stated();
    let mut older = Vec::new();
    unpack.by_ref().take(START_BYTES).read_to_end(&mut older)?;
    let shared = newer.len().min(older.len());
    let held = if newer.is_empty() || newer[..shared] != older[..shared] {
        Beside::Newer
    } else if newer.len() < older.len() {
        Beside::Short(newer.len() as u64)
    } else if plain.metadata()?.len() < stated {
        agree(plain, &mut unpack)?.map_or(Beside::Whole, |more| Beside::Short(newer.len() as u64 + more))
    } else {
        Beside::Whole
    };
    plain.seek(SeekFrom::Start(0))?;
    Ok(held)
}

/// How many bytes `part` still holds, when `whole` goes on with the same ones; None when it does not.
fn agree(part: &mut impl Read, whole: &mut impl Read) -> std::io::Result<Option<u64>> {
    let (mut here, mut there, mut same) = (Vec::new(), Vec::new(), 0);
    loop {
        here.clear();
        there.clear();
        let n = part.by_ref().take(START_BYTES).read_to_end(&mut here)? as u64;
        if n == 0 {
            return Ok(Some(same));
        }
        whole.by_ref().take(n).read_to_end(&mut there)?;
        if here != there {
            return Ok(None);
        }
        same += n;
    }
}

impl Source {
    fn of(path: &Path) -> std::io::Result<Self> {
        let plain = plain_name(path);
        let packed = packed_name(&plain);
        let is_file = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
        let gone = std::fs::symlink_metadata(&plain).is_err_and(|e| e.kind() == ErrorKind::NotFound);
        if !is_packed(&packed) || !is_file(&packed) {
            return Ok(Self::Plain(if gone { path.to_path_buf() } else { plain }));
        }
        if gone {
            return Ok(Self::Packed(packed));
        }
        if !is_file(&plain) {
            return Ok(Self::Plain(plain));
        }
        Ok(match beside(&mut open_regular(&plain)?, &packed)? {
            Beside::Newer => Self::Joined(packed, plain),
            Beside::Short(_) => Self::Packed(packed),
            Beside::Whole => Self::Plain(plain),
        })
    }

    fn reader(&self) -> std::io::Result<Box<dyn Read>> {
        Ok(match self {
            Self::Plain(plain) => Box::new(open_regular(plain)?),
            Self::Packed(packed) => Box::new(Unpack::open(packed)?),
            Self::Joined(packed, plain) => {
                let mut older = Unpack::open(packed)?;
                older.end_row = true;
                Box::new(older.chain(open_regular(plain)?))
            }
        })
    }
}

fn open_regular(path: &Path) -> std::io::Result<File> {
    let file = crate::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "transcript is not a regular file"));
    }
    Ok(file)
}

/// The plain bytes of a transcript, in a file with no name.
fn unpacked(source: &Source) -> std::io::Result<File> {
    let (Source::Plain(beside) | Source::Packed(beside) | Source::Joined(beside, _)) = source;
    let mut file = nameless(beside)?;
    std::io::copy(&mut source.reader()?, &mut file)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// A scratch file with no name, on the disk that holds `beside`: the temp folder is memory on many hosts, and a transcript
/// can be a gigabyte. The temp folder serves where that disk makes no such file.
// writes: fleet's own
fn nameless(beside: &Path) -> std::io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).mode(0o600);
    #[cfg(target_os = "linux")]
    if let Some(file) = beside.parent().and_then(|dir| opts.clone().custom_flags(libc::O_TMPFILE).open(dir).ok()) {
        return Ok(file);
    }
    let scratch = std::env::temp_dir().join(format!("fleet-transcript-{}-{}", std::process::id(), next_scratch()));
    let file = opts.create_new(true).open(&scratch)?;
    std::fs::remove_file(&scratch)?;
    Ok(file)
}

fn named(path: &Path, why: &dyn std::fmt::Display) -> Error {
    Error::new(ErrorKind::InvalidData, format!("{}: {why}", path.display()))
}

/// XXH64 with seed 0 (the xxHash specification), whose low half ends a zstd frame that carries a checksum. The decoder reads
/// that number and leaves the comparing to its caller.
struct Sum {
    lanes: [u64; 4],
    /// Fed and not yet mixed in: less than one stripe of 32.
    held: Vec<u8>,
    length: u64,
}

const PRIMES: [u64; 5] = [0x9E37_79B1_85EB_CA87, 0xC2B2_AE3D_27D4_EB4F, 0x1656_67B1_9E37_79F9, 0x85EB_CA77_C2B2_AE63, 0x27D4_EB2F_1656_67C5];

impl Sum {
    fn new() -> Self {
        Sum { lanes: [PRIMES[0].wrapping_add(PRIMES[1]), PRIMES[1], 0, 0u64.wrapping_sub(PRIMES[0])], held: Vec::new(), length: 0 }
    }

    fn round(lane: u64, word: u64) -> u64 {
        lane.wrapping_add(word.wrapping_mul(PRIMES[1])).rotate_left(31).wrapping_mul(PRIMES[0])
    }

    fn mix(lanes: &mut [u64; 4], bytes: &[u8]) {
        for stripe in bytes.as_chunks::<8>().0.as_chunks::<4>().0 {
            for (lane, word) in lanes.iter_mut().zip(stripe) {
                *lane = Self::round(*lane, u64::from_le_bytes(*word));
            }
        }
    }

    fn feed(&mut self, mut bytes: &[u8]) {
        self.length += bytes.len() as u64;
        if !self.held.is_empty() {
            let (first, rest) = bytes.split_at(bytes.len().min(32 - self.held.len()));
            self.held.extend_from_slice(first);
            bytes = rest;
            if self.held.len() < 32 {
                return;
            }
            Self::mix(&mut self.lanes, &self.held);
            self.held.clear();
        }
        let (stripes, rest) = bytes.split_at(bytes.len() / 32 * 32);
        Self::mix(&mut self.lanes, stripes);
        self.held.extend_from_slice(rest);
    }

    fn low(&self) -> u32 {
        let [a, b, c, d] = self.lanes;
        let mut sum = if self.length < 32 { PRIMES[4] } else {
            let joined = [(a, 1), (b, 7), (c, 12), (d, 18)].iter().fold(0u64, |sum, (lane, by)| sum.wrapping_add(lane.rotate_left(*by)));
            self.lanes.iter().fold(joined, |sum, lane| (sum ^ Self::round(0, *lane)).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]))
        };
        sum = sum.wrapping_add(self.length);
        let (words, mut rest) = self.held.as_chunks::<8>();
        for word in words {
            sum = (sum ^ Self::round(0, u64::from_le_bytes(*word))).rotate_left(27).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]);
        }
        if let Some((half, last)) = rest.split_first_chunk::<4>() {
            sum = (sum ^ u64::from(u32::from_le_bytes(*half)).wrapping_mul(PRIMES[0])).rotate_left(23).wrapping_mul(PRIMES[1]).wrapping_add(PRIMES[2]);
            rest = last;
        }
        for byte in rest {
            sum = (sum ^ u64::from(*byte).wrapping_mul(PRIMES[4])).rotate_left(11).wrapping_mul(PRIMES[0]);
        }
        sum = (sum ^ sum >> 33).wrapping_mul(PRIMES[1]);
        sum = (sum ^ sum >> 29).wrapping_mul(PRIMES[2]);
        (sum ^ sum >> 32) as u32
    }
}

/// A packed transcript's plain bytes in order: every zstd frame the file holds, one after the other. A file that ends
/// inside a frame, holds anything else, or does not match the checksum a frame carries, is an error where the bytes stop.
struct Unpack {
    path: PathBuf,
    frame: Option<StreamingDecoder<BufReader<File>, FrameDecoder>>,
    /// Over the plain bytes of the frame at hand.
    sum: Sum,
    /// The last byte read.
    last: u8,
    /// Newer rows follow: a last row that was cut before its newline is given one, or the first newer row would be lost in it.
    end_row: bool,
}

/// The plain bytes of a zstd file of any name, to its end; a damaged or a cut one is an error where the bytes stop.
pub fn zst_reader(path: &Path) -> std::io::Result<impl Read> {
    Unpack::open(path)
}

impl Unpack {
    fn open(path: &Path) -> std::io::Result<Self> {
        let mut unpack = Unpack { path: path.to_path_buf(), frame: None, sum: Sum::new(), last: b'\n', end_row: false };
        unpack.next(BufReader::new(open_regular(path)?))?;
        Ok(unpack)
    }

    /// How many plain bytes the header of the frame at hand says it holds; 0 when it does not say.
    fn stated(&self) -> u64 {
        self.frame.as_ref().map_or(0, |frame| frame.decoder.content_size())
    }

    fn next(&mut self, source: BufReader<File>) -> std::io::Result<()> {
        self.frame = Some(StreamingDecoder::new(source).map_err(|e| self.damaged(&e))?);
        self.sum = Sum::new();
        Ok(())
    }

    fn damaged(&self, why: &dyn std::fmt::Display) -> Error {
        named(&self.path, &format!("its zstd bytes do not decode ({why})"))
    }
}

impl Read for Unpack {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(mut frame) = self.frame.take() {
            let n = frame.read(buf).map_err(|e| self.damaged(&e))?;
            if n > 0 || buf.is_empty() {
                self.sum.feed(&buf[..n]);
                self.last = if n > 0 { buf[n - 1] } else { self.last };
                self.frame = Some(frame);
                return Ok(n);
            }
            if frame.decoder.get_checksum_from_data().is_some_and(|said| said != self.sum.low()) {
                return Err(self.damaged(&"its checksum is another"));
            }
            let mut rest = frame.into_inner();
            if !rest.fill_buf()?.is_empty() {
                self.next(rest)?;
            }
        }
        if self.end_row && self.last != b'\n' && !buf.is_empty() {
            (buf[0], self.last) = (b'\n', b'\n');
            return Ok(1);
        }
        Ok(0)
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/test_transcript.rs"]
#[doc(hidden)]
mod test_transcript;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_transcript::{packed_test_session, stored_frame};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    /// A packed transcript is found, tailed, headed and judged as the plain file it was, whichever name is asked; once its
    /// plain file is back that one is read; cut, foreign and joined frames answer an error, an error and every byte.
    #[test]
    fn a_packed_transcript_answers_as_its_plain_file() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (root, plain) = (home.to_str().unwrap(), folder.join("s-1.jsonl"));
        let packed = folder.join("s-1.jsonl.zst");
        std::fs::write(&packed, session).unwrap();

        assert_eq!(newest_transcript(root, "s-1"), Some(packed.clone()));
        assert_eq!(served_model(root, "s-1", 4096).as_deref(), Some("claude-test-1"));
        let (whole, cut) = tail(&packed, u64::MAX).unwrap();
        assert!(!cut && whole.len() == 251_194 && whole.ends_with(b"}\n"));
        for name in [&packed, &plain] {
            assert_eq!(tail(name, 100).unwrap(), (whole[whole.len() - 100..].to_vec(), true));
            assert_eq!(head(name, 100).unwrap(), whole[..100]);
            assert_eq!(open(name).unwrap().metadata().unwrap().len(), whole.len() as u64);
        }

        assert_eq!(restore(root, "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        assert_eq!((restore(root, "s-1").unwrap(), newest_transcript(root, "s-1")), (None, Some(plain.clone())), "a plain file is never written over");
        assert_eq!(restore(root, "s-2").unwrap(), None);
        // One listing for a whole look finds what the folder-by-folder search finds, and ends with its guard.
        std::fs::create_dir_all(home.join("projects/-later")).unwrap();
        {
            let _listed = list_once();
            drop(list_once());
            assert_eq!([newest_transcript(root, "s-1"), newest_transcript(root, "s-2")], [Some(plain.clone()), None]);
        }
        let later = home.join("projects/-later/s-2.jsonl");
        std::fs::write(&later, session).unwrap();
        assert_eq!(newest_transcript(root, "s-2"), Some(later.clone()));
        // A home whose `projects` is a link to that tree answers by its own path, and a newer copy in another folder wins.
        let linked = home.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(home.join("projects"), linked.join("projects")).unwrap();
        assert_eq!(newest_transcript(linked.to_str().unwrap(), "s-2"), Some(linked.join("projects/-later/s-2.jsonl")));
        let newer = folder.join("s-2.jsonl");
        std::fs::write(&newer, "{}\n").unwrap();
        File::options().write(true).open(&newer).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(newest_transcript(root, "s-2"), Some(newer.clone()));
        std::fs::remove_file(&newer).unwrap();
        assert_eq!(newest_transcript(root, "s-2"), Some(later));

        std::fs::write(&packed, [session, session].concat()).unwrap();
        std::fs::remove_file(&plain).unwrap();
        assert_eq!(tail(&packed, u64::MAX).unwrap().0, [&whole[..], &whole[..]].concat());
        for (what, bytes) in [("cut", &session[..session.len() - 40]), ("foreign", &b"{}\n"[..]), ("empty", &b""[..]), ("a tail that is no frame", &[session, b"{}\n{}\n"].concat()[..])] {
            std::fs::write(&packed, bytes).unwrap();
            let why = tail(&packed, 100).unwrap_err().to_string();
            assert!(why.contains("zstd") && why.contains(packed.to_str().unwrap()), "{what}: {why}");
            assert!(restore(root, "s-1").is_err() && !plain.exists(), "{what}");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "{what}: a scratch file is left");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The other packed bytes here are made by the library that reads them. These the real program made (`zstd` 1.5.7,
    /// `zstd --no-check -19`, of the line below three times): a reader takes what a cleaner's zstd writes.
    #[test]
    fn a_frame_the_zstd_program_made_reads_as_its_text() {
        const MADE: &str = "28b52ffd600b00bd0100b2820910c0b70100b246bb2c8b145c55c110726ea0c6b3547e59bccd2da11ba8c4498d4fcbf0d7ba0c0400cec5049c0b68122a2c7132c7";
        let bytes: Vec<u8> = (0..MADE.len()).step_by(2).map(|i| u8::from_str_radix(&MADE[i..i + 2], 16).unwrap()).collect();
        let line = "the hinge was oiled, and the hinge was oiled again, and the hinge was oiled a third time\n";
        let packed = std::env::temp_dir().join(format!("fleet-transcript-program-{}.jsonl.zst", std::process::id()));
        std::fs::write(&packed, &bytes).unwrap();
        let read = tail(&packed, u64::MAX);
        std::fs::remove_file(&packed).unwrap();
        assert_eq!(read.unwrap(), (line.repeat(3).into_bytes(), false));
    }

    /// Each number is the last four bytes of a frame the zstd program made (1.5.7, `--check`) of so many bytes.
    #[test]
    fn a_frame_s_checksum_is_the_zstd_program_s() {
        for (length, said) in [(0, 0x51D8_E999), (3, 0x5A62_09AB), (31, 0xB1E7_22B7), (32, 0x31A8_C629), (45, 0xFD33_063B), (100_000, 0x053A_1729)] {
            let bytes: Vec<u8> = (0..length).map(|i: usize| (i * 7 % 251) as u8).collect();
            for step in [7, 1 << 16] {
                let mut sum = Sum::new();
                bytes.chunks(step).for_each(|part| sum.feed(part));
                assert_eq!(sum.low(), said, "{length} bytes, {step} at a time");
            }
        }
    }

    /// danger: lost-data: one byte changed on the disk still decodes, to other words. Without the checksum a reader gave
    /// them as the owner's, and a restore put them under the name a resume opens.
    #[test]
    fn a_packed_transcript_with_one_changed_byte_is_an_error_and_is_not_restored() {
        const MADE: &str = "28b52ffd0458e5010024037468652068696e676520776173206f696c65642c20616e642020616761696e2074686972642074696d6520627920416e6e0a02004285254ee618fe97fa0c";
        let mut bytes: Vec<u8> = (0..MADE.len()).step_by(2).map(|i| u8::from_str_radix(&MADE[i..i + 2], 16).unwrap()).collect();
        let (home, plain, packed) = project("changed");
        std::fs::write(&packed, &bytes).unwrap();
        assert!(tail(&packed, u64::MAX).unwrap().0.ends_with(b"a third time by Ann\n"));
        bytes[57] = b'B';
        std::fs::write(&packed, &bytes).unwrap();
        for read in [tail(&packed, u64::MAX).map(|_| ()), open(&packed).map(|_| ()), restore(home.to_str().unwrap(), "s-1").map(|_| ())] {
            let why = read.unwrap_err().to_string();
            assert!(why.contains("checksum") && why.contains(packed.to_str().unwrap()), "{why}");
        }
        assert!(!plain.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session that went on after it was packed has its newer rows alone in a fresh plain file. Every reader answers the
    /// older rows and the newer ones, by either name, and a restore makes the plain file whole.
    #[test]
    fn a_plain_file_that_went_on_beside_its_packed_one_never_hides_the_older_rows() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-joined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (root, plain, packed) = (home.to_str().unwrap(), folder.join("s-1.jsonl"), folder.join("s-1.jsonl.zst"));
        std::fs::write(&packed, session).unwrap();
        #[cfg(target_os = "linux")]
        {
            let wrote = || std::fs::read_to_string("/proc/thread-self/io").unwrap().lines().find_map(|l| l.strip_prefix("wchar: ")?.parse::<u64>().ok()).unwrap();
            let before = wrote();
            assert_eq!(tail(&packed, 100).unwrap().0.len(), 100);
            assert_eq!(wrote() - before, 0, "a tail writes no copy: a scratch would be as large as the transcript");
        }
        let old = tail(&packed, u64::MAX).unwrap().0;
        let newer = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"third order\"}}\n";
        std::fs::write(&plain, newer).unwrap();
        let whole = [&old[..], newer].concat();
        for name in [&plain, &packed] {
            let mut read = Vec::new();
            open(name).unwrap().read_to_end(&mut read).unwrap();
            assert!(read == whole, "{}: {} of {} bytes", name.display(), read.len(), whole.len());
            assert_eq!(tail(name, u64::MAX).unwrap(), (whole.clone(), false));
            assert_eq!(tail(name, 200).unwrap(), (whole[whole.len() - 200..].to_vec(), true));
            assert_eq!(head(name, 100).unwrap(), old[..100]);
        }
        assert_eq!(restore(root, "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        // Whole now, and growing: the packed one is an older copy of its start, and the plain file alone is read.
        std::fs::write(&plain, [&whole[..], newer].concat()).unwrap();
        assert_eq!(open(&plain).unwrap().metadata().unwrap().len(), (whole.len() + newer.len()) as u64);
        assert_eq!(restore(root, "s-1").unwrap(), None);
        assert_eq!(std::fs::read(&packed).unwrap(), session);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A newly opened 0-byte plain file beside its packed twin must classify as Joined so a restore copies and drains
    /// anything appended to that open descriptor instead of renaming over it as Packed.
    #[test]
    fn empty_plain_file_beside_packed_classifies_as_joined_not_packed() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-empty-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (plain, packed) = (folder.join("s-empty.jsonl"), folder.join("s-empty.jsonl.zst"));
        std::fs::write(&packed, session).unwrap();
        std::fs::write(&plain, b"").unwrap();
        assert!(
            matches!(Source::of(&plain).unwrap(), Source::Joined(..)),
            "0-byte plain file beside packed must classify as Joined so put_back drains writes to it"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `bytes` as one zstd frame of stored blocks, its header stating their length as the zstd program's does for a file.
    fn stated_frame(bytes: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x38];
        frame.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
        let blocks: Vec<&[u8]> = bytes.chunks(100_000).collect();
        for (i, block) in blocks.iter().enumerate() {
            let head = u32::try_from(block.len()).unwrap() << 3 | u32::from(i + 1 == blocks.len());
            frame.extend(&head.to_le_bytes()[..3]);
            frame.extend(*block);
        }
        frame
    }

    fn rows(count: usize) -> Vec<u8> {
        (0..count).map(|i| format!("{{\"row\":{i},\"pad\":\"{}\"}}\n", "x".repeat(80))).collect::<String>().into_bytes()
    }

    fn project(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let home = std::env::temp_dir().join(format!("fleet-transcript-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        (home, folder.join("s-1.jsonl"), folder.join("s-1.jsonl.zst"))
    }

    /// A session killed while it wrote leaves a last row with no newline. The first row after the packing is a row of its
    /// own in every reading and after a restore, never the end of the torn one, where no reader would find its words.
    #[test]
    fn a_torn_last_packed_row_never_takes_the_first_newer_row_with_it() {
        let (home, plain, packed) = project("torn");
        let (torn, newer) = (b"{\"row\":1}\n{\"row\":2,\"te", b"{\"row\":3}\n");
        std::fs::write(&packed, stated_frame(torn)).unwrap();
        std::fs::write(&plain, newer).unwrap();
        let whole = [&torn[..], b"\n", newer].concat();
        for name in [&plain, &packed] {
            assert_eq!(tail(name, u64::MAX).unwrap().0, whole);
            let mut read = Vec::new();
            open(name).unwrap().read_to_end(&mut read).unwrap();
            assert_eq!(read, whole);
        }
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An unfinished plain copy of a packed transcript, however long, hides none of its later rows: not from a short tail,
    /// not from a whole read, and a restore finishes it. A plain file that went another way after its start is left alone.
    #[test]
    fn an_unfinished_plain_copy_never_hides_the_packed_rows_after_it() {
        let (home, plain, packed) = project("short");
        let whole = rows(4000);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();
        for copied in [10_000, 200_000] {
            std::fs::write(&plain, &whole[..copied]).unwrap();
            assert!(partly_packed(&plain), "{copied}");
            for name in [&plain, &packed] {
                assert_eq!(tail(name, 100).unwrap(), (whole[whole.len() - 100..].to_vec(), true), "{copied}");
                assert_eq!(open(name).unwrap().metadata().unwrap().len(), whole.len() as u64, "{copied}");
            }
            assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), Some(plain.clone()), "{copied}");
            assert!(std::fs::read(&plain).unwrap() == whole, "{copied}");
        }
        let other = [&whole[..200_000], b"\n{\"row\":\"another\"}\n"].concat();
        std::fs::write(&plain, &other).unwrap();
        assert_eq!(tail(&plain, 100).unwrap().0, other[other.len() - 100..]);
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), None);
        assert!(std::fs::read(&plain).unwrap() == other);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Whatever the plain file held when a restore began (nothing, the packed one's own first rows, newer rows), a row its
    /// session appends while the whole is being made is in the restored file.
    #[test]
    fn a_row_appended_during_a_restore_is_never_lost() {
        let (home, plain, packed) = project("append");
        let whole = rows(200_000);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();
        let folder = plain.parent().unwrap().to_path_buf();
        let restoring = |folder: &Path| std::fs::read_dir(folder).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".restoring-"));
        let first_row = whole.iter().position(|b| *b == b'\n').unwrap() + 1;
        let newer = b"{\"row\":\"newer\"}\n";
        let said = b"{\"row\":\"said meanwhile\"}\n";
        for (what, begun) in [("empty", &b""[..]), ("the packed one's first row", &whole[..first_row]), ("a newer row", &newer[..])] {
            let landed = (0..50).any(|_| {
                std::fs::write(&plain, begun).unwrap();
                let resume = std::thread::spawn({
                    let root = home.to_str().unwrap().to_owned();
                    move || restore(&root, "s-1").unwrap()
                });
                // busy-loop-allow: the row must be written in the moment the restore still has its scratch; a rest misses it
                while !restoring(&folder) && !resume.is_finished() {
                    std::thread::yield_now();
                }
                File::options().append(true).open(&plain).unwrap().write_all(said).unwrap();
                // Its scratch still has its own name: the row went to the old file, before the whole one took its place.
                let before = restoring(&folder);
                assert_eq!(resume.join().unwrap(), Some(plain.clone()), "{what}");
                let mut want = whole.clone();
                if what == "a newer row" {
                    want.extend(newer);
                }
                want.extend(said);
                assert!(!before || std::fs::read(&plain).unwrap() == want, "{what}: the row said during the restore is not at the end");
                before
            });
            assert!(landed, "{what}: no row was appended during a restore");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A resumed session finds its sub-agents by their plain names too, a workflow run's among them.
    #[test]
    fn a_restore_brings_the_packed_sub_agents_back() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        let run = folder.join("s-1/subagents/workflows/wf_1");
        std::fs::create_dir_all(&run).unwrap();
        let agents = [folder.join("s-1/subagents/agent-a.jsonl"), run.join("agent-b.jsonl")];
        let root = home.to_str().unwrap();
        for main in ["s-1.jsonl.zst", "s-1.jsonl"] {
            let _ = std::fs::remove_file(folder.join("s-1.jsonl"));
            let bytes = if main.ends_with(".zst") { session } else { b"{}\n" };
            std::fs::write(folder.join(main), bytes).unwrap();
            for agent in &agents {
                let _ = std::fs::remove_file(agent);
                std::fs::write(packed_name(agent), session).unwrap();
            }
            restore(root, "s-1").unwrap();
            for agent in &agents {
                assert_eq!(std::fs::metadata(agent).unwrap().len(), 251_194, "{main}: {}", agent.display());
                assert!(packed_name(agent).exists(), "the packed one stays");
            }
            std::fs::remove_file(folder.join("s-1.jsonl.zst")).unwrap_or(());
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A cleaner removes a plain file under its project folder's flock. A restore waits for it and puts the file back, and
    /// one that found it whole changes its ctime, which the cleaner compares: whichever comes first, the session resumes.
    #[test]
    fn a_restore_and_a_cleaner_never_pass_each_other() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(folder.join("s-1/subagents")).unwrap();
        let (root, plain) = (home.to_str().unwrap().to_owned(), folder.join("s-1.jsonl"));
        std::fs::write(folder.join("s-1.jsonl.zst"), session).unwrap();
        std::fs::write(&plain, tail(&plain, u64::MAX).unwrap().0).unwrap();

        let held = File::open(&folder).unwrap();
        held.lock().unwrap();
        let resume = std::thread::spawn({
            let root = root.clone();
            move || restore(&root, "s-1").unwrap()
        });
        let inode = format!(":{} ", std::fs::metadata(&folder).unwrap().ino());
        let waits = || std::fs::read_to_string("/proc/locks").unwrap().lines().any(|l| l.contains("-> FLOCK") && l.contains(&inode));
        crate::testwait::until("the restore waits for the folder's lock", || resume.is_finished() || waits());
        assert!(!resume.is_finished(), "a restore went ahead while a cleaner held the project");
        std::fs::remove_file(&plain).unwrap();
        held.unlock().unwrap();
        assert_eq!(resume.join().unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::metadata(&plain).unwrap().len(), 251_194);

        let [never, agent] = ["a", "b"].map(|name| folder.join(format!("s-1/subagents/agent-{name}.jsonl")));
        for path in [&never, &agent] {
            std::fs::write(path, b"{}\n").unwrap();
        }
        std::fs::write(packed_name(&agent), stated_frame(b"{}\n")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86400);
        let stamps = || [&plain, &agent, &never].map(|path| {
            let meta = std::fs::metadata(path).unwrap();
            ((meta.ctime(), meta.ctime_nsec()), meta.modified().unwrap(), meta.mode())
        });
        for path in [&plain, &agent, &never] {
            File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
        }
        let before = stamps();
        let tick = home.join("tick");
        while std::fs::write(&tick, b"").is_ok_and(|()| std::fs::metadata(&tick).unwrap().ctime_nsec() == before[2].0.1) {}
        assert_eq!(restore(&root, "s-1").unwrap(), None);
        let after = stamps();
        assert_eq!(after[2], before[2], "a sub-agent's file that was never packed was touched, so its readers read it all again");
        for (was, now) in before.iter().zip(after).take(2) {
            assert!(now.0 > was.0, "a cleaner cannot tell that the session was resumed");
            assert_eq!((now.1, now.2), (was.1, was.2));
        }

        // A file no cleaner takes yet is left as it is: cv would read a marked one whole again.
        let young = std::time::SystemTime::now() - std::time::Duration::from_secs(12 * 86400);
        File::options().write(true).open(&agent).unwrap().set_modified(young).unwrap();
        let before = stamps();
        while std::fs::write(&tick, b"").is_ok_and(|()| std::fs::metadata(&tick).unwrap().ctime_nsec() == before[1].0.1) {}
        assert_eq!(restore(&root, "s-1").unwrap(), None);
        assert_eq!(stamps()[1], before[1], "a file of 12 days was marked");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: lost-data: a stale packed transcript tail cache would hide newly appended plain rows or rewritten .zst content, while missing cache hits re-decompress multi-hundred-MB .zst transcripts per call.
    #[test]
    fn packed_tail_and_length_caches_unchanged_zst_and_invalidates_on_change() {
        let (home, plain, packed) = project("packed-cache");
        let whole = rows(50_000);
        assert!(whole.len() > 4 * 1024 * 1024);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();

        let (t1, len1) = tail_and_length(&packed, 262_144).unwrap();
        assert_eq!(len1, whole.len() as u64);
        assert_eq!(t1, &whole[whole.len() - 262_144..]);

        #[cfg(target_os = "linux")]
        {
            let rchar = || {
                std::fs::read_to_string("/proc/thread-self/io")
                    .unwrap()
                    .lines()
                    .find_map(|l| l.strip_prefix("rchar: ")?.parse::<u64>().ok())
                    .unwrap()
            };
            let before = rchar();
            let (t2, len2) = tail_and_length(&packed, 262_144).unwrap();
            let (t3, cut3) = tail(&plain, 262_144).unwrap();
            let (t4, len4) = tail_and_length(&packed, 1 << 20).unwrap();
            let delta = rchar().saturating_sub(before);
            assert_eq!((t2, len2), (t1.clone(), len1));
            assert_eq!((t3, cut3), (t1, true));
            assert_eq!(len4, len1);
            assert_eq!(t4, &whole[whole.len() - (1 << 20)..]);
            assert!(
                delta < 16_384,
                "warm packed tail reads (256 KiB, plain alias, 1 MiB OBSERVED_TAIL) must not re-decompress the .zst; read {delta} B"
            );
        }

        let newer = b"{\"row\":\"joined-after-cache\"}\n";
        std::fs::write(&plain, newer).unwrap();
        let (tj, lenj) = tail_and_length(&packed, 256).unwrap();
        assert_eq!(lenj, whole.len() as u64 + newer.len() as u64);
        assert!(tj.ends_with(newer), "plain twin appended beside cached .zst must invalidate");

        std::fs::remove_file(&plain).unwrap();
        let smaller = rows(20);
        std::fs::write(&packed, stated_frame(&smaller)).unwrap();
        let (ts, lens) = tail_and_length(&packed, 262_144).unwrap();
        assert_eq!(lens, smaller.len() as u64);
        assert_eq!(ts, smaller);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: lost-data: the lane census and the planner census each read every live transcript's tail on a cold
    /// pass; the shared window must answer the second ask without touching the file, and an append must miss.
    #[cfg(target_os = "linux")]
    #[test]
    fn plain_tail_window_reads_a_changed_file_once() {
        let rchar = || {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("rchar: ")?.parse::<u64>().ok())
                .unwrap()
        };
        let (home, plain, _) = project("plain-tail");
        let whole = rows(20_000);
        assert!(whole.len() > 8192);
        std::fs::write(&plain, &whole).unwrap();

        let (t1, s1) = tail_window(&plain, 4096).unwrap().unwrap();
        assert_eq!(t1, whole[whole.len() - 4096..]);
        let before = rchar();
        let (t2, s2) = tail_window(&plain, 4096).unwrap().unwrap();
        let (t3, _) = tail_window(&plain, 1024).unwrap().unwrap();
        let (t4, cut4) = tail(&plain, 4096).unwrap();
        let delta = rchar().saturating_sub(before);
        assert_eq!((t2, s2), (t1.clone(), s1));
        assert_eq!(t3, whole[whole.len() - 1024..], "a smaller ask is a suffix of the held window");
        assert_eq!((t4, cut4), (t1, true), "tail() answers through the shared window");
        assert!(delta < 16_384, "warm plain tail asks must not re-read the file; read {delta} B");

        let mut grown = whole.clone();
        grown.extend_from_slice(b"{\"row\":\"appended\"}\n");
        std::fs::write(&plain, &grown).unwrap();
        let (t5, s5) = tail_window(&plain, 4096).unwrap().unwrap();
        assert_ne!(s5, s1, "an append moves the stamp");
        assert_eq!(t5, grown[grown.len() - 4096..]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn served_model_appends_read_only_delta_and_drop_aged_out_models() {
        use std::io::Write;
        let home = std::env::temp_dir().join(format!(
            "fleet-served-model-delta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let proj = home.join("projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let session = "11111111-2222-3333-4444-555555555555";
        let path = proj.join(format!("{session}.jsonl"));
        let pad = "p".repeat(1024);
        let mut init = String::new();
        for i in 0..260usize {
            let row = serde_json::json!({"type": "user", "seq": i, "pad": pad});
            init.push_str(&row.to_string());
            init.push('\n');
        }
        let first_asst = serde_json::json!({"type": "assistant", "message": {"model": "model-old"}});
        init.push_str(&first_asst.to_string());
        init.push('\n');
        std::fs::write(&path, &init).unwrap();

        let home_str = home.to_str().unwrap();
        assert_eq!(served_model(home_str, session, 262_144).as_deref(), Some("model-old"));

        let r0 = crate::proc::thread_read_bytes().expect("rchar");
        for i in 0..20usize {
            let mut f = File::options().append(true).open(&path).unwrap();
            let line = serde_json::json!({"type": "user", "turn": i, "text": "small append"});
            writeln!(f, "{line}").unwrap();
            f.flush().unwrap();
            assert_eq!(served_model(home_str, session, 262_144).as_deref(), Some("model-old"));
        }
        let append_rchar = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC served_model_20_appends] append_rchar={append_rchar}");
        assert!(
            append_rchar < 256 * 1024,
            "20 small appends must read O(delta) (< 256 KiB total), read {append_rchar} B"
        );

        // Appending a new assistant model must surface immediately.
        let mut f = File::options().append(true).open(&path).unwrap();
        writeln!(f, "{}", serde_json::json!({"type": "assistant", "message": {"model": "model-new"}})).unwrap();
        f.flush().unwrap();
        assert_eq!(served_model(home_str, session, 262_144).as_deref(), Some("model-new"));
        assert_eq!(
            served_model_matching(home_str, session, 262_144, |m| m != "model-new").as_deref(),
            Some("model-old")
        );

        // Pushing > 256 KiB of non-assistant rows must age out earlier models from the 256 KiB tail.
        for i in 0..270usize {
            let line = serde_json::json!({"type": "user", "flush": i, "pad": pad});
            writeln!(f, "{line}").unwrap();
        }
        f.flush().unwrap();
        assert_eq!(served_model(home_str, session, 262_144), None);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unified_tail_cache_bounds_lru_entry_cap_and_idle_eviction() {
        let mk = |bytes: Vec<u8>, now: Instant| TailEntry {
            dev: 1, ino: 1, size: bytes.len() as u64, file_start: 0, mtime_ns: 1, ctime_ns: 1,
            settled_proof: true, last_access: now, bytes: Arc::new(bytes),
        };
        let mut tc = TailCache::default();
        let t0 = Instant::now();
        let hot = PathBuf::from("/tmp/hot.jsonl");
        let cold1 = PathBuf::from("/tmp/cold-1.jsonl");
        let cold2 = PathBuf::from("/tmp/cold-2.jsonl");
        let idle = Some(Duration::from_secs(180));
        tc.put(hot.clone(), mk(vec![b'h'; 4_000], t0), 10_000, idle, true, t0);
        tc.put(cold1.clone(), mk(vec![b'a'; 4_000], t0), 10_000, idle, true, t0);
        assert!(tc.touch_and_clone(&hot, 10_000, idle, true, t0).is_some());
        tc.put(cold2.clone(), mk(vec![b'b'; 4_000], t0), 10_000, idle, true, t0);
        assert!(tc.total_bytes <= 10_000 && tc.entries.contains_key(&hot) && !tc.entries.contains_key(&cold1));
        // Giant entry (> budget/2) is refused without evicting hot entries.
        tc.put(PathBuf::from("/tmp/giant.jsonl"), mk(vec![b'g'; 6_000], t0), 10_000, idle, true, t0);
        assert!(tc.entries.contains_key(&hot) && !tc.entries.contains_key(Path::new("/tmp/giant.jsonl")));
        // Budget shrink trims immediately on touch.
        assert!(tc.touch_and_clone(&hot, 5_000, idle, true, t0).is_some());
        assert!(tc.total_bytes <= 5_000);
        // Idle eviction drops stale entries and respects None (0 s) rollback.
        let t_idle = t0 + PLAIN_TAIL_IDLE + Duration::from_secs(1);
        tc.prune_idle(t_idle, Some(PLAIN_TAIL_IDLE), false);
        assert_eq!((tc.entries.len(), tc.total_bytes), (0, 0));
        tc.put(hot.clone(), mk(vec![b'h'; 4_000], t0), 10_000, None, true, t0);
        tc.prune_idle(t0 + Duration::from_secs(86_400), tc.last_idle, false);
        assert_eq!((tc.entries.len(), tc.total_bytes), (1, 4_000));

        // Exact-capacity guarantee across small, capped, and appended reads.
        let (home, plain, _) = project("exact-cap");
        std::fs::write(&plain, vec![b'a'; 50_000]).unwrap();
        let r1 = read_tail_with(&plain, 65_536, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, idle).unwrap();
        assert_eq!(r1.bytes.capacity(), 50_000);
        std::fs::write(&plain, vec![b'b'; 128 * 1024]).unwrap();
        let r2 = read_tail_with(&plain, 65_536, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, idle).unwrap();
        assert_eq!(r2.bytes.capacity(), 65_536);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn warm_span_covers_the_asked_span_from_the_warm_window() {
        let (home, plain, _) = project("warm-span");
        let body = rows(4_000);
        std::fs::write(&plain, &body).unwrap();
        let size = std::fs::metadata(&plain).unwrap().len();
        let meta = std::fs::metadata(&plain).unwrap();
        let id = (meta.dev(), meta.ino());
        // Nothing warm yet: the caller reads the file itself.
        assert!(warm_span(&plain, id, 0, size).is_none());
        // Another reader holds the last 128 KiB.
        read_tail_with(&plain, 128 << 10, DEFAULT_HOLD_BYTES, DEFAULT_VERIFY_BYTES, None).unwrap();
        let fs = size - (128 << 10);
        // A span inside the window: no gap, warm bytes are the file's own.
        let (start, end) = (size - 40_000, size - 1_000);
        let span = warm_span(&plain, id, start, end).expect("span inside the window");
        assert_eq!(span.gap(), 0);
        assert_eq!(span.warm(), &body[start as usize..end as usize]);
        // A span reaching before the window: the file's own `[start..fs)` is the gap, warm covers `[fs..end)`.
        let start2 = fs - 10_000;
        let span2 = warm_span(&plain, id, start2, end).expect("span past the window's start");
        assert_eq!(span2.gap(), fs - start2);
        assert_eq!(span2.warm(), &body[fs as usize..end as usize]);
        // Past the window's end or the file's end, or another file's id: None.
        assert!(warm_span(&plain, id, end, size + 1).is_none());
        assert!(warm_span(&plain, (id.0, id.1 + 1), start, end).is_none());
        assert!(warm_span(&plain, id, size, size).is_none());
        let _ = std::fs::remove_dir_all(&home);
    }
}
