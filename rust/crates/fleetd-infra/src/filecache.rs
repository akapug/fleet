//! A stat-keyed, symlink-safe, racy-clean cache of whole and tail file reads (the gate-2 read-rate cure:
//! "hold by stamp, or read only the growth, with the helpers that are there").
//!
//! A caller that reads the same ledger or document on every pass pays the file's bytes every time even when
//! nothing wrote it. [`read_bounded`] and [`read_tail`] stat the path first and serve the last read's bytes
//! while the stat still matches — one `lstat` per call, zero read bytes — and re-read only when dev, inode,
//! size, mtime or ctime moved. The stamp is trusted only once the file has settled past [`RACY_NS`] (git's
//! racy-clean rule, the same window `fleetd-chat`'s `statkey` and `fleetd-console`'s backing cache hold), so
//! two writes inside one timestamp tick can never leave a stale copy held; a file inside the window reads
//! through uncached, exactly as before.
//!
//! The read itself keeps `fleetd_infra::fs::read_no_follow`'s guarantees: a no-follow open, a regular file
//! only, and the bound held on the bytes read. A file over an item's cache budget is still read and
//! answered — it is simply not held, so the next call pays the read again (never a wrong answer, only a
//! missed saving).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::hash::Hash;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default idle TTL for [`StatCache`] and other long-lived caches (10 min): an entry nobody asked for in 10 minutes goes.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(600);
const IDLE_SWEEP_STRIDE: Duration = Duration::from_secs(30);

const RACY_NS: i64 = 2_000_000_000;
/// The same racy window in unix seconds as an `f64`, for callers whose stamps are
/// `mtime + mtime_nsec * 1e-9` second values (the settings/override file-stamp checks across the crates).
/// An invariant of the stamp protocol, never a knob: a file touched inside git's racy-clean window
/// proves nothing about its contents, so no catalog key may move it.
pub const RACY_S: f64 = 2.0;
/// Distinct `(path, slice)` entries the cache holds; past it the least recently read goes.
/// Live hub hits >4096 small JSON files (panes, helper metas, custody records) while using <14 MiB of
/// the 64 MiB byte cap, so 16384 prevents entry-count eviction thrash under the same 64 MiB ceiling.
const CACHE_MAX_ENTRIES: usize = 16_384;
/// Heap bytes the cache may hold across all entries (counted as path + bytes + overhead).
const CACHE_MAX_BYTES: usize = 64 << 20;
/// One entry's ceiling: the largest tail slice a reader asks for today is the end of a landing's log
/// (fleetd-release release_follower.rs ARRIVALS_TAIL, 8 MiB), so an 8 MiB tail plus its path fits.
const CACHE_MAX_ITEM_BYTES: usize = 16 << 20;

/// Holds `entry` as the newest of at most `cap` (at least one): an older entry it stands in for (`same(old, &entry)`)
/// goes, then the oldest written. The one put of the small caches that keep a `Vec` in write order.
pub fn hold_newest<T>(held: &mut Vec<T>, cap: usize, entry: T, same: impl Fn(&T, &T) -> bool) {
    held.retain(|old| !same(old, &entry));
    held.drain(..(held.len() + 1).saturating_sub(cap.max(1)));
    held.push(entry);
}

/// A cached entry nobody asked for in this long goes; the heap census, which reads every cache, drops it (and never waits for its lock).
pub const IDLE: std::time::Duration = std::time::Duration::from_secs(600);

/// Moves the entry at `pos`, just read, to the newest end, for a cache of [`hold_newest`] that evicts the least read.
pub fn touch<T>(held: &mut Vec<T>, pos: usize) {
    if pos + 1 < held.len() {
        let hit = held.remove(pos);
        held.push(hit);
    }
}

