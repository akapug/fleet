//! Door-store warm cache and non-spinning `retry_after` / `back_off` / `settle` state machine.
//!
//! Ported from Gen3 `rust/crates/fleetd-rulehost/src/door_store.rs` (curing hotfix `8d7137f2bdc1`
//! and `meld-1796293803`). Uses `fleetd_infra::wait::Waiter` for Linux inotify watches — zero
//! direct `libc` dependency.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fleetd_infra::wait::{Signal, Waiter};
use serde_json::Value;

/// Configurable limits and backoff bounds for the door-store warm cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorStoreConfig {
    /// Initial backoff after one stale/failed fill with no intervening event.
    pub base_backoff: Duration,
    /// Upper cap on exponential backoff.
    pub max_backoff: Duration,
    /// Kernel inotify read buffer size passed to `fleetd_infra::wait::Waiter`.
    pub inotify_buffer_bytes: usize,
    /// Maximum byte size of a `manifest.json` file read from disk.
    pub max_manifest_bytes: u64,
    /// Maximum byte size of a generation bundle file read from disk.
    pub max_bundle_bytes: u64,
    /// The most scope dirs the cache keys anything by (bundles, per-dir counters and backoffs). Past it every key whose
    /// dir is gone is dropped, then the per-dir counters (diagnostics) start again; a live dir's bundle stays, so the
    /// door index on disk bounds the rest (12-07 heap census: one key per dir ever asked, never dropped).
    pub max_scope_dirs: usize,
}

impl Default for DoorStoreConfig {
    fn default() -> Self {
        Self {
            base_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(30),
            inotify_buffer_bytes: 4096,
            max_manifest_bytes: 1 << 20,
            max_bundle_bytes: 16 << 20,
            max_scope_dirs: 4096,
        }
    }
}

/// Outcome of one synchronous fill attempt on a scope, scopes table, or gloss snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillOutcome {
    /// A consistent snapshot was read and published into the warm cache.
    Published,
    /// No manifest exists on disk for this path.
    NotFound,
    /// The manifest named a missing or mismatched-generation bundle, or changed mid-read.
    StaleGeneration,
    /// Any other I/O or decode failure.
    Failed,
}

/// What the warm thread does once a fill ends (`door_store.rs:1220`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// Published or not found, with no event since the fill began: nothing owed.
    Done,
    /// An event moved the job's generation while the fill ran, whatever the fill met: re-queue now
    /// (unless a snapshot is already cached). Prevents lost publishes in the fill/settle window
    /// (`meld-1796293803`).
    Now,
    /// Failed or stale, with no event since the fill began: back off so a persistently stale
    /// manifest/bundle never spins the warm thread (`8d7137f2bdc1`).
    Later,
}

/// Decide the warm thread's next action from the fill outcome and whether an inotify event moved
/// the job's generation while the fill was in flight.
pub fn retry_after(outcome: FillOutcome, moved: bool) -> Retry {
    match outcome {
        _ if moved => Retry::Now,
        FillOutcome::Published | FillOutcome::NotFound => Retry::Done,
        FillOutcome::StaleGeneration | FillOutcome::Failed => Retry::Later,
    }
}

/// Exponential backoff duration for `failures` consecutive stale/failed fills, capped by `cfg`.
pub fn backoff_duration(failures: u32, cfg: &DoorStoreConfig) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    let factor = 1u32 << shift;
    cfg.base_backoff
        .saturating_mul(factor)
        .min(cfg.max_backoff)
}

/// Record one stale/failed fill in `backoff`, advancing its failure count and retry deadline.
pub fn back_off(
    backoff: &mut HashMap<PathBuf, (u32, Instant)>,
    key: PathBuf,
    cfg: &DoorStoreConfig,
) {
    let failures = backoff
        .get(&key)
        .map(|(n, _)| n.saturating_add(1))
        .unwrap_or(1);
    backoff.insert(key, (failures, Instant::now() + backoff_duration(failures, cfg)));
}

/// Cached scope snapshot loaded from `<scope_dir>/manifest.json` + `<scope_dir>/gen-<n>.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeSnapshot {
    pub generation: u64,
    pub scopes_generation: u64,
    pub routes: Vec<String>,
    pub edit_routes: Vec<String>,
    pub buckets: Value,
}

/// Cached scopes index loaded from `<state_root>/.state/rulehost/door-index/scopes.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopesSnapshot {
    pub generation: u64,
    pub payload: Value,
}

/// Cached gloss snapshot loaded from `<scope_dir>/gloss-manifest.json` + bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct GlossSnapshot {
    pub generation: u64,
    pub payload: Value,
}

