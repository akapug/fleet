//! A file's stat identity, trusted only once it has settled (gen3 fleetd statkey.settled): a reader that keeps what it parsed
//! while the file stands at the stamp it was read at uses [settled] for the stamp, so two writes inside one timestamp tick
//! can never leave a stale copy held.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `(dev, ino, size, mtime_ns, ctime_ns)` of one file.
pub type Stamp = (u64, u64, u64, i64, i64);

/// The racy window: a stat whose mtime or ctime is younger than this proves nothing (gen3 `fleetd.stat_racy_s`, 2 s).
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
    let now = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos()).ok()?;
    let (m, c) = settled_times(st.mtime(), st.mtime_nsec(), st.ctime(), st.ctime_nsec(), now)?;
    Some(Some((st.dev(), st.ino(), st.size(), m, c)))
}

/// Extract `(dev, ino, size, mtime_ns, ctime_ns)` from an already-read `Metadata`.
pub fn stamp_of(st: &fs::Metadata) -> Stamp {
    let mtime_ns = st.mtime() * 1_000_000_000 + st.mtime_nsec();
    let ctime_ns = st.ctime() * 1_000_000_000 + st.ctime_nsec();
    (st.dev(), st.ino(), st.size(), mtime_ns, ctime_ns)
}

/// Whether `stamp` is older than the racy window (git's racy-clean rule).
pub fn is_settled(stamp: Stamp) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    now - stamp.3.max(stamp.4) > RACY_NS
}

/// Bounded racy-clean + inode-verified write-through file cache (gen3 9201abecc6a0).
pub struct StatCache<T> {
    inner: Mutex<HashMap<PathBuf, (Stamp, T, bool)>>,
}

impl<T: Clone> StatCache<T> {
    pub fn new() -> Self {
        Self { inner: Mutex::new(HashMap::new()) }
    }

    pub fn get(&self, path: &Path, stamp: Stamp, settled: bool) -> Option<T> {
        let held = self.inner.lock().ok()?;
        let (at, val, wt) = held.get(path)?;
        (*at == stamp && (*wt || settled)).then(|| val.clone())
    }

    pub fn put_settled(&self, path: PathBuf, stamp: Stamp, val: T) {
        if let Ok(mut held) = self.inner.lock() {
            if held.len() >= CACHE_CAP {
                held.clear();
            }
            held.insert(path, (stamp, val, false));
        }
    }

    pub fn put_written(&self, path: &Path, val: T, expected_ino: u64, expected_len: u64) {
        if let Ok(mut held) = self.inner.lock() {
            match fs::symlink_metadata(path) {
                Ok(m) if m.file_type().is_file() && m.ino() == expected_ino && m.size() == expected_len => {
                    if held.len() >= CACHE_CAP {
                        held.clear();
                    }
                    held.insert(path.to_path_buf(), (stamp_of(&m), val, true));
                }
                _ => {
                    held.remove(path);
                }
            }
        }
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
        let _ = self.remove_val(key);
    }

    pub(crate) fn remove_val<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let (old, val) = self.map.remove(key)?;
        self.order.remove(&old);
        Some(val)
    }

    pub(crate) fn peek_oldest(&self) -> Option<(&K, &V)> {
        let (_, k) = self.order.first_key_value()?;
        let (_, v) = self.map.get(k)?;
        Some((k, v))
    }

    pub(crate) fn pop_oldest(&mut self) -> Option<(K, V)> {
        let (_, k) = self.order.pop_first()?;
        let (_, v) = self.map.remove(&k)?;
        Some((k, v))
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

        std::thread::sleep(Duration::from_millis(2_100));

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