/// What names one state of a file on disk: the one stamp every stat-keyed cache in the workspace compares.
/// `len` reads an older `size` key too: fleetd-tasks' `workgc-cache.json` wrote the length under that
/// name before the stamps were one (disk version 3), and a stamp written before must still read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    #[serde(alias = "size")]
    pub len: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl FileStamp {
    pub fn from_meta(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }

    /// The stamp of the regular file at `path` itself; None for a link, a folder or a file that does not stat.
    pub fn of_file(path: &Path) -> Option<Self> {
        let m = fs::symlink_metadata(path).ok()?;
        m.file_type().is_file().then(|| Self::from_meta(&m))
    }

    /// Cursor identity vector for [`crate::checkpoint::Cursor`].
    pub fn identity(&self) -> Vec<i64> {
        vec![self.dev as i64, self.ino as i64, self.len as i64, self.mtime, self.mtime_nsec, self.ctime, self.ctime_nsec]
    }

    /// Old enough past the racy window that a second write cannot have left it unchanged.
    pub fn settled(&self) -> bool {
        crate::time::unix_now_ns().is_some_and(|now| now - self.changed_ns() > i128::from(RACY_NS))
    }

    /// [`Self::settled`] against the caller's own reading of the clock, in unix seconds.
    pub fn settled_at(&self, now_s: f64) -> bool {
        now_s.is_finite() && now_s - self.changed_ns() as f64 * 1e-9 >= RACY_S
    }

    /// `mtime` as one nanosecond number since 1970: the seconds and nanosecond halves folded, in the one place
    /// they are folded. A caller whose stamps carry nanoseconds reads them through this, not by its own multiply.
    pub fn mtime_ns(&self) -> i128 {
        Self::fold_ns(self.mtime, self.mtime_nsec)
    }

    /// [`Self::mtime_ns`] over `ctime`.
    pub fn ctime_ns(&self) -> i128 {
        Self::fold_ns(self.ctime, self.ctime_nsec)
    }

    /// The later of its two times, in nanoseconds since 1970.
    pub fn changed_ns(&self) -> i128 {
        self.mtime_ns().max(self.ctime_ns())
    }

    /// Seconds and nanoseconds of one time folded into nanoseconds since 1970.
    fn fold_ns(s: i64, n: i64) -> i128 {
        i128::from(s) * 1_000_000_000 + i128::from(n)
    }
}

/// Head+tail byte fingerprint verifying that a growing append-only file kept its previously read prefix intact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendProbe {
    pub stamp: FileStamp,
    pub read_to: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

/// Classification of an opened regular file against a previously captured [`AppendProbe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeMatch {
    Unchanged,
    Append,
    Reset,
}

fn read_head_tail(file: &mut fs::File, read_to: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let n = (read_to as usize).min(AppendProbe::BYTES);
    if n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; n];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut head)?;
    if read_to <= AppendProbe::BYTES as u64 {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; n];
    file.seek(SeekFrom::Start(read_to - n as u64))?;
    file.read_exact(&mut tail)?;
    Ok((head, tail))
}

impl AppendProbe {
    const BYTES: usize = 64;

    /// Snapshot head+tail bytes of `[0..read_to]` on `file` beside `stamp`.
    pub fn capture(file: &mut fs::File, stamp: FileStamp, read_to: u64) -> io::Result<Self> {
        let (head, tail) = read_head_tail(file, read_to)?;
        Ok(Self { stamp, read_to, head, tail })
    }

    /// Snapshot head+tail bytes directly from an in-memory buffer already read/written at `stamp`.
    pub fn from_bytes(stamp: FileStamp, bytes: &[u8]) -> Self {
        let n = bytes.len().min(Self::BYTES);
        let head = bytes[..n].to_vec();
        let tail = bytes[bytes.len() - n..].to_vec();
        Self { stamp, read_to: bytes.len() as u64, head, tail }
    }

    /// True if `file` (at `post_stamp`) still holds the exact prefix `[0..self.read_to]` previously folded.
    pub fn prefix_matches(&self, file: &mut fs::File, post_stamp: FileStamp) -> bool {
        self.read_to > 0
            && self.stamp.dev == post_stamp.dev
            && self.stamp.ino == post_stamp.ino
            && post_stamp.len >= self.read_to
            && (post_stamp.len > self.read_to || post_stamp == self.stamp)
            && read_head_tail(file, self.read_to)
                .ok()
                .is_some_and(|(h, t)| h == self.head && t == self.tail)
    }