/// One fill job owned by the warm thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmJob {
    Scopes(PathBuf),
    Scope(PathBuf),
    Gloss(PathBuf),
}

impl WarmJob {
    pub fn path(&self) -> &Path {
        match self {
            Self::Scopes(p) | Self::Scope(p) | Self::Gloss(p) => p.as_path(),
        }
    }
}

/// Result of reading a scope from the warm cache.
#[derive(Debug, Clone, PartialEq)]
pub enum ScopeRead {
    Ok(Arc<ScopeSnapshot>),
    Cold,
}

/// In-memory warm cache + inotify event drainer + bounded-backoff queue.
pub struct DoorStoreCache {
    cfg: DoorStoreConfig,
    waiter: Waiter,
    global_gen: u64,

    // Scopes table per state root
    scopes_by_root: HashMap<PathBuf, Arc<ScopesSnapshot>>,
    scopes_in_flight: HashSet<PathBuf>,
    scopes_queue: VecDeque<PathBuf>,
    scopes_gen_counter: HashMap<PathBuf, u64>,
    scopes_backoff: HashMap<PathBuf, (u32, Instant)>,

    // Route bundle per scope dir
    by_scope: HashMap<PathBuf, Arc<ScopeSnapshot>>,
    in_flight: HashSet<PathBuf>,
    queue: VecDeque<PathBuf>,
    scope_gen: HashMap<PathBuf, u64>,
    scope_backoff: HashMap<PathBuf, (u32, Instant)>,
    scope_fills: HashMap<PathBuf, u64>,
    scope_hits: HashMap<PathBuf, u64>,
    scope_misses: HashMap<PathBuf, u64>,

    // Gloss bundle per scope dir
    gloss_by_scope: HashMap<PathBuf, Arc<GlossSnapshot>>,
    gloss_in_flight: HashSet<PathBuf>,
    gloss_queue: VecDeque<PathBuf>,
    gloss_scope_gen: HashMap<PathBuf, u64>,
    gloss_backoff: HashMap<PathBuf, (u32, Instant)>,

    watched_scopes: HashSet<PathBuf>,
    watched_roots: HashSet<PathBuf>,
    shutdown: bool,
}

impl DoorStoreCache {
    pub fn new(cfg: DoorStoreConfig) -> std::io::Result<Self> {
        let waiter = Waiter::new(cfg.inotify_buffer_bytes)?;
        Ok(Self {
            cfg,
            waiter,
            global_gen: 0,
            scopes_by_root: HashMap::new(),
            scopes_in_flight: HashSet::new(),
            scopes_queue: VecDeque::new(),
            scopes_gen_counter: HashMap::new(),
            scopes_backoff: HashMap::new(),
            by_scope: HashMap::new(),
            in_flight: HashSet::new(),
            queue: VecDeque::new(),
            scope_gen: HashMap::new(),
            scope_backoff: HashMap::new(),
            scope_fills: HashMap::new(),
            scope_hits: HashMap::new(),
            scope_misses: HashMap::new(),
            gloss_by_scope: HashMap::new(),
            gloss_in_flight: HashSet::new(),
            gloss_queue: VecDeque::new(),
            gloss_scope_gen: HashMap::new(),
            gloss_backoff: HashMap::new(),
            watched_scopes: HashSet::new(),
            watched_roots: HashSet::new(),
            shutdown: false,
        })
    }

    pub fn config(&self) -> DoorStoreConfig {
        self.cfg
    }

    /// The scope dirs the cache keys something by (its widest per-dir map).
    fn keyed_dirs(&self) -> usize {
        [self.by_scope.len(), self.gloss_by_scope.len(), self.scope_gen.len(), self.gloss_scope_gen.len(), self.scope_fills.len(), self.scope_hits.len(), self.scope_misses.len(), self.scope_backoff.len(), self.gloss_backoff.len()]
            .into_iter()
            .max()
            .unwrap_or(0)
    }

    /// Hold the per-dir keys to `max_scope_dirs`: past it, every key of a dir that is gone goes, then the counters.
    fn hold_bound(&mut self) {
        if self.keyed_dirs() <= self.cfg.max_scope_dirs {
            return;
        }
        let live = |p: &PathBuf| p.is_dir();
        self.by_scope.retain(|p, _| live(p));
        self.gloss_by_scope.retain(|p, _| live(p));
        self.scope_gen.retain(|p, _| live(p));
        self.gloss_scope_gen.retain(|p, _| live(p));
        self.scope_backoff.retain(|p, _| live(p));
        self.gloss_backoff.retain(|p, _| live(p));
        if self.keyed_dirs() > self.cfg.max_scope_dirs {
            self.scope_fills.clear();
            self.scope_hits.clear();
            self.scope_misses.clear();
        }
    }

