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

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Moves the entry at `pos`, just read, to the newest end, for a cache of [`hold_newest`] that evicts the least read.
pub fn touch<T>(held: &mut Vec<T>, pos: usize) {
    if pos + 1 < held.len() {
        let hit = held.remove(pos);
        held.push(hit);
    }
}

/// What names one state of a file on disk: the one stamp every stat-keyed cache in the workspace compares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppendProbe {
    pub stamp: FileStamp,
    pub read_to: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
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
        crate::heap::register(|| Some(vec![census()]));
        Mutex::new(Cache::default())
    })
}

/// The cache's heap-census reading (registered once, reported through `crate::heap::registered`).
pub fn census() -> crate::heap::Reading {
    use crate::heap::Reading;
    let r = Reading::new("infra.filecache", "filecache.rs:CACHE", "filecache bounds")
        .bound(CACHE_MAX_ENTRIES)
        .bound_bytes(CACHE_MAX_BYTES as u64);
    let Some(held) = CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| r.entries(c.entries.len()).bytes(c.bytes as u64))
}

/// The stamp of `meta` and whether it has settled.
pub fn meta_stamp(meta: &fs::Metadata) -> (FileStamp, bool) {
    let stamp = FileStamp::from_meta(meta);
    (stamp, stamp.settled())
}

/// The stamp of the regular file at `path` itself (never through a link) and whether it has settled.
pub fn settled_file(path: &Path) -> Option<(FileStamp, bool)> {
    FileStamp::of_file(path).map(|stamp| (stamp, stamp.settled()))
}

/// [`settled_file`] against the caller's own reading of the clock, in unix seconds.
pub fn settled_file_at(path: &Path, now_s: f64) -> Option<(FileStamp, bool)> {
    FileStamp::of_file(path).map(|stamp| (stamp, stamp.settled_at(now_s)))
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

    /// danger: stuck: live infra.filecache hit its 4096-entry cap at only ~13 MiB of its 64 MiB byte budget,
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
}