    /// Classify `file` (`post_stamp`) against this probe: unchanged, append-only growth, or reset.
    pub fn match_file(&self, file: &mut fs::File, post_stamp: FileStamp) -> ProbeMatch {
        if !self.prefix_matches(file, post_stamp) {
            return ProbeMatch::Reset;
        }
        if post_stamp.len == self.read_to {
            ProbeMatch::Unchanged
        } else {
            ProbeMatch::Append
        }
    }

    /// Re-verify `path` (no-follow) matches `expected_stamp` and both head and tail probe bytes (even inside the racy window).
    pub fn matches_exact(&self, path: &Path, expected_stamp: FileStamp) -> bool {
        let Ok(mut file) = crate::fs::open_no_follow(path, OpenOptions::new().read(true), true) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let post = FileStamp::from_meta(&meta);
        if post != expected_stamp || post != self.stamp || post.len != self.read_to {
            return false;
        }
        read_head_tail(&mut file, self.read_to)
            .ok()
            .is_some_and(|(h, t)| h == self.head && t == self.tail)
    }
}

/// Result of attempting an overlap-verified incremental tail read on an append-only regular file.
pub enum AppendDelta {
    /// Prefix verified: `buf[..probe_len]` matches `prev_probe`, `buf[probe_len..]` are the newly appended bytes.
    Delta { buf: Vec<u8>, probe_len: usize, stamp: FileStamp, settled: bool },
    /// Cannot advance incrementally (missing, rotated, truncated, probe mismatch, or concurrent edit).
    Fallback,
}

/// Read newly appended bytes past `prev_end`, verifying `prev_probe` immediately preceding `prev_end`
/// and confirming `path`'s stat still matches after the read.
pub fn read_append_delta(
    path: &Path,
    prev_stamp: FileStamp,
    prev_end: u64,
    prev_probe: &[u8],
) -> io::Result<AppendDelta> {
    let mut fh = match crate::fs::open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AppendDelta::Fallback),
        Err(e) => return Err(e),
    };
    let fmeta = fh.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if fmeta.dev() != prev_stamp.dev
        || fmeta.ino() != prev_stamp.ino
        || fmeta.len() <= prev_stamp.len
        || fmeta.len() < prev_end
    {
        return Ok(AppendDelta::Fallback);
    }
    let probe_len = prev_probe.len();
    let Some(read_start) = prev_end.checked_sub(probe_len as u64) else {
        return Ok(AppendDelta::Fallback);
    };
    let delta_total = fmeta.len().saturating_sub(read_start);
    let Ok(need) = usize::try_from(delta_total) else {
        return Ok(AppendDelta::Fallback);
    };
    if fh.seek(SeekFrom::Start(read_start)).is_err() {
        return Ok(AppendDelta::Fallback);
    }
    let mut buf = Vec::with_capacity(need);
    if fh.by_ref().take(delta_total).read_to_end(&mut buf).is_err()
        || buf.len() != need
        || &buf[..probe_len] != prev_probe
    {
        return Ok(AppendDelta::Fallback);
    }
    let (stamp, settled) = meta_stamp(&fmeta);
    if FileStamp::of_file(path) != Some(stamp) {
        return Ok(AppendDelta::Fallback);
    }
    Ok(AppendDelta::Delta { buf, probe_len, stamp, settled })
}

/// [`read_append_delta`] that answers a `Fallback` with one immediate retry: an append landing while
/// the first attempt read leaves the file changed under it — the transient `Fallback` a busy ledger
/// hits constantly — and the second try verifies the same committed prefix over the now-stable tail.
/// A `Fallback` that survives the retry is the real one (rotation, truncation, prefix rewrite).
pub fn read_append_delta_retry(
    path: &Path,
    prev_stamp: FileStamp,
    prev_end: u64,
    prev_probe: &[u8],
) -> io::Result<AppendDelta> {
    match read_append_delta(path, prev_stamp, prev_end, prev_probe)? {
        AppendDelta::Fallback => read_append_delta(path, prev_stamp, prev_end, prev_probe),
        delta => Ok(delta),
    }
}