    /// Whether `dir` currently has a live kernel watch. A cached view may only vouch while this
    /// holds: edits made while the directory went unwatched raise no event, so the cache would
    /// otherwise serve a view that predates the gap (gen3 `61cc097e071d`).
    fn watching(&self, dir: &Path) -> bool {
        self.waiter.watching(dir)
    }

    /// A watch (re)placed on `scope_dir` after it went unwatched raises no event for edits made
    /// during the gap. When the directory already holds a cached view, drop it and queue exactly
    /// one re-derivation so the gap is republished (gen3 `61cc097e071d`).
    fn catch_up_scope_gap(&mut self, scope_dir: &Path) {
        let scope_stale = self.by_scope.contains_key(scope_dir);
        let gloss_stale = self.gloss_by_scope.contains_key(scope_dir);
        if !scope_stale && !gloss_stale {
            return;
        }
        self.by_scope.remove(scope_dir);
        self.gloss_by_scope.remove(scope_dir);
        self.scope_backoff.remove(scope_dir);
        self.gloss_backoff.remove(scope_dir);
        if scope_stale
            && !self.in_flight.contains(scope_dir)
            && !self.queue.iter().any(|q| q.as_path() == scope_dir)
        {
            self.in_flight.insert(scope_dir.to_path_buf());
            self.queue.push_back(scope_dir.to_path_buf());
        }
        if gloss_stale
            && !self.gloss_in_flight.contains(scope_dir)
            && !self.gloss_queue.iter().any(|q| q.as_path() == scope_dir)
        {
            self.gloss_in_flight.insert(scope_dir.to_path_buf());
            self.gloss_queue.push_back(scope_dir.to_path_buf());
        }
    }

    /// Same catch-up for the scopes table root (`scopes.json`): a watch armed after a gap cannot
    /// vouch for a scopes snapshot cached while the root was unwatched.
    fn catch_up_root_gap(&mut self, root_dir: &Path) {
        if !self.scopes_by_root.contains_key(root_dir) {
            return;
        }
        self.scopes_by_root.remove(root_dir);
        self.scopes_backoff.remove(root_dir);
        if !self.scopes_in_flight.contains(root_dir)
            && !self.scopes_queue.iter().any(|q| q.as_path() == root_dir)
        {
            self.scopes_in_flight.insert(root_dir.to_path_buf());
            self.scopes_queue.push_back(root_dir.to_path_buf());
        }
    }

    pub fn watch_scope_dir(&mut self, scope_dir: &Path) {
        if !scope_dir.is_dir() || self.waiter.watch_dir(scope_dir).is_err() {
            return;
        }
        if self.watched_scopes.insert(scope_dir.to_path_buf()) {
            self.catch_up_scope_gap(scope_dir);
        }
    }

    pub fn watch_root_dir(&mut self, root_dir: &Path) {
        if !root_dir.is_dir() || self.waiter.watch_dir(root_dir).is_err() {
            return;
        }
        if self.watched_roots.insert(root_dir.to_path_buf()) {
            self.catch_up_root_gap(root_dir);
        }
    }

    /// Pop the next queued warm job, prioritizing scopes tables, then scopes, then gloss.
    pub fn next_job(&mut self) -> Option<WarmJob> {
        if let Some(r) = self.scopes_queue.pop_front() {
            return Some(WarmJob::Scopes(r));
        }
        if let Some(s) = self.queue.pop_front() {
            return Some(WarmJob::Scope(s));
        }
        self.gloss_queue.pop_front().map(WarmJob::Gloss)
    }

    /// Current `(global_gen, job_own_gen)` pair, bumped only by filesystem invalidation events.
    pub fn job_generation(&self, job: &WarmJob) -> (u64, u64) {
        let own = match job {
            WarmJob::Scopes(root) => self.scopes_gen_counter.get(root),
            WarmJob::Scope(scope) => self.scope_gen.get(scope),
            WarmJob::Gloss(scope) => self.gloss_scope_gen.get(scope),
        };
        (self.global_gen, own.copied().unwrap_or(0))
    }

    /// Enqueue a scope fill. Returns `true` if queued; returns `false` if already in flight,
    /// already queued, or still inside its backoff window (when `bypass_backoff` is `false`).
    pub fn enqueue_scope(&mut self, scope: PathBuf, bypass_backoff: bool) -> bool {
        if self.in_flight.contains(&scope) || self.queue.contains(&scope) {
            return false;
        }
        if !bypass_backoff {
            if let Some((_, until)) = self.scope_backoff.get(&scope) {
                if Instant::now() < *until {
                    return false;
                }
            }
        }
        self.watch_scope_dir(&scope);
        // Arming the watch may already have queued the gap catch-up for a cached view.
        if self.in_flight.contains(&scope) || self.queue.contains(&scope) {
            return true;
        }
        self.in_flight.insert(scope.clone());
        self.queue.push_back(scope);
        true
    }

