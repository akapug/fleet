
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `(dev, ino, size, mtime_ns, ctime_ns)` of one file.
pub type Stamp = (u64, u64, u64, i64, i64);

const RACY_NS: i64 = 2_000_000_000;
const CACHE_CAP: usize = 4096;

/// The file's stamp, `None` when it is absent, non-regular/symlink, or changed inside the racy window.
pub fn settled(path: &Path) -> Option<Stamp> { settled_opt(path).flatten() }

fn settled_times(mtime_s: i64, mtime_ns: i64, ctime_s: i64, ctime_ns: i64, now_ns: i64) -> Option<(i64, i64)> {
    let m = mtime_s.checked_mul(1_000_000_000)?.checked_add(mtime_ns)?;
    let c = ctime_s.checked_mul(1_000_000_000)?.checked_add(ctime_ns)?;
    (i128::from(now_ns) - i128::from(m.max(c)) > i128::from(RACY_NS)).then_some((m, c))
}

/// The stamp of an absent file: no file a stat finds has inode 0, so it never equals a present file's.
pub const ABSENT: Stamp = (0, 0, 0, 0, 0);

/// [settled], with an absent file read as [ABSENT] (a reading that may be kept until the file appears), in one stat.
pub fn settled_or_absent(path: &Path) -> Option<Stamp> {
    settled_opt(path).map(|s| s.unwrap_or(ABSENT))
}

/// own-stamp: a checked ns fold, and Some(None) for a file that is not there
/// Settled existence + stamp of `path`:
/// - `Some(Some(stamp))` when `path` is a regular file (never following a symlink) settled past [`RACY_NS`],
/// - `Some(None)` when proven absent (`NotFound` on `symlink_metadata`),
/// - `None` when inside the racy window, a symlink/non-regular file, unreadable, or carrying an out-of-range timestamp (never cache).
pub fn settled_opt(path: &Path) -> Option<Option<Stamp>> {
    let st = match std::fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_file() => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        _ => return None,
    };
    let now = i64::try_from(fleetd_infra::time::unix_now_ns()?).ok()?;
    let (m, c) = settled_times(st.mtime(), st.mtime_nsec(), st.ctime(), st.ctime_nsec(), now)?;
    Some(Some((st.dev(), st.ino(), st.size(), m, c)))
}

/// own-stamp: the chat door's own key: dev, ino, size and both times as i128
/// Extract `(dev, ino, size, mtime_ns, ctime_ns)` from an already-read `Metadata`.
pub fn stamp_of(st: &fs::Metadata) -> Stamp {
    let mtime_ns = st.mtime() * 1_000_000_000 + st.mtime_nsec();
    let ctime_ns = st.ctime() * 1_000_000_000 + st.ctime_nsec();
    (st.dev(), st.ino(), st.size(), mtime_ns, ctime_ns)
}

/// own-stamp: a checked ns fold: None on overflow, which FileStamp cannot say
/// Checked version of [`stamp_of`]: returns `None` if an out-of-range mtime/ctime would overflow `i64`.
pub fn checked_stamp_of(st: &fs::Metadata) -> Option<Stamp> {
    let mtime_ns = st.mtime().checked_mul(1_000_000_000)?.checked_add(st.mtime_nsec())?;
    let ctime_ns = st.ctime().checked_mul(1_000_000_000)?.checked_add(st.ctime_nsec())?;
    Some((st.dev(), st.ino(), st.size(), mtime_ns, ctime_ns))
}

/// Whether `stamp` is older than the racy window (git's racy-clean rule).
pub fn is_settled(stamp: Stamp) -> bool {
    let Some(now) = fleetd_infra::time::unix_now_ns() else {
        return false;
    };
    now - i128::from(stamp.3.max(stamp.4)) > i128::from(RACY_NS)
}

const PROBE_BYTES: u64 = 64;

/// The first and last 64 bytes of the file's first `len`: whether what was folded up to there still stands.
pub(crate) fn file_probe(file: &fs::File, len: u64) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if len <= PROBE_BYTES * 2 {
        let mut buf = vec![0u8; len as usize];
        file.read_exact_at(&mut buf, 0).ok()?;
        return Some(buf);
    }
    let mut buf = vec![0u8; (PROBE_BYTES * 2) as usize];
    file.read_exact_at(&mut buf[..PROBE_BYTES as usize], 0).ok()?;
    file.read_exact_at(&mut buf[PROBE_BYTES as usize..], len - PROBE_BYTES)
        .ok()?;
    Some(buf)
}