pub fn json_value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.capacity(),
        Value::Array(items) => items
            .capacity()
            .saturating_mul(std::mem::size_of::<Value>())
            .saturating_add(items.iter().map(json_value_heap_bytes).fold(0usize, usize::saturating_add)),
        Value::Object(map) => json_map_heap_bytes(map),
    }
}

/// As [`json_value_heap_bytes`] for an object: each entry's key and value heap, with the pair's own size.
pub fn json_map_heap_bytes(map: &Map<String, Value>) -> usize {
    map.iter().fold(0usize, |acc, (k, v)| {
        acc.saturating_add(std::mem::size_of::<(String, Value)>() + 32)
            .saturating_add(k.capacity())
            .saturating_add(json_value_heap_bytes(v))
    })
}

/// Bounded LRU cache keyed by `K` with stat/stamp `S`, value `V`, optional byte budget, and idle eviction
/// (default [`DEFAULT_IDLE_TTL`] = 10 min).
pub struct StatCache<K, V, S = FileStamp> {
    cap: usize,
    max_bytes: Option<usize>,
    max_item_bytes: Option<usize>,
    idle_ttl: Duration,
    last_sweep: Instant,
    tick: u64,
    total_bytes: usize,
    entries: HashMap<K, (u64, Instant, S, usize, V)>,
}

impl<K, V, S> StatCache<K, V, S>
where
    K: Eq + Hash + Clone,
{
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            max_bytes: None,
            max_item_bytes: None,
            idle_ttl: DEFAULT_IDLE_TTL,
            last_sweep: Instant::now(),
            tick: 0,
            total_bytes: 0,
            entries: HashMap::new(),
        }
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    pub fn with_max_item_bytes(mut self, max_item_bytes: usize) -> Self {
        self.max_item_bytes = Some(max_item_bytes);
        self
    }

    /// Set the per-cache idle TTL: an entry nobody asked for in `ttl` goes (default
    /// [`DEFAULT_IDLE_TTL`] = 10 min). A cache whose entries are expensive to rebuild (a large prompt
    /// index) raises this so a seat paused past 10 minutes keeps its held bytes.
    pub fn with_idle_ttl(mut self, idle_ttl: Duration) -> Self {
        self.idle_ttl = idle_ttl;
        self
    }

    /// Evict entries untouched for at least the cache's idle TTL as of `now`, returning how many went.
    pub fn prune_idle(&mut self, now: Instant) -> usize {
        self.last_sweep = now;
        let before = self.entries.len();
        let mut total = 0usize;
        let idle_ttl = self.idle_ttl;
        self.entries.retain(|_, (_, at, _, b, _)| {
            let keep = now.saturating_duration_since(*at) < idle_ttl;
            if keep {
                total = total.saturating_add(*b);
            }
            keep
        });
        self.total_bytes = total;
        before - self.entries.len()
    }

    fn maybe_sweep(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_sweep) >= IDLE_SWEEP_STRIDE {
            self.prune_idle(now);
        }
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn get_if<Q: ?Sized + Hash + Eq>(&mut self, key: &Q, pred: impl FnOnce(&S, &V) -> bool) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let now = Instant::now();
        self.maybe_sweep(now);
        let idle_ttl = self.idle_ttl;
        if self.entries.get(key).is_some_and(|slot| now.saturating_duration_since(slot.1) >= idle_ttl) {
            self.remove(key);
            return None;
        }
        let next = self.tick.wrapping_add(1);
        let slot = self.entries.get_mut(key)?;
        if !pred(&slot.2, &slot.4) {
            return None;
        }
        self.tick = next;
        slot.0 = next;
        slot.1 = now;
        Some(&slot.4)
    }

    pub fn get_matching<Q: ?Sized + Hash + Eq>(&mut self, key: &Q, stamp: &S) -> Option<&V>
    where
        K: Borrow<Q>,
        S: PartialEq,
    {
        self.get_if(key, |s, _| s == stamp)
    }

    pub fn get_entry<Q: ?Sized + Hash + Eq>(&self, key: &Q) -> Option<(&S, &V)>
    where
        K: Borrow<Q>,
    {
        self.entries.get(key).map(|(_, _, s, _, v)| (s, v))
    }

    pub fn remove<Q: ?Sized + Hash + Eq>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let (_, _, _, old_bytes, val) = self.entries.remove(key)?;
        self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        Some(val)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&K, &S, &V) -> bool) {
        let mut total = 0usize;
        self.entries.retain(|k, (_, _, s, b, v)| {
            let ok = keep(k, s, v);
            if ok {
                total = total.saturating_add(*b);
            }
            ok
        });
        self.total_bytes = total;
    }

    pub fn put(&mut self, key: K, stamp: S, value: V, cost: usize) -> bool {
        let now = Instant::now();
        self.maybe_sweep(now);
        self.remove(&key);
        if self.max_item_bytes.is_some_and(|m| cost > m) || self.max_bytes.is_some_and(|m| cost > m) {
            return false;
        }
        while self.entries.len() >= self.cap
            || self.max_bytes.is_some_and(|m| self.total_bytes.saturating_add(cost) > m)
        {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, ..))| *t).map(|(k, _)| k.clone()) else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(cost);
        self.entries.insert(key, (self.tick, now, stamp, cost, value));
        true
    }
}

