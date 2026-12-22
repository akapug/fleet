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
const CACHE_MAX_ENTRIES: usize = 4096;
/// Heap bytes the cache may hold across all entries (counted as path + bytes + overhead).
const CACHE_MAX_BYTES: usize = 64 << 20;
/// One entry's ceiling: the largest tail slice a reader asks for today is the land phases window
/// (`land.phases.run_tail_bytes`, 8 MiB shipped), so an 8 MiB tail plus its path fits.
const CACHE_MAX_ITEM_BYTES: usize = 16 << 20;

/// `(dev, ino, size, mtime_ns, ctime_ns)` of one file — `fleetd_infra::tail::StatKey`'s shape.
type FileStamp = (u64, u64, u64, i128, i128);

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

/// The stamp of `meta` and whether it has settled past [`RACY_NS`]; `None` stamp fields overflow to 0.
fn meta_stamp(meta: &fs::Metadata) -> (FileStamp, bool) {
    let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
    let ctime_ns = meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128;
    let now_ns = crate::time::unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - mtime_ns.max(ctime_ns) > i128::from(RACY_NS));
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns), settled)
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

    /// This thread's read bytes so far (`/proc/thread-self/io` `rchar`), the fleet read-rate teeth' measure.
    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        let raw = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    /// Shift this thread's settle clock past the 2 s racy-clean window so the fixture's stamp is trusted without sleeping.
    fn settle() -> crate::time::TestClockGuard {
        crate::time::advance_test_clock(Duration::from_secs(5))
    }

    #[test]
    fn an_unchanged_whole_file_reads_zero_bytes_the_second_time() {
        let s = Scratch::new("whole");
        let path = s.path("doc.json");
        let body = vec![b'x'; 300 << 10];
        fs::write(&path, &body).unwrap();
        let _clk = settle();

        let first = read_bounded(&path, 1 << 20).expect("first read");
        assert_eq!(&*first, &body[..]);
        #[cfg(target_os = "linux")]
        let before = thread_rchar();
        let second = read_bounded(&path, 1 << 20).expect("second read");
        assert!(Arc::ptr_eq(&first, &second), "the held bytes answer, not a re-read");
        #[cfg(target_os = "linux")]
        {
            let delta = thread_rchar() - before;
            assert!(delta < 4096, "an unchanged file's second read moved {delta} rchar bytes");
        }

        // A rewrite moves the stamp: the next read pays the file again and sees the new bytes.
        // Bump mtime explicitly so same-size rewrites inside one coarse kernel tick still change the stamp.
        let grown = vec![b'y'; 300 << 10];
        fs::write(&path, &grown).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(1)).unwrap();
        drop(f);
        let third = read_bounded(&path, 1 << 20).expect("third read");
        assert_eq!(&*third, &grown[..]);
    }

    #[test]
    fn an_unchanged_tail_reads_zero_and_an_append_stays_within_the_window() {
        let s = Scratch::new("tail");
        let path = s.path("runs.jsonl");
        let head = vec![b'r'; 256 << 10];
        fs::write(&path, &head).unwrap();
        let _clk = settle();

        let cap = 64 << 10;
        let (first, start) = read_tail(&path, cap).expect("first tail");
        assert_eq!(start, (head.len() - cap as usize) as u64);
        assert_eq!(first.len(), cap as usize);

        #[cfg(target_os = "linux")]
        let before = thread_rchar();
        let (again, again_start) = read_tail(&path, cap).expect("second tail");
        assert_eq!(again_start, start);
        assert!(Arc::ptr_eq(&first, &again), "the held tail answers, not a re-read");
        #[cfg(target_os = "linux")]
        {
            let delta = thread_rchar() - before;
            assert!(delta < 4096, "an unchanged file's second tail read moved {delta} rchar bytes");
        }

        // Append one new line and let the stamp settle: the stamp moved, so the next tail read pays
        // the bounded window once — never the 256 KiB head — and answers the same last `cap` bytes
        // with the new row at its end; every read after that is 0 bytes again while it stands.
        let mut grown = head.clone();
        grown.extend_from_slice(b"{\"outcome\":\"pushed\"}\n");
        fs::write(&path, &grown).unwrap();
        #[cfg(target_os = "linux")]
        let before = thread_rchar();
        let (tail, tail_start) = read_tail(&path, cap).expect("tail after append");
        assert_eq!(tail_start, (grown.len() - cap as usize) as u64);
        #[cfg(target_os = "linux")]
        {
            let delta = thread_rchar() - before;
            assert!(delta < cap + 4096, "the append's tail read moved {delta} bytes, over the {cap}-byte window");
        }
        assert!(tail.ends_with(b"{\"outcome\":\"pushed\"}\n"), "the tail ends on the appended row");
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
}