    pub fn enqueue_scopes(&mut self, root: PathBuf, bypass_backoff: bool) -> bool {
        if self.scopes_in_flight.contains(&root) || self.scopes_queue.contains(&root) {
            return false;
        }
        if !bypass_backoff {
            if let Some((_, until)) = self.scopes_backoff.get(&root) {
                if Instant::now() < *until {
                    return false;
                }
            }
        }
        self.watch_root_dir(&root);
        if self.scopes_in_flight.contains(&root) || self.scopes_queue.contains(&root) {
            return true;
        }
        self.scopes_in_flight.insert(root.clone());
        self.scopes_queue.push_back(root);
        true
    }

    pub fn enqueue_gloss_scope(&mut self, scope: PathBuf, bypass_backoff: bool) -> bool {
        if self.gloss_in_flight.contains(&scope) || self.gloss_queue.contains(&scope) {
            return false;
        }
        if !bypass_backoff {
            if let Some((_, until)) = self.gloss_backoff.get(&scope) {
                if Instant::now() < *until {
                    return false;
                }
            }
        }
        self.watch_scope_dir(&scope);
        if self.gloss_in_flight.contains(&scope) || self.gloss_queue.contains(&scope) {
            return true;
        }
        self.gloss_in_flight.insert(scope.clone());
        self.gloss_queue.push_back(scope);
        true
    }

    /// Drain all pending kernel inotify events without blocking. Returns the number of jobs newly
    /// queued by those events.
    pub fn drain_events(&mut self) -> usize {
        let mut queued = 0usize;
        let Ok(signals) = self.waiter.wait(Some(Duration::ZERO)) else {
            return 0;
        };
        for signal in signals {
            match signal {
                Signal::Overflow => {
                    self.global_gen = self.global_gen.wrapping_add(1);
                    self.by_scope.clear();
                    self.scope_backoff.clear();
                    self.scopes_by_root.clear();
                    self.scopes_backoff.clear();
                    self.gloss_by_scope.clear();
                    self.gloss_backoff.clear();
                    let scopes: Vec<PathBuf> = self.watched_scopes.iter().cloned().collect();
                    for scope in scopes {
                        if scope.is_dir() && self.enqueue_scope(scope, true) {
                            queued += 1;
                        }
                    }
                    let roots: Vec<PathBuf> = self.watched_roots.iter().cloned().collect();
                    for root in roots {
                        if root.is_dir() && self.enqueue_scopes(root, true) {
                            queued += 1;
                        }
                    }
                }
                Signal::Dir { dir, .. } => {
                    if self.watched_scopes.contains(&dir) {
                        let gen = self.scope_gen.entry(dir.clone()).or_insert(0);
                        *gen = gen.wrapping_add(1);
                        self.by_scope.remove(&dir);
                        self.scope_backoff.remove(&dir);
                        if dir.is_dir() && self.enqueue_scope(dir.clone(), true) {
                            queued += 1;
                        }
                        let ggen = self.gloss_scope_gen.entry(dir.clone()).or_insert(0);
                        *ggen = ggen.wrapping_add(1);
                        self.gloss_by_scope.remove(&dir);
                        self.gloss_backoff.remove(&dir);
                    }
                    if self.watched_roots.contains(&dir) {
                        let rgen = self.scopes_gen_counter.entry(dir.clone()).or_insert(0);
                        *rgen = rgen.wrapping_add(1);
                        self.scopes_by_root.remove(&dir);
                        self.scopes_backoff.remove(&dir);
                        if dir.is_dir() && self.enqueue_scopes(dir, true) {
                            queued += 1;
                        }
                    }
                }
                Signal::Woken | Signal::Exited(_) | Signal::Pressure(_) => {}
            }
        }
        queued
    }

