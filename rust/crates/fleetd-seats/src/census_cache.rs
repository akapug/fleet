//! Short-TTL bounded cache for read-only `/proc` process census walks (`SeatsDuty` and console `LiveWalk`).
//!
//! Standing read-only threads (`planner-resident`, `planner-seatlive`, `bones-clock` ticks `idle-seat`,
//! `goal-rearm`, `seat-wake`, `seat-health`, `seat-memory`, `seat-harness`, and console `read_seats_stated`)
//! share one `/proc` walk per `CENSUS_CACHE_TTL` (10 s) when their `WalkOptions` match, instead of walking
//! every PID independently 10–12 times per minute.
//!
//! Mutation, spawn, stop, kill, rebind, and custom-`census_fn` paths bypass the cache and invalidate matching
//! entries on mutations so neither tests nor live seat transitions observe stale PIDs.

use crate::census::{self, Census, RealProc, WalkOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default TTL for shared read-only process census snapshots.
pub const CENSUS_CACHE_TTL: Duration = Duration::from_secs(10);

/// Maximum distinct `(proc_root, WalkOptions)` snapshots kept in memory.
pub const CENSUS_CACHE_CAP: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CensusCacheKey {
    proc_root: PathBuf,
    state_dir: Option<PathBuf>,
    global_dir: Option<PathBuf>,
    vendored: BTreeSet<String>,
    max_pids: usize,
}

impl CensusCacheKey {
    fn new(proc_root: &Path, options: &WalkOptions) -> Self {
        Self {
            proc_root: proc_root.to_path_buf(),
            state_dir: options.state_dir.clone(),
            global_dir: options.global_dir.clone(),
            vendored: options.vendored.clone(),
            max_pids: options.max_pids,
        }
    }
}

struct CachedEntry {
    at: Instant,
    census: Census,
}

/// Bounded TTL cache of process [`Census`] walks keyed by `(proc_root, WalkOptions)`.
#[derive(Default)]
pub struct CensusCache {
    entries: BTreeMap<CensusCacheKey, CachedEntry>,
}

impl CensusCache {
    pub(crate) fn get(&self, proc_root: &Path, options: &WalkOptions, ttl: Duration) -> Option<Census> {
        if ttl.is_zero() {
            return None;
        }
        let key = CensusCacheKey::new(proc_root, options);
        let entry = self.entries.get(&key)?;
        (entry.at.elapsed() < ttl).then(|| entry.census.clone())
    }

    pub(crate) fn put(&mut self, proc_root: &Path, options: &WalkOptions, census: Census) {
        let key = CensusCacheKey::new(proc_root, options);
        if self.entries.len() >= CENSUS_CACHE_CAP && !self.entries.contains_key(&key) {
            self.entries.retain(|_, v| v.at.elapsed() < CENSUS_CACHE_TTL);
            while self.entries.len() >= CENSUS_CACHE_CAP {
                let oldest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.at)
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(k) => {
                        self.entries.remove(&k);
                    }
                    None => break,
                }
            }
        }
        self.entries.insert(key, CachedEntry { at: Instant::now(), census });
    }

    pub(crate) fn invalidate_root(&mut self, root: &Path) {
        self.entries
            .retain(|k, _| k.state_dir.as_deref() != Some(root) && k.global_dir.as_deref() != Some(root));
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn fill_reading(&self, reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
        let bytes: u64 = self
            .entries
            .values()
            .map(|e| (e.census.rows.len() as u64) * 256 + (e.census.by_seat.len() as u64) * 64 + 128)
            .sum();
        reading.entries(self.entries.len()).bytes(bytes).estimate()
    }
}

/// Look up or populate `cache` without holding its mutex across `walk_fn`.
pub fn walk_with_cache(
    cache: &Mutex<CensusCache>,
    proc_root: &Path,
    options: &WalkOptions,
    ttl: Duration,
    walk_fn: impl FnOnce() -> Census,
) -> Census {
    if ttl.is_zero() {
        return walk_fn();
    }
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(proc_root, options, ttl) {
            return hit;
        }
    }
    let census = walk_fn();
    if let Ok(mut guard) = cache.lock() {
        guard.put(proc_root, options, census.clone());
    }
    census
}

static SHARED_PROC_CENSUS: OnceLock<Mutex<CensusCache>> = OnceLock::new();

fn shared_proc_cache() -> &'static Mutex<CensusCache> {
    SHARED_PROC_CENSUS.get_or_init(|| Mutex::new(CensusCache::default()))
}

/// Walk the live `/proc` tree with the shared 10-second bounded TTL cache keyed by `options`.
/// Distinct `state_dir` / `global_dir` / `vendored` / `max_pids` keys never collide.
pub fn walk_cached_proc(options: &WalkOptions) -> Census {
    walk_cached_proc_ttl(options, CENSUS_CACHE_TTL)
}