struct StatCacheInner<T> {
    tick: u64,
    map: HashMap<PathBuf, (u64, Stamp, T, bool)>,
}

pub struct StatCache<T> {
    cap: usize,
    inner: Mutex<StatCacheInner<T>>,
}

impl<T: Clone> StatCache<T> {
    pub fn new() -> Self {
        Self::with_cap(CACHE_CAP)
    }

    pub fn with_cap(cap: usize) -> Self {
        Self { cap: cap.max(1), inner: Mutex::new(StatCacheInner { tick: 0, map: HashMap::new() }) }
    }

    pub fn get(&self, path: &Path, stamp: Stamp, settled: bool) -> Option<T> {
        let mut held = self.inner.lock().ok()?;
        let next_tick = held.tick.wrapping_add(1);
        let (entry_tick, at, val, wt) = held.map.get_mut(path)?;
        if *at == stamp && (*wt || settled) {
            *entry_tick = next_tick;
            let out = val.clone();
            held.tick = next_tick;
            Some(out)
        } else {
            None
        }
    }

    fn insert_locked(held: &mut StatCacheInner<T>, cap: usize, path: PathBuf, stamp: Stamp, val: T, wt: bool) {
        if !held.map.contains_key(&path) {
            while held.map.len() >= cap {
                let Some(oldest) = held.map.iter().min_by_key(|(_, (t, ..))| *t).map(|(k, _)| k.clone()) else {
                    break;
                };
                held.map.remove(&oldest);
            }
        }
        held.tick = held.tick.wrapping_add(1);
        let tick = held.tick;
        held.map.insert(path, (tick, stamp, val, wt));
    }

    pub fn put_settled(&self, path: PathBuf, stamp: Stamp, val: T) {
        if let Ok(mut held) = self.inner.lock() {
            Self::insert_locked(&mut held, self.cap, path, stamp, val, false);
        }
    }

    pub fn remove(&self, path: &Path) {
        if let Ok(mut held) = self.inner.lock() {
            held.map.remove(path);
        }
    }

    pub fn put_written(&self, path: &Path, val: T, expected_ino: u64, expected_len: u64) {
        if let Ok(mut held) = self.inner.lock() {
            match fs::symlink_metadata(path) {
                Ok(m) if m.file_type().is_file() && m.ino() == expected_ino && m.size() == expected_len => {
                    if let Some(stamp) = checked_stamp_of(&m) {
                        Self::insert_locked(&mut held, self.cap, path.to_path_buf(), stamp, val, true);
                    } else {
                        held.map.remove(path);
                    }
                }
                _ => {
                    held.map.remove(path);
                }
            }
        }
    }

    /// Non-blocking heap-census reading for this cache, using `val_bytes` to measure each held value.
    pub(crate) fn census_reading(
        &self,
        name: &'static str,
        field: &'static str,
        bound: &'static str,
        val_bytes: impl Fn(&T) -> usize,
    ) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{sampled, shallow_hash, Reading};
        Reading::new(name, field, bound).bound(self.cap).read(&self.inner, |r, held| {
            let vals = sampled(held.map.len(), held.map.values(), |(_, _, v, _)| val_bytes(v));
            let bytes = shallow_hash(&held.map).saturating_add(vals);
            r.entries(held.map.len()).bytes(bytes as u64)
        })
    }
}

impl<T: Clone> Default for StatCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded O(log N) LRU map shared by in-process caches (ack tails, keyrings).
pub(crate) struct Lru<K, V> {
    tick: u64,
    map: HashMap<K, (u64, V)>,
    order: std::collections::BTreeMap<u64, K>,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self {
            tick: 0,
            map: HashMap::new(),
            order: std::collections::BTreeMap::new(),
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> Lru<K, V> {
    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.map.get(key).map(|(_, v)| v)
    }

    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let old = self.map.get(key)?.0;
        self.tick = self.tick.wrapping_add(1);
        if let Some(k) = self.order.remove(&old) {
            self.order.insert(self.tick, k);
        }
        let e = self.map.get_mut(key)?;
        e.0 = self.tick;
        Some(&mut e.1)
    }