    /// Close a fill of `job`: clear its backoff, re-queue it immediately if an event moved its
    /// generation while it ran, or back it off (`retry_after`). Returns `true` if re-queued.
    pub fn settle(&mut self, job: WarmJob, outcome: FillOutcome, moved: bool) -> bool {
        let retry = retry_after(outcome, moved);
        match job {
            WarmJob::Scopes(root) => {
                self.scopes_in_flight.remove(&root);
                match retry {
                    Retry::Done => {
                        self.scopes_backoff.remove(&root);
                        false
                    }
                    Retry::Now => {
                        !self.scopes_by_root.contains_key(&root)
                            && root.is_dir()
                            && self.enqueue_scopes(root, true)
                    }
                    Retry::Later => {
                        back_off(&mut self.scopes_backoff, root, &self.cfg);
                        false
                    }
                }
            }
            WarmJob::Scope(scope) => {
                self.in_flight.remove(&scope);
                match retry {
                    Retry::Done => {
                        self.scope_backoff.remove(&scope);
                        false
                    }
                    Retry::Now => {
                        !self.by_scope.contains_key(&scope)
                            && scope.is_dir()
                            && self.enqueue_scope(scope, true)
                    }
                    Retry::Later => {
                        back_off(&mut self.scope_backoff, scope, &self.cfg);
                        false
                    }
                }
            }
            WarmJob::Gloss(scope) => {
                self.gloss_in_flight.remove(&scope);
                match retry {
                    Retry::Done => {
                        self.gloss_backoff.remove(&scope);
                        false
                    }
                    Retry::Now => {
                        !self.gloss_by_scope.contains_key(&scope)
                            && scope.is_dir()
                            && self.enqueue_gloss_scope(scope, true)
                    }
                    Retry::Later => {
                        back_off(&mut self.gloss_backoff, scope, &self.cfg);
                        false
                    }
                }
            }
        }
    }

    /// The cached view vouches only while the directory holds a live watch: a view cached while
    /// unwatched may predate edits no event ever reported (gen3 `61cc097e071d`).
    pub fn cached_scope(&self, scope: &Path) -> Option<Arc<ScopeSnapshot>> {
        if !self.watching(scope) {
            return None;
        }
        self.by_scope.get(scope).cloned()
    }

    pub fn fill_count(&self, scope: &Path) -> u64 {
        self.scope_fills.get(scope).copied().unwrap_or(0)
    }

    pub fn is_in_flight(&self, scope: &Path) -> bool {
        self.in_flight.contains(scope)
    }

    pub fn is_queued(&self, scope: &Path) -> bool {
        self.queue.contains(&scope.to_path_buf())
    }
}

fn read_json_bounded(path: &Path, max_bytes: u64) -> Result<Value, std::io::Error> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max_bytes, false)?;
    serde_json::from_slice(&bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn safe_bundle_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!((comps.next(), comps.next()), (Some(Component::Normal(_)), None))
}

fn read_manifest_generation(scope_dir: &Path, cfg: &DoorStoreConfig) -> Result<(u64, String), FillOutcome> {
    let manifest_path = scope_dir.join("manifest.json");
    let manifest = match read_json_bounded(&manifest_path, cfg.max_manifest_bytes) {
        Ok(val) => val,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(FillOutcome::NotFound),
        Err(_) => return Err(FillOutcome::Failed),
    };
    let Some(gen) = manifest.get("generation").and_then(Value::as_u64) else {
        return Err(FillOutcome::Failed);
    };
    let bundle = manifest
        .get("bundle")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("gen-{gen}.json"));
    if !safe_bundle_name(&bundle) {
        return Err(FillOutcome::Failed);
    }
    Ok((gen, bundle))
}