/// Walk the live `/proc` tree with a custom TTL against the shared process-global cache.
pub(crate) fn walk_cached_proc_ttl(options: &WalkOptions, ttl: Duration) -> Census {
    let proc_root = Path::new("/proc");
    walk_with_cache(shared_proc_cache(), proc_root, options, ttl, || {
        census::walk(&RealProc { root: proc_root.to_path_buf() }, options)
    })
}

/// Drop cached `/proc` snapshots associated with `root` (matching either `state_dir` or `global_dir`).
pub fn invalidate_shared_proc_census(root: &Path) {
    if let Some(cache) = SHARED_PROC_CENSUS.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.invalidate_root(root);
        }
    }
}

/// Non-blocking heap census reading of the process-global `/proc` census cache.
pub(crate) fn shared_proc_reading(reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
    let Some(cache) = SHARED_PROC_CENSUS.get() else {
        return reading.entries(0).bytes(0);
    };
    reading.read(cache, |r, c| c.fill_reading(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn opts(state: &str, global: &str, vendored: &[&str]) -> WalkOptions {
        WalkOptions {
            vendored: vendored.iter().map(|s| (*s).to_owned()).collect(),
            state_dir: Some(PathBuf::from(state)),
            global_dir: Some(PathBuf::from(global)),
            max_pids: 100_000,
            ..Default::default()
        }
    }

    #[test]
    fn reuses_within_ttl_separates_keys_invalidates_and_expires() {
        let cache = Mutex::new(CensusCache::default());
        let walks = AtomicUsize::new(0);
        let root_a = Path::new("/tmp/proc-a");
        let root_b = Path::new("/tmp/proc-b");
        let o1 = opts("/tmp/s1", "/tmp/g1", &["agy"]);
        let o2 = opts("/tmp/s2", "/tmp/g1", &["agy"]);
        let o3 = opts("/tmp/s1", "/tmp/g1", &["agy", "devin"]);

        let run = |proc_root: &Path, o: &WalkOptions, ttl: Duration, tag: &str| -> Census {
            walk_with_cache(&cache, proc_root, o, ttl, || {
                walks.fetch_add(1, Ordering::SeqCst);
                let mut c = Census::default();
                c.by_seat.insert(tag.to_owned(), vec![walks.load(Ordering::SeqCst) as i32]);
                c
            })
        };

        // Hit within TTL reuses single walk.
        let c1 = run(root_a, &o1, Duration::from_secs(10), "a1");
        let c2 = run(root_a, &o1, Duration::from_secs(10), "a2");
        assert_eq!(walks.load(Ordering::SeqCst), 1);
        assert_eq!(c1, c2);

        // Distinct proc_root, state_dir, and vendored keys never collide.
        let cb = run(root_b, &o1, Duration::from_secs(10), "b");
        let cs2 = run(root_a, &o2, Duration::from_secs(10), "s2");
        let cv = run(root_a, &o3, Duration::from_secs(10), "v");
        assert_eq!(walks.load(Ordering::SeqCst), 4);
        assert!(cb.by_seat.contains_key("b"));
        assert!(cs2.by_seat.contains_key("s2"));
        assert!(cv.by_seat.contains_key("v"));

        // Zero TTL always bypasses the cache.
        let bypass = run(root_a, &o1, Duration::ZERO, "bypass");
        assert_eq!(walks.load(Ordering::SeqCst), 5);
        assert!(bypass.by_seat.contains_key("bypass"));

        // Invalidate by state_dir drops only matching root entries.
        cache.lock().unwrap().invalidate_root(Path::new("/tmp/s1"));
        let _ = run(root_a, &o2, Duration::from_secs(10), "still-cached");
        assert_eq!(walks.load(Ordering::SeqCst), 5, "other root must stay cached");
        let refreshed = run(root_a, &o1, Duration::from_secs(10), "refreshed");
        assert_eq!(walks.load(Ordering::SeqCst), 6, "invalidated root must re-walk");
        assert!(refreshed.by_seat.contains_key("refreshed"));

        // Expiry after TTL triggers a fresh walk.
        let short = Duration::from_millis(5);
        for entry in cache.lock().unwrap().entries.values_mut() {
            entry.at = entry.at.checked_sub(Duration::from_millis(20)).expect("monotonic clock past 20ms");
        }
        let expired = run(root_a, &o1, short, "after-ttl");
        assert_eq!(walks.load(Ordering::SeqCst), 7, "expired entry must re-walk");
        assert!(expired.by_seat.contains_key("after-ttl"));
    }

    #[test]
    fn capacity_is_bounded() {
        let mut cache = CensusCache::default();
        for i in 0..(CENSUS_CACHE_CAP * 2) {
            let o = opts(&format!("/tmp/s-{i}"), "/tmp/g", &[]);
            cache.put(Path::new("/proc"), &o, Census::default());
        }
        assert_eq!(cache.len(), CENSUS_CACHE_CAP);
    }
}