    pub(crate) fn insert(&mut self, key: K, val: V, max: usize) {
        self.remove(&key);
        while self.map.len() >= max.max(1) {
            if let Some((_, k)) = self.order.pop_first() {
                self.map.remove(&k);
            } else {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, key.clone());
        self.map.insert(key, (self.tick, val));
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q)
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        if let Some((old, _)) = self.map.remove(key) {
            self.order.remove(&old);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.map.values().map(|(_, v)| v)
    }
}

impl<K: fleetd_infra::heap::HeapSize, V: fleetd_infra::heap::HeapSize> fleetd_infra::heap::HeapSize
    for Lru<K, V>
{
    fn heap_bytes(&self) -> usize {
        fleetd_infra::heap::HeapSize::heap_bytes(&self.map)
            .saturating_add(fleetd_infra::heap::HeapSize::heap_bytes(&self.order))
    }
}

#[cfg(test)]
mod tests {
    use super::{settled, settled_opt, settled_times};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("fleetd-statkey-{tag}-{}-{n}-{ns}", std::process::id()));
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
    fn settled_times_guards_overflow_and_racy_window() {
        let now = 1_700_000_010_000_000_000i64;
        assert_eq!(settled_times(10_000_000_000, 0, 1_700_000_000, 0, now), None);
        assert_eq!(settled_times(9_223_372_036, 900_000_000, 1_700_000_000, 0, now), None);
        assert_eq!(settled_times(-10_000_000_000, 0, 1_700_000_000, 0, now), None);
        assert_eq!(
            settled_times(-8_000_000_000, 0, -8_000_000_000, 0, now),
            Some((-8_000_000_000_000_000_000, -8_000_000_000_000_000_000))
        );
        assert_eq!(settled_times(1_700_000_000, 0, 1_700_000_000, 0, 1_700_000_002_000_000_000), None);
        assert_eq!(
            settled_times(1_700_000_000, 0, 1_700_000_000, 0, 1_700_000_002_000_000_001),
            Some((1_700_000_000_000_000_000, 1_700_000_000_000_000_000))
        );
    }

    #[test]
    fn settled_opt_refuses_symlinks_dirs_and_overflow_mtime() {
        let scratch = Scratch::new("symlink");
        let real = scratch.0.join("real.jsonl");
        let dir = scratch.0.join("subdir");
        let overflow = scratch.0.join("overflow.jsonl");
        fs::write(&real, "row\n").expect("write real");
        fs::create_dir(&dir).expect("create subdir");
        fs::write(&overflow, "row\n").expect("write overflow");

        assert_eq!(settled_opt(&real), None, "freshly written file must stay inside racy window");
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        assert!(matches!(settled_opt(&real), Some(Some(_))), "settled regular file must yield a stamp");
        assert!(settled(&real).is_some(), "settled() must return Some for settled regular file");

        let missing = scratch.0.join("missing.jsonl");
        assert_eq!(settled_opt(&missing), Some(None), "truly absent path must return Some(None)");
        assert_eq!(settled(&missing), None);

        let live_link = scratch.0.join("live.jsonl");
        symlink(&real, &live_link).expect("create live symlink");
        assert_eq!(settled_opt(&live_link), None, "live symlink must never yield target stamp");
        assert_eq!(settled(&live_link), None);

        let dangling_link = scratch.0.join("dangling.jsonl");
        symlink(scratch.0.join("nowhere.jsonl"), &dangling_link).expect("create dangling symlink");
        assert_eq!(settled_opt(&dangling_link), None, "dangling symlink must never claim proven absence");
        assert_eq!(settled(&dangling_link), None);

        assert_eq!(settled_opt(&dir), None, "directory must never yield a file stamp");
        assert_eq!(settled(&dir), None);

        let far_future = UNIX_EPOCH + Duration::from_secs(10_000_000_000);
        if fs::File::options().write(true).open(&overflow).and_then(|f| f.set_modified(far_future)).is_ok() {
            assert_eq!(settled_opt(&overflow), None, "overflow mtime must return None without panicking");
            assert_eq!(settled(&overflow), None);
        }
    }
}