/// Read one scope snapshot from disk, verifying that the bundle exists, matches the manifest's
/// generation, and that the manifest did not swap mid-read.
pub fn load_scope_from_disk(
    scope_dir: &Path,
    cfg: &DoorStoreConfig,
) -> Result<ScopeSnapshot, FillOutcome> {
    let (gen, bundle_name) = read_manifest_generation(scope_dir, cfg)?;
    let bundle_path = scope_dir.join(&bundle_name);
    let bundle = match read_json_bounded(&bundle_path, cfg.max_bundle_bytes) {
        Ok(val) => val,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(FillOutcome::StaleGeneration);
        }
        Err(_) => return Err(FillOutcome::Failed),
    };
    let Some(bundle_gen) = bundle.get("generation").and_then(Value::as_u64) else {
        return Err(FillOutcome::Failed);
    };
    if bundle_gen != gen {
        return Err(FillOutcome::StaleGeneration);
    }
    // Re-check manifest generation to detect a concurrent swap during the bundle read.
    let (after_gen, _) = read_manifest_generation(scope_dir, cfg)?;
    if after_gen != gen {
        return Err(FillOutcome::StaleGeneration);
    }
    let scopes_generation = bundle
        .get("scopes_generation")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let routes = bundle
        .get("routes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let edit_routes = bundle
        .get("edit_routes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let buckets = bundle.get("buckets").cloned().unwrap_or(Value::Null);
    Ok(ScopeSnapshot {
        generation: gen,
        scopes_generation,
        routes,
        edit_routes,
        buckets,
    })
}

/// Optional deterministic hook invoked right after a warm fill finishes and before `settle`.
pub type BeforeSettleHook = Arc<dyn Fn(&Path, FillOutcome) + Send + Sync>;

/// Owned background warm-cache service with clean shutdown on drop.
pub struct DoorStoreWarmService {
    shared: Arc<(Mutex<DoorStoreCache>, Condvar)>,
    before_settle: Arc<Mutex<Option<BeforeSettleHook>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl DoorStoreWarmService {
    pub fn start(cfg: DoorStoreConfig) -> std::io::Result<Self> {
        let cache = DoorStoreCache::new(cfg)?;
        let shared = Arc::new((Mutex::new(cache), Condvar::new()));
        let before_settle: Arc<Mutex<Option<BeforeSettleHook>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let w_shared = Arc::clone(&shared);
        let w_hook = Arc::clone(&before_settle);
        let w_stop = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("door-store-warm".to_string())
            .spawn(move || {
                warmup_worker_loop(&w_shared, &w_hook, &w_stop);
            })?;

        Ok(Self {
            shared,
            before_settle,
            stop,
            worker: Some(worker),
        })
    }

    pub fn set_before_settle_hook(&self, hook: Option<BeforeSettleHook>) {
        *self
            .before_settle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Read a scope snapshot.
    /// - Always drains pending inotify events first (so a fresh publish invalidates and re-arms
    ///   even a backed-off scope).
    /// - When `warm_sync` is `true`, performs one synchronous fill on the caller thread on a miss.
    /// - When `warm_sync` is `false`, enqueues a background fill on the warm thread and returns
    ///   `ScopeRead::Cold` on a miss.
    pub fn read_scope(&self, scope_dir: &Path, warm_sync: bool) -> ScopeRead {
        let (lock, cvar) = &*self.shared;
        let cfg = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.watch_scope_dir(scope_dir);
            if guard.drain_events() > 0 {
                cvar.notify_one();
            }
            if guard.watching(scope_dir) {
                if let Some(hit) = guard.by_scope.get(scope_dir).cloned() {
                    *guard
                        .scope_hits
                        .entry(scope_dir.to_path_buf())
                        .or_insert(0) += 1;
                    return ScopeRead::Ok(hit);
                }
            }
            *guard
                .scope_misses
                .entry(scope_dir.to_path_buf())
                .or_insert(0) += 1;
            guard.hold_bound();
            if !warm_sync {
                if guard.enqueue_scope(scope_dir.to_path_buf(), false) {
                    cvar.notify_one();
                }
                return ScopeRead::Cold;
            }
            guard.cfg
        };
        let loaded = load_scope_from_disk(scope_dir, &cfg);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard
            .scope_fills
            .entry(scope_dir.to_path_buf())
            .or_insert(0) += 1;
        guard.hold_bound();
        match loaded {
            Ok(snap) => {
                let arc = Arc::new(snap);
                guard
                    .by_scope
                    .insert(scope_dir.to_path_buf(), Arc::clone(&arc));
                guard.scope_backoff.remove(scope_dir);
                guard.hold_bound();
                ScopeRead::Ok(arc)
            }
            Err(_) => ScopeRead::Cold,
        }
    }

    /// Explicitly enqueue a scope fill (bypassing backoff if requested) and wake the warm thread.
    pub fn enqueue_scope(&self, scope_dir: PathBuf, bypass_backoff: bool) -> bool {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let queued = guard.enqueue_scope(scope_dir, bypass_backoff);
        if queued {
            cvar.notify_one();
        }
        queued
    }

    /// Drain pending inotify events from a caller thread (e.g. concurrent hook call).
    pub fn drain_events(&self) -> usize {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let queued = guard.drain_events();
        if queued > 0 {
            cvar.notify_one();
        }
        queued
    }

    /// Read the currently cached generation WITHOUT draining events (so tests can observe
    /// whether the warm thread warmed a new generation on its own without a caller re-arm).
    pub fn cached_generation(&self, scope_dir: &Path) -> Option<u64> {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.by_scope.get(scope_dir).map(|s| s.generation)
    }

    /// Total number of fill attempts executed for `scope_dir`.
    pub fn fill_count(&self, scope_dir: &Path) -> u64 {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.fill_count(scope_dir)
    }

    /// Number of warm cache hits served by [`read_scope`] for `scope_dir`.
    pub fn cache_hits(&self, scope_dir: &Path) -> u64 {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.scope_hits.get(scope_dir).copied().unwrap_or(0)
    }

    /// Number of cold cache misses encountered by [`read_scope`] for `scope_dir`.
    pub fn cold_misses(&self, scope_dir: &Path) -> u64 {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.scope_misses.get(scope_dir).copied().unwrap_or(0)
    }

    /// Synchronously pre-warm `scopes.json`, every populated scope directory, and any gloss
    /// manifests under `door_index_dir`, installing inotify watches so later publishes invalidate
    /// cleanly. Safe on a missing or empty directory (returns 0).
    pub fn warm_root(&self, door_index_dir: &Path) -> usize {
        if !door_index_dir.is_dir() {
            return 0;
        }
        let cfg = {
            let (lock, _) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.watch_root_dir(door_index_dir);
            guard.cfg
        };
        if door_index_dir.join("scopes.json").is_file() {
            let _ = fill_job_once(
                &self.shared,
                &WarmJob::Scopes(door_index_dir.to_path_buf()),
                &cfg,
            );
        }
        let Ok(entries) = std::fs::read_dir(door_index_dir) else {
            return 0;
        };
        let mut scope_dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        scope_dirs.sort();
        let mut warmed = 0usize;
        for scope_dir in scope_dirs {
            {
                let (lock, _) = &*self.shared;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.watch_scope_dir(&scope_dir);
            }
            if scope_dir.join("manifest.json").is_file()
                && fill_job_once(&self.shared, &WarmJob::Scope(scope_dir.clone()), &cfg)
                    == FillOutcome::Published
            {
                warmed += 1;
            }
            if scope_dir.join("gloss-manifest.json").is_file() {
                let _ = fill_job_once(&self.shared, &WarmJob::Gloss(scope_dir), &cfg);
            }
        }
        warmed
    }
}

impl Drop for DoorStoreWarmService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn fill_job_once(
    shared: &(Mutex<DoorStoreCache>, Condvar),
    job: &WarmJob,
    cfg: &DoorStoreConfig,
) -> FillOutcome {
    match job {
        WarmJob::Scope(scope_dir) => {
            let loaded = load_scope_from_disk(scope_dir, cfg);
            let mut guard = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            *guard
                .scope_fills
                .entry(scope_dir.clone())
                .or_insert(0) += 1;
            guard.hold_bound();
            match loaded {
                Ok(snap) => {
                    guard.by_scope.insert(scope_dir.clone(), Arc::new(snap));
                    guard.hold_bound();
                    FillOutcome::Published
                }
                Err(outcome) => outcome,
            }
        }
        WarmJob::Scopes(root_dir) => {
            let path = root_dir.join("scopes.json");
            match read_json_bounded(&path, cfg.max_manifest_bytes) {
                Ok(payload) => {
                    let generation = payload
                        .get("generation")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let mut guard = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                    guard.scopes_by_root.insert(
                        root_dir.clone(),
                        Arc::new(ScopesSnapshot {
                            generation,
                            payload,
                        }),
                    );
                    FillOutcome::Published
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => FillOutcome::NotFound,
                Err(_) => FillOutcome::Failed,
            }
        }
        WarmJob::Gloss(scope_dir) => {
            let path = scope_dir.join("gloss-manifest.json");
            match read_json_bounded(&path, cfg.max_manifest_bytes) {
                Ok(payload) => {
                    let generation = payload
                        .get("generation")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let mut guard = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                    guard.gloss_by_scope.insert(
                        scope_dir.clone(),
                        Arc::new(GlossSnapshot {
                            generation,
                            payload,
                        }),
                    );
                    guard.hold_bound();
                    FillOutcome::Published
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => FillOutcome::NotFound,
                Err(_) => FillOutcome::Failed,
            }
        }
    }
}

fn warmup_worker_loop(
    shared: &Arc<(Mutex<DoorStoreCache>, Condvar)>,
    before_settle: &Arc<Mutex<Option<BeforeSettleHook>>>,
    stop: &Arc<AtomicBool>,
) {
    let (lock, cvar) = &**shared;
    loop {
        let (job, started, cfg) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if guard.shutdown || stop.load(Ordering::SeqCst) {
                    return;
                }
                let _ = guard.drain_events();
                if let Some(job) = guard.next_job() {
                    let started = guard.job_generation(&job);
                    let cfg = guard.cfg;
                    break (job, started, cfg);
                }
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let outcome = fill_job_once(shared, &job, &cfg);
        if let Some(hook) = before_settle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            hook(job.path(), outcome);
        }
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.drain_events();
        let moved = guard.job_generation(&job) != started;
        if guard.settle(job, outcome, moved) {
            cvar.notify_one();
        }
    }
}

fleetd_infra::heap_size!(ScopeSnapshot; routes, edit_routes, buckets);
fleetd_infra::heap_size!(GlossSnapshot; payload);
fleetd_infra::heap_size!(ScopesSnapshot; payload);

impl DoorStoreWarmService {
    /// The warm door-store cache: the scopes table per state root and the route and gloss bundles per scope dir, one per
    /// dir read and held to `DoorStoreConfig::max_scope_dirs` dirs ([`DoorStoreCache::hold_bound`]).
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, Reading};
        vec![Reading::new("hooks.door_store", "door_store.rs:DoorStoreCache", "DoorStoreConfig::max_scope_dirs").read(&self.shared.0, |r, c| {
            let r = r.bound(c.cfg.max_scope_dirs);
            let entries = c.keyed_dirs();
            let bytes = bytes_of(&c.scopes_by_root) + bytes_of(&c.by_scope) + bytes_of(&c.gloss_by_scope)
                + bytes_of(&c.scope_fills) + bytes_of(&c.scope_hits) + bytes_of(&c.scope_misses) + bytes_of(&c.scope_gen);
            r.entries(entries).bytes(bytes)
        })]
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-door-gap-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot(gen: u64) -> Arc<ScopeSnapshot> {
        Arc::new(ScopeSnapshot {
            generation: gen,
            scopes_generation: 1,
            routes: vec!["act.fleet.alpha".to_string()],
            edit_routes: Vec::new(),
            buckets: serde_json::json!({"act.fleet.alpha": []}),
        })
    }

    /// Oracle for gen3 hotfix `61cc097e071d` (blackbox
    /// `gen3-hotfix-61cc097e071d-a-recovered-store-watch-catches-up-its-gap.json`):
    /// a view cached while its directory had no watch must not vouch, and the watch placed
    /// afterwards re-derives it once so edits made during the gap are published.
    #[test]
    fn a_watch_placed_after_a_gap_rederives_the_cached_view() {
        let Ok(mut cache) = DoorStoreCache::new(DoorStoreConfig::default()) else {
            // No inotify on this host: the watch-gap invariant cannot be exercised.
            return;
        };
        let scope = scratch("scope");
        let root = scratch("root");

        // The watch had been refused while the view was filled: the cache holds a snapshot the
        // kernel never watched, so edits made since raise no event.
        cache.by_scope.insert(scope.clone(), snapshot(1));
        cache.scopes_by_root.insert(
            root.clone(),
            Arc::new(ScopesSnapshot {
                generation: 1,
                payload: serde_json::json!({"generation": 1}),
            }),
        );
        assert!(
            !cache.waiter.watching(&scope) && !cache.waiter.watching(&root),
            "fixture must start unwatched"
        );

        // A cached view never vouches while its directory is unwatched.
        assert!(
            cache.cached_scope(&scope).is_none(),
            "unwatched cached scope vouched for a view that may predate the gap"
        );

        // The watch arrives: both cached views are dropped and one re-derivation is queued each.
        cache.watch_scope_dir(&scope);
        cache.watch_root_dir(&root);
        assert!(cache.waiter.watching(&scope) && cache.waiter.watching(&root));
        assert!(
            !cache.by_scope.contains_key(&scope),
            "stale scope view must be dropped when its watch is placed"
        );
        assert!(
            !cache.scopes_by_root.contains_key(&root),
            "stale scopes view must be dropped when its watch is placed"
        );
        assert!(matches!(cache.next_job(), Some(WarmJob::Scopes(r)) if r == root));
        assert!(matches!(cache.next_job(), Some(WarmJob::Scope(s)) if s == scope));
        assert!(cache.next_job().is_none(), "exactly one re-derivation per gap");

        // Re-arming an already-watched directory with no cached view queues nothing.
        cache.watch_scope_dir(&scope);
        assert!(cache.next_job().is_none());

        let _ = std::fs::remove_dir_all(&scope);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_bundle_traversal_and_symlinks_are_refused() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("door-store-hardening-{}", std::process::id()));
        let scope = root.join("scope");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&scope).unwrap();
        let outside = root.join("escape.json");
        std::fs::write(&outside, r#"{"generation":1,"routes":[],"edit_routes":[],"buckets":null}"#).unwrap();

        let cfg = DoorStoreConfig::default();
        for bad in ["../escape.json", "/etc/passwd", "sub/gen-1.json", "..", ".", "a\\b.json"] {
            std::fs::write(
                scope.join("manifest.json"),
                serde_json::json!({ "generation": 1, "bundle": bad }).to_string(),
            )
            .unwrap();
            assert_eq!(load_scope_from_disk(&scope, &cfg), Err(FillOutcome::Failed), "must reject {bad:?}");
        }

        // Symlinked bundle inside scope_dir must also be refused.
        std::fs::write(scope.join("manifest.json"), r#"{"generation":1,"bundle":"gen-1.json"}"#).unwrap();
        symlink(&outside, scope.join("gen-1.json")).unwrap();
        assert_eq!(load_scope_from_disk(&scope, &cfg), Err(FillOutcome::Failed));

        let _ = std::fs::remove_dir_all(&root);
    }
}
