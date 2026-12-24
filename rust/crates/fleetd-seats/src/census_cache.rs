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