#[derive(Clone)]
struct AppendLogEntry<T> {
    path: PathBuf,
    probe: AppendProbe,
    state: T,
}

/// Bounded LRU cache for append-only logs holding a folded prefix `T` keyed by `(path, AppendProbe)`.
pub struct AppendLogCache<T> {
    cap: usize,
    entries: Mutex<Vec<AppendLogEntry<T>>>,
}

impl<T: Clone> AppendLogCache<T> {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), entries: Mutex::new(Vec::new()) }
    }

    /// Return the cached state if `path` is settled on disk and matches the cached stamp (zero file reads).
    pub fn settled_hit(&self, path: &Path) -> Option<T> {
        let stamp = FileStamp::of_file(path)?;
        if !stamp.settled() {
            return None;
        }
        let mut held = self.entries.lock().ok()?;
        let pos = held.iter().position(|e| e.path == path && e.probe.stamp == stamp)?;
        let state = held[pos].state.clone();
        touch(&mut held, pos);
        Some(state)
    }

    /// Resume from a verified prefix on an already-opened regular file (`post_stamp`):
    /// `Ok(state)` when the cached prefix already covers `post_stamp.len`, else `Err((state, read_to))`.
    pub fn resume_or_hit(&self, path: &Path, file: &mut fs::File, post_stamp: FileStamp) -> Result<T, (T, u64)>
    where
        T: Default,
    {
        let existing = self.entries.lock().ok().and_then(|mut held| {
            let pos = held.iter().position(|e| e.path == path)?;
            touch(&mut held, pos);
            held.last().cloned()
        });
        match existing {
            Some(entry) if entry.probe.prefix_matches(file, post_stamp) => {
                if post_stamp.len == entry.probe.read_to {
                    Ok(entry.state)
                } else {
                    Err((entry.state, entry.probe.read_to))
                }
            }
            _ => Err((T::default(), 0)),
        }
    }

    /// The state of the log at `path`, `each` folding in every whole line past the held prefix, in order. A last line not yet
    /// ended waits for its end; a line past the line bound is passed over.
    pub fn fold(&self, path: &Path, mut each: impl FnMut(&mut T, crate::lines::Line<'_>)) -> io::Result<T>
    where
        T: Default,
    {
        if let Some(state) = self.settled_hit(path) {
            return Ok(state);
        }
        let mut file = crate::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        let stamp = FileStamp::from_meta(&meta);
        let (mut state, mut read_to) = match self.resume_or_hit(path, &mut file, stamp) {
            Ok(state) => return Ok(state),
            Err(resume) => resume,
        };
        file.seek(SeekFrom::Start(read_to))?;
        crate::lines::Lines::new(&file, read_to).for_each(|line| {
            if line.terminated {
                read_to = line.at.saturating_add(line.len);
                if !line.over_long {
                    each(&mut state, line);
                }
            }
        })?;
        self.store(path, &mut file, stamp, read_to, state.clone());
        Ok(state)
    }

    /// Save the folded prefix `[0..read_to]` when `file` still matches `post_stamp` after scanning.
    pub fn store(&self, path: &Path, file: &mut fs::File, post_stamp: FileStamp, read_to: u64, state: T) {
        if read_to == 0 {
            return;
        }
        let Ok(end_meta) = file.metadata() else { return };
        if FileStamp::from_meta(&end_meta) != post_stamp {
            return;
        }
        if let Ok(probe) = AppendProbe::capture(file, post_stamp, read_to) {
            if let Ok(mut held) = self.entries.lock() {
                hold_newest(
                    &mut held,
                    self.cap,
                    AppendLogEntry { path: path.to_path_buf(), probe, state },
                    |a, b| a.path == b.path,
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Slice {
    /// The whole file, refused over `max_bytes` like `read_no_follow(.., tail = false)`.
    Whole,
    /// The last `max_bytes` of the file, with the byte offset the slice starts at.
    Tail(u64),
}

struct Entry {
    tick: u64,
    stamp: FileStamp,
    start: u64,
    bytes: Arc<[u8]>,
    approx_bytes: usize,
}

#[derive(Default)]
struct Cache {
    tick: u64,
    bytes: usize,
    entries: BTreeMap<(PathBuf, Slice), Entry>,
}

impl Cache {
    fn remove_key(&mut self, key: &(PathBuf, Slice)) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn insert(&mut self, key: (PathBuf, Slice), stamp: FileStamp, start: u64, bytes: Arc<[u8]>) {
        let approx_bytes = key.0.as_os_str().len().saturating_add(bytes.len()).saturating_add(96);
        if approx_bytes > CACHE_MAX_ITEM_BYTES || approx_bytes > CACHE_MAX_BYTES {
            return;
        }
        self.remove_key(&key);
        while self.entries.len() >= CACHE_MAX_ENTRIES || self.bytes.saturating_add(approx_bytes) > CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            self.remove_key(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.entries.insert(key, Entry { tick, stamp, start, bytes, approx_bytes });
    }
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| {
        Mutex::new(Cache::default())
    })
}

/// The stamp of `meta` and whether it has settled.
pub fn meta_stamp(meta: &fs::Metadata) -> (FileStamp, bool) {
    let stamp = FileStamp::from_meta(meta);
    (stamp, stamp.settled())
}

/// The settled stamp of `meta`, or `None` while it is inside the racy-clean window. The caller keeps its own
/// reading of the metadata (`symlink_metadata` or `metadata`) and any regular-file test it needs.
pub fn settled_stamp(meta: &fs::Metadata) -> Option<FileStamp> {
    let (stamp, settled) = meta_stamp(meta);
    settled.then_some(stamp)
}

/// The stamp of the regular file at `path` itself (never through a link) and whether it has settled.
pub fn settled_file(path: &Path) -> Option<(FileStamp, bool)> {
    FileStamp::of_file(path).map(|stamp| (stamp, stamp.settled()))
}

/// [`settled_file`] against the caller's own reading of the clock, in unix seconds.
pub fn settled_file_at(path: &Path, now_s: f64) -> Option<(FileStamp, bool)> {
    FileStamp::of_file(path).map(|stamp| (stamp, stamp.settled_at(now_s)))
}

/// The stamp of the file at `path` THROUGH any link that names it, or `None` when nothing is there; an unreadable
/// path is an `Err` the caller reads. Follows where [`FileStamp::of_file`] refuses: a reader of a path a seat or the
/// kernel itself links (/proc/<pid>/exe, a seat's `current` name) wants the target's stamp, and says so at its own
/// call. The key a cursor compares: equal stamps mean no change a reader could see.
pub fn stat_key(path: &Path) -> io::Result<Option<FileStamp>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(FileStamp::from_meta(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

/// The cached-or-fresh read behind both entry points: `pre` is the settled pre-stat (None: do not cache),
/// `slice` what to keep. Answers `(bytes, start)`; the caller maps errors.
fn read(path: &Path, max_bytes: u64, slice: Slice) -> io::Result<(Arc<[u8]>, u64)> {
    // Whole entries are shared across limits. Validate this caller's bound even on a hit.
    let check_len = |len: u64| {
        if slice == Slice::Whole && len > max_bytes {
            return Err(invalid(&format!("{len} bytes, over the {max_bytes}-byte bound")));
        }
        Ok(())
    };
    let key = (path.to_path_buf(), slice);
    let pre = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = meta_stamp(&meta);
            if settled {
                if let Ok(mut c) = cache().lock() {
                    let hit = c
                        .entries
                        .get(&key)
                        .filter(|entry| entry.stamp == stamp)
                        .map(|entry| (Arc::clone(&entry.bytes), entry.start));
                    if let Some((bytes, start)) = hit {
                        check_len(bytes.len() as u64)?;
                        c.tick = c.tick.wrapping_add(1);
                        let tick = c.tick;
                        if let Some(entry) = c.entries.get_mut(&key) {
                            entry.tick = tick;
                        }
                        return Ok((bytes, start));
                    }
                }
            }
            Some(stamp)
        }
        _ => {
            if let Ok(mut c) = cache().lock() {
                c.remove_key(&key);
            }
            None
        }
    };
    let mut file = crate::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
    let post_meta = file.metadata()?;
    if !post_meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let len = post_meta.len();
    check_len(len)?;
    let (start, want) = match slice {
        Slice::Whole => (0, len),
        Slice::Tail(cap) => {
            let start = len.saturating_sub(cap);
            (start, len - start)
        }
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(want.min(1 << 20)).unwrap_or(0));
    // The bound is held on the bytes read, not the stat: a Whole read takes at most `max_bytes + 1`
    // and errors past it (a file that grew after the stat is never a silent prefix); a Tail read takes
    // exactly its window, the newest bytes the stat saw.
    let take = match slice {
        Slice::Whole => max_bytes.saturating_add(1),
        Slice::Tail(_) => want,
    };
    file.take(take).read_to_end(&mut bytes)?;
    check_len(bytes.len() as u64)?;
    let arc: Arc<[u8]> = Arc::from(bytes);
    let (post_stamp, post_settled) = meta_stamp(&post_meta);
    if pre == Some(post_stamp) && post_settled {
        if let Ok(mut c) = cache().lock() {
            c.insert(key, post_stamp, start, Arc::clone(&arc));
        }
    }
    Ok((arc, start))
}

/// The whole file's bytes, shared (`Arc<[u8]>`), while its stat holds; `max_bytes` bounds the read
/// exactly as `read_no_follow(path, max_bytes, false)` does: over it is `InvalidData`, a missing file
/// `NotFound`, a link or non-file an error. An unchanged file's second call reads 0 bytes.
pub fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<Arc<[u8]>> {
    read(path, max_bytes, Slice::Whole).map(|(bytes, _)| bytes)
}

/// The last `max_bytes` of the file and the offset the slice starts at (0 when the file fit whole),
/// shared while its stat holds — `read_no_follow(path, max_bytes, true)`'s `(bytes, cut)` with
/// `start > 0` for `cut`. An unchanged file's second call reads 0 bytes.
pub fn read_tail(path: &Path, max_bytes: u64) -> io::Result<(Arc<[u8]>, u64)> {
    read(path, max_bytes, Slice::Tail(max_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "fleetd-filecache-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch");
            Self(dir)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Shift this thread's settle clock past the 2 s racy-clean window so the fixture's stamp is trusted without sleeping.
    fn settle() -> crate::time::TestClockGuard {
        crate::time::advance_test_clock(Duration::from_secs(5))
    }

    #[test]
    fn a_missing_file_is_not_found_and_a_symlink_is_refused() {
        let s = Scratch::new("edges");
        let missing = s.path("missing.json");
        assert_eq!(read_bounded(&missing, 1 << 20).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(read_tail(&missing, 1 << 10).unwrap_err().kind(), io::ErrorKind::NotFound);

        let real = s.path("real.json");
        fs::write(&real, b"{}").unwrap();
        let link = s.path("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_bounded(&link, 1 << 20).is_err(), "a symlinked final component refuses");
        assert!(read_tail(&link, 1 << 10).is_err());
    }

    #[test]
    fn over_bound_whole_and_oversize_tail_behave_like_read_no_follow() {
        let s = Scratch::new("bounds");
        let path = s.path("big.bin");
        fs::write(&path, vec![0u8; 100]).unwrap();
        let _clk = settle();
        assert_eq!(read_bounded(&path, 50).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // The shared whole-file entry must still honor each reader's own limit.
        let whole = read_bounded(&path, 100).expect("fits exactly");
        assert_eq!(read_bounded(&path, 50).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(Arc::ptr_eq(&whole, &read_bounded(&path, 101).unwrap()));
        let (tail, start) = read_tail(&path, 40).expect("tail");
        assert_eq!(start, 60);
        assert_eq!(tail.len(), 40);
        // A file that fits whole answers start 0.
        let (all, zero) = read_tail(&path, 100).expect("whole-as-tail");
        assert_eq!(zero, 0);
        assert_eq!(all.len(), 100);
    }

    /// evicting small JSON files on every sweep and re-reading them from disk.
    #[cfg(target_os = "linux")]
    #[test]
    fn filecache_holds_over_4096_small_files_within_byte_budget_without_eviction_thrash() {
        let s = Scratch::new("cap-16k");
        let n = 5000usize;
        let paths: Vec<PathBuf> = (0..n)
            .map(|i| {
                let p = s.path(&format!("f-{i:05}.json"));
                fs::write(&p, format!(r#"{{"i":{i},"pad":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}}"#)).unwrap();
                p
            })
            .collect();
        let _clk = settle();
        for p in &paths {
            let _ = read_bounded(p, 4096).unwrap();
        }
        let r0 = crate::proc::thread_read_bytes().expect("thread_read_bytes");
        for p in &paths {
            let _ = read_bounded(p, 4096).unwrap();
        }
        let rchar = crate::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(
            rchar < 4096,
            "second sweep over {n} tiny settled files read {rchar} B (expected < 4 KiB; eviction thrash reads ~254 KiB)"
        );
    }

    #[test]
    fn stat_cache_prunes_idle_entries_after_10m_ttl() {
        let mut cache = StatCache::new(16).with_max_bytes(4096);
        cache.put("a".to_string(), 1u64, "alpha", 128);
        assert_eq!((cache.len(), cache.total_bytes()), (1, 128));
        assert_eq!(cache.prune_idle(Instant::now() + DEFAULT_IDLE_TTL - Duration::from_secs(1)), 0);
        assert_eq!(cache.prune_idle(Instant::now() + DEFAULT_IDLE_TTL + Duration::from_secs(1)), 1);
        assert_eq!((cache.len(), cache.total_bytes()), (0, 0));
    }

    #[test]
    fn stat_cache_with_idle_ttl_keeps_entries_past_the_default_window() {
        let mut cache = StatCache::new(16).with_idle_ttl(Duration::from_secs(3600));
        cache.put("a".to_string(), 1u64, "alpha", 128);
        let now = Instant::now();
        // Past the default 10-min window but inside the 1-hour TTL: still held.
        assert_eq!(cache.prune_idle(now + DEFAULT_IDLE_TTL + Duration::from_secs(60)), 0);
        assert_eq!((cache.len(), cache.total_bytes()), (1, 128));
        // Past the raised TTL: gone.
        assert_eq!(cache.prune_idle(now + Duration::from_secs(3600) + Duration::from_secs(1)), 1);
        assert_eq!((cache.len(), cache.total_bytes()), (0, 0));
    }
}
