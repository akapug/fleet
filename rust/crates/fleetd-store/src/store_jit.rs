
use crate::store_model::{
    host_generic_words, scoped_roots, Generic, StoreEntry, StoreRoot,
};
use crate::store_resolve::{self, Census};
use crate::time;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const RACY_S: f64 = 2.0;

/// The racy window in seconds: `fleetd.stat_racy_s`, else `RACY_S`.
pub fn racy_s(state_root: &Path) -> f64 {
    crate::settings_ops::raw_setting_value(state_root, "fleetd.stat_racy_s")
        .and_then(|v| v.as_f64())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(RACY_S)
}
/// Named default for `store.held_lenses`: the most lanes held at once (LRU eviction past it).
pub const DEFAULT_HELD_LENSES: usize = 8;

/// The most lanes held at once: `store.held_lenses`, else `DEFAULT_HELD_LENSES`.
pub fn held_lenses(state_root: &Path) -> usize {
    crate::settings_ops::raw_setting_usize(state_root, "store.held_lenses")
        .filter(|n| (1..=64).contains(n))
        .unwrap_or(DEFAULT_HELD_LENSES)
}
pub const DEFAULT_RESOLVE_CAP: usize = 4;

/// Prompt resolution result cap: `store.resolve_prompt_cap`, else the catalog default 4.
pub fn resolve_prompt_cap(state_root: &Path) -> usize {
    crate::settings_ops::raw_setting_value(state_root, "store.resolve_prompt_cap")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .filter(|n| *n >= 1 && *n <= 64)
        .unwrap_or(DEFAULT_RESOLVE_CAP)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StatMeta {
    len: u64,
    mtime_ns: i128,
    ino: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ctime_ns: i128,
    #[cfg(unix)]
    mode: u32,
}

impl StatMeta {
    fn from_meta(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
                ino: meta.ino(),
                dev: meta.dev(),
                ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
                mode: meta.mode(),
            }
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128);
            Self { len: meta.len(), mtime_ns, ino: 0 }
        }
    }
}

/// One file's stat identity: `PartialEq`/`Eq`/`Hash` compare `(path, len, mtime_ns, ino)` so warm
/// `store_jit` lenses keep existing stat semantics, while `strict_eq`/`exact_key` also compare
/// `(dev, ctime_ns, mode)` on Unix so fail-closed callers (`lane_read_strict`, `ParsedFileCache`)
/// invalidate on `chmod` without reopening unchanged files.
#[derive(Clone, Debug)]
pub struct FileSig {
    path: PathBuf,
    meta: StatMeta,
}

impl PartialEq for FileSig {
    fn eq(&self, other: &Self) -> bool {
        (&self.path, self.meta.len, self.meta.mtime_ns, self.meta.ino)
            == (&other.path, other.meta.len, other.meta.mtime_ns, other.meta.ino)
    }
}

impl Eq for FileSig {}

impl std::hash::Hash for FileSig {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.path.hash(state);
        self.meta.len.hash(state);
        self.meta.mtime_ns.hash(state);
        self.meta.ino.hash(state);
    }
}

type ExactFileSig = (PathBuf, StatMeta);

impl FileSig {
    pub fn of(path: PathBuf, meta: &fs::Metadata) -> Self {
        Self { path, meta: StatMeta::from_meta(meta) }
    }

    fn at(path: PathBuf) -> Option<Self> {
        let meta = fs::metadata(&path).ok()?;
        Some(Self::of(path, &meta))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn changed_s(&self) -> f64 {
        self.meta.mtime_ns as f64 / 1e9
    }

    fn heap_bytes(&self) -> usize {
        self.path.as_os_str().len()
    }

    fn strict_eq(&self, other: &Self) -> bool {
        self.path == other.path && self.meta == other.meta
    }

    /// Check whether an opened descriptor's `fstat` metadata matches this `FileSig`'s exact
    /// identity `(dev, ino, len, mtime_ns, ctime_ns, mode)` on Unix (and regular file type).
    pub(crate) fn matches_metadata(&self, meta: &fs::Metadata) -> bool {
        meta.is_file() && self.meta == StatMeta::from_meta(meta)
    }

    fn exact_key(&self) -> ExactFileSig {
        (self.path.clone(), self.meta)
    }
}

/// One physical store root's content identity: its `StoreRoot` and the stat signatures of every file
/// the walk found under it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RootSig {
    root: StoreRoot,
    files: Vec<FileSig>,
}

impl RootSig {
    fn strict_eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.files.len() == other.files.len()
            && self.files.iter().zip(&other.files).all(|(a, b)| a.strict_eq(b))
    }

    fn heap_bytes(&self) -> usize {
        std::mem::size_of::<RootSig>()
            + self.root.dir.as_os_str().len()
            + self.root.scope.capacity()
            + std::mem::size_of_val(self.files.as_slice())
            + self.files.iter().map(FileSig::heap_bytes).sum::<usize>()
    }
}

/// What a lane is built from: the store's content identity. Two lenses whose walks find the same files, under the
/// same non-empty roots, with the same stat signatures, read the same rows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Content {
    state_root: PathBuf,
    /// The lens's roots that hold a file, widest first, each with its files' signatures. A root the walk found no file
    /// under adds no row, so it is no part of the identity: two projects with no store of their own read one content.
    roots: Vec<Arc<RootSig>>,
    words: Option<FileSig>,
}

impl Content {
    fn strict_eq(&self, other: &Self) -> bool {
        self.state_root == other.state_root
            && self.roots.len() == other.roots.len()
            && self.roots.iter().zip(&other.roots).all(|(a, b)| a.strict_eq(b))
            && match (&self.words, &other.words) {
                (Some(a), Some(b)) => a.strict_eq(b),
                (None, None) => true,
                _ => false,
            }
    }

    fn heap_bytes(&self) -> u64 {
        let state_b = self.state_root.as_os_str().len();
        let roots_b = std::mem::size_of_val(self.roots.as_slice())
            + self.roots.iter().map(|r| r.heap_bytes()).sum::<usize>();
        let words_b = self.words.as_ref().map_or(0, FileSig::heap_bytes);
        (std::mem::size_of::<Content>() + state_b + roots_b + words_b) as u64
    }
}

/// Which rows of a content a lane admits. A project that owns no row sees exactly what every other such project sees,
/// so they share one `Foreign` lane; only a project the rows name gets its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum View {
    /// The global lens: no project fence.
    All,
    /// A project some row is owned by.
    Own(String),
    /// A project no row is owned by.
    Foreign,
}

impl View {
    fn of(project: Option<&str>, owners: &BTreeSet<String>) -> Self {
        match project {
            None => View::All,
            Some(p) if owners.contains(p) => View::Own(p.to_string()),
            Some(_) => View::Foreign,
        }
    }
}

/// A held lane's key: the `state_root` whose cap bounds it, the content it was built from, and its view of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    state_root: PathBuf,
    content: Arc<Content>,
    view: View,
}

/// A built lane and what it was built from.
struct Held {
    /// The project owners named by the content's rows (shared by every view of one content).
    owners: Arc<BTreeSet<String>>,
    /// The lenses whose last read resolved here: a lane no lens reads any more is dropped at once.
    readers: BTreeSet<Lens>,
    /// Earliest `valid_until` ahead among its rows: at or past it the lane is rebuilt.
    until: f64,
    lane: Arc<store_resolve::Lane>,
    /// When a prompt last read it: past `store.held_lenses` the least recently read lane is evicted.
    used: f64,
    /// Entry files the build read and parsed.
    examined: usize,
    /// Inputs the walk could not read. A cached lens keeps them, so a warm hit does not silently
    /// report a clean walk over a store part of which it never opened.
    unread: Vec<crate::store_model::UnreadInput>,
    /// The entries the build parsed, `hook.stats` `rules.entries`.
    entries: usize,
    /// Cached non-entry overhead bytes owned by this lens (unread).
    meta_bytes: u64,
}

impl Held {
    fn compute_meta_bytes(unread: &[crate::store_model::UnreadInput]) -> u64 {
        let unread_b = std::mem::size_of_val(unread)
            + unread
                .iter()
                .map(|u| u.path.as_os_str().len() + u.why.capacity())
                .sum::<usize>();
        (std::mem::size_of::<store_resolve::Lane>() + unread_b) as u64
    }
}

const PARSED_FILE_CACHE_MAX: usize = 8192;

type ParsedFileKey = (ExactFileSig, &'static str, String);

/// Maximum distinct `state_root` partitions retained in [`PARSED_FILES`].
const PARSED_FILE_ROOTS_MAX: usize = 64;
/// Maximum distinct `state_root` entries retained in [`STATS`].
const STATS_ROOTS_MAX: usize = 256;

#[derive(Default)]
struct ParsedFileCache {
    map: HashMap<ParsedFileKey, (u64, Option<Arc<StoreEntry>>)>,
    clock: u64,
    last_used: u64,
}

impl ParsedFileCache {
    fn key(sig: &FileSig, root: &StoreRoot) -> ParsedFileKey {
        (sig.exact_key(), root.name, root.scope.clone())
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Insert `key` under this root's own cap, dropping the oldest quarter of THIS root's entries when
    /// full (a sibling root's entries are never collateral: the cap is per-root).
    fn insert(&mut self, key: ParsedFileKey, tick: u64, entry: Option<Arc<StoreEntry>>) {
        if self.map.len() >= PARSED_FILE_CACHE_MAX && !self.map.contains_key(&key) {
            // Drop the oldest 25% in one pass when full so repeated inserts never scan O(N) every call.
            let drop_n = (PARSED_FILE_CACHE_MAX / 4).max(1);
            let mut by_age: Vec<(u64, ParsedFileKey)> =
                self.map.iter().map(|(k, (u, _))| (*u, k.clone())).collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                self.map.remove(&old_key);
            }
        }
        self.map.insert(key, (tick, entry));
    }
}

fn lock_cell<T: Default>(cell: &'static OnceLock<Mutex<T>>) -> std::sync::MutexGuard<'static, T> {
    cell.get_or_init(|| Mutex::new(T::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct ParsedFileRoots {
    clock: u64,
    roots: HashMap<PathBuf, ParsedFileCache>,
}

static PARSED_FILES: OnceLock<Mutex<ParsedFileRoots>> = OnceLock::new();

fn parsed_files() -> std::sync::MutexGuard<'static, ParsedFileRoots> {
    lock_cell(&PARSED_FILES)
}

/// Look up a settled parsed store entry for `state_root` by `(ExactFileSig, root.name, root.scope)`.
pub(crate) fn lookup_parsed_file(
    state_root: &Path,
    sig: &FileSig,
    root: &StoreRoot,
) -> Option<Option<Arc<StoreEntry>>> {
    let key = ParsedFileCache::key(sig, root);
    let mut caches = parsed_files();
    let outer_tick = caches.clock.wrapping_add(1);
    caches.clock = outer_tick;
    let cache = caches.roots.get_mut(state_root)?;
    cache.last_used = outer_tick;
    let tick = cache.tick();
    cache.map.get_mut(&key).map(|(used, entry)| {
        *used = tick;
        entry.as_ref().map(Arc::clone)
    })
}

/// Cache a cleanly-read, settled parsed store entry under `state_root`'s own cap (never caches
/// unread/error files or racy writes).
pub(crate) fn store_parsed_file(
    state_root: &Path,
    sig: &FileSig,
    root: &StoreRoot,
    entry: Option<Arc<StoreEntry>>,
    wall: f64,
    racy: f64,
) {
    if wall - sig.changed_s() < racy {
        return;
    }
    let key = ParsedFileCache::key(sig, root);
    let mut caches = parsed_files();
    let outer_tick = caches.clock.wrapping_add(1);
    caches.clock = outer_tick;
    if caches.roots.len() >= PARSED_FILE_ROOTS_MAX && !caches.roots.contains_key(state_root) {
        let drop_n = (PARSED_FILE_ROOTS_MAX / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = caches
            .roots
            .iter()
            .map(|(k, v)| (v.last_used, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_root) in by_age.into_iter().take(drop_n) {
            caches.roots.remove(&old_root);
        }
    }
    let cache = caches.roots.entry(state_root.to_path_buf()).or_default();
    cache.last_used = outer_tick;
    let tick = cache.tick();
    cache.insert(key, tick, entry);
}

/// Lock-free O(1) heap-census snapshot of the held JIT lenses (`store_jit::HELD`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HeldSnapshot {
    lenses: usize,
    #[cfg(test)]
    bound_lenses: usize,
    bytes: u64,
}

static HELD_LENSES_NOW: AtomicUsize = AtomicUsize::new(0);
static HELD_BYTES_NOW: AtomicU64 = AtomicU64::new(0);

fn sync_held_snapshot(map: &HashMap<Key, Held>) {
    let lenses = map.len();
    let table_bytes = (map.capacity() * (std::mem::size_of::<(Key, Held)>() + 1)) as u64;
    let mut seen_content: HashSet<*const Content> = HashSet::new();
    let key_bytes: u64 = map
        .keys()
        .map(|k| {
            let content_b = if seen_content.insert(Arc::as_ptr(&k.content)) {
                k.content.heap_bytes()
            } else {
                0
            };
            let view_b = match &k.view {
                View::Own(p) => p.capacity() as u64,
                View::All | View::Foreign => 0,
            };
            content_b + view_b
        })
        .sum();
    let mut seen: HashSet<*const StoreEntry> = HashSet::new();
    let val_bytes: u64 = map
        .values()
        .map(|h| h.meta_bytes + h.lane.shared_heap_bytes(&mut seen) as u64)
        .sum();
    HELD_LENSES_NOW.store(lenses, Ordering::Relaxed);
    HELD_BYTES_NOW.store(table_bytes + key_bytes + val_bytes, Ordering::Relaxed);
}

/// Lock-free O(1) snapshot of held JIT lenses, LRU lens bound, and exact heap bytes.
fn held_snapshot() -> HeldSnapshot {
    HeldSnapshot {
        lenses: HELD_LENSES_NOW.load(Ordering::Relaxed),
        #[cfg(test)]
        bound_lenses: DEFAULT_HELD_LENSES,
        bytes: HELD_BYTES_NOW.load(Ordering::Relaxed),
    }
}

type Lens = (PathBuf, Option<String>);

fn held() -> std::sync::MutexGuard<'static, HashMap<Key, Held>> {
    static HELD: OnceLock<Mutex<HashMap<Key, Held>>> = OnceLock::new();
    lock_cell(&HELD)
}

/// Per-`state_root` cache telemetry for `store_jit`: tracks warm hits, cold builds, and pre-warm runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmStats {
    pub hits: u64,
    pub builds: u64,
    pub parses: u64,
    pub warmups: u64,
    pub lenses_warmed: usize,
}

/// Summary returned by [`warm`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmReport {
    pub lenses_warmed: usize,
    pub total_candidates: usize,
}

#[derive(Default)]
struct StatsRoots {
    clock: u64,
    roots: HashMap<PathBuf, (u64, WarmStats)>,
}

static STATS: OnceLock<Mutex<StatsRoots>> = OnceLock::new();

fn stats_map() -> std::sync::MutexGuard<'static, StatsRoots> {
    lock_cell(&STATS)
}

fn update_stats(state_root: &Path, update: impl FnOnce(&mut WarmStats)) {
    let mut map = stats_map();
    let tick = map.clock.wrapping_add(1);
    map.clock = tick;
    if map.roots.len() >= STATS_ROOTS_MAX && !map.roots.contains_key(state_root) {
        let drop_n = (STATS_ROOTS_MAX / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = map
            .roots
            .iter()
            .map(|(k, &(u, _))| (u, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_root) in by_age.into_iter().take(drop_n) {
            map.roots.remove(&old_root);
        }
    }
    let entry = map
        .roots
        .entry(state_root.to_path_buf())
        .or_insert((tick, WarmStats::default()));
    entry.0 = tick;
    update(&mut entry.1);
}

/// Current warm/cold telemetry for `state_root`.
pub fn stats_for(state_root: &Path) -> WarmStats {
    stats_map()
        .roots
        .get(state_root)
        .map(|(_, s)| *s)
        .unwrap_or_default()
}

pub fn owner_stats(state_root: &Path) -> serde_json::Value {
    let stats = stats_for(state_root);
    let snap = held_snapshot();
    let entries: usize = held()
        .iter()
        .filter(|(key, _)| key.state_root == state_root)
        .map(|(_, h)| h.entries)
        .sum();
    serde_json::json!({
        "generation": stats.builds,
        "parses": stats.parses,
        "rebuilds": stats.builds,
        "entries": entries,
        "lenses": snap.lenses,
        "bound_lenses": held_lenses(state_root),
        "bytes": snap.bytes,
        "watches": 0,
        "events": false,
    })
}

/// True once [`warm`] has completed for `state_root`.
pub fn is_warm(state_root: &Path) -> bool {
    stats_for(state_root).warmups > 0
}

/// Clear all cached JIT lenses, parsed-file cache, and telemetry (useful for tests or explicit cache invalidation).
pub fn clear_cache() {
    let mut guard = held();
    guard.clear();
    guard.shrink_to_fit();
    sync_held_snapshot(&guard);
    drop(guard);
    parsed_files().roots.clear();
    stats_map().roots.clear();
}

/// Discover sibling project store directories under `<fleet_home>/<project>/` when `state_root`
/// is `<fleet_home>/_global`. Uses only directory metadata (zero file reads), so a large
/// `registry.json` is never read during startup warm-up.
pub fn discover_project_stores(state_root: &Path) -> Vec<String> {
    if state_root.file_name().and_then(|n| n.to_str()) != Some("_global") {
        return Vec::new();
    }
    let Some(fleet_home) = state_root.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(fleet_home) else {
        return Vec::new();
    };
    let mut projects = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !crate::store_scope::valid_project(name) {
            continue;
        }
        let has_store = crate::store_model::SCAN_SUBDIRS
            .iter()
            .any(|sub| path.join(sub).is_dir())
            || path.join("adopted").is_dir();
        if has_store {
            projects.push(name.to_owned());
        }
    }
    projects.sort();
    projects
}

/// Pre-warm the global lens and any populated sibling project stores discovered under `state_root`.
pub fn warm_discovered(state_root: &Path, now: f64) -> WarmReport {
    let projects = discover_project_stores(state_root);
    warm(state_root, &projects, now)
}

/// Synchronously pre-warm the global lens and up to `store.held_lenses - 1` registered project lenses
/// for `state_root` at `now`. Safe on an empty or missing directory (yields an empty lane with
/// zero errors).
pub fn warm(state_root: &Path, projects: &[String], now: f64) -> WarmReport {
    let mut lenses_warmed = 0usize;
    let mut total_candidates = 0usize;
    let mut warm_one = |proj: Option<&str>| {
        lenses_warmed += 1;
        total_candidates += lane(state_root, proj, now).candidates().len();
    };
    warm_one(None);

    let project_cap = held_lenses(state_root).saturating_sub(1);
    let mut seen = HashSet::with_capacity(projects.len().min(project_cap));
    for project in projects {
        if seen.len() >= project_cap {
            break;
        }
        if seen.insert(project.as_str()) {
            warm_one(Some(project));
        }
    }

    update_stats(state_root, |entry| {
        entry.warmups += 1;
        entry.lenses_warmed = lenses_warmed;
    });

    WarmReport { lenses_warmed, total_candidates }
}

/// The JIT lane of `project`'s lens (`None`: global lens) at `now`: returns the held lane while its
/// roots, files, generic words, and `valid_until` horizon all still hold; else builds lock-free
/// and caches unless any signature is inside the `RACY_S` fresh-write window.
pub fn lane(state_root: &Path, project: Option<&str>, now: f64) -> Arc<store_resolve::Lane> {
    lane_read(state_root, project, now).lane
}

/// The JIT lane plus the read report behind it: how many entry files were examined and which
/// inputs existed but would not read. A caller that prints a verdict takes this, so an unread
/// store never reads as an empty one.
pub fn lane_read(state_root: &Path, project: Option<&str>, now: f64) -> LaneRead {
    lane_read_inner(state_root, project, now, false)
}

/// Fail-closed variant of [`lane_read`]: reuses the same warm `Held` lane when it carries no saved
/// unread errors and every file's full Unix stat identity `(dev, ino, len, mtime, ctime, mode)`
/// still matches, and rebuilds on permission/ctime changes (e.g. `chmod 000`) or saved unread
/// errors without poisoning the warm cache on unread errors.
pub fn lane_read_strict(state_root: &Path, project: Option<&str>, now: f64) -> LaneRead {
    lane_read_inner(state_root, project, now, true)
}

fn lane_read_inner(state_root: &Path, project: Option<&str>, now: f64, strict: bool) -> LaneRead {
    let roots = scoped_roots(state_root, &BTreeMap::new(), project);
    let (files, unread) = crate::store_model::scoped_walk(&roots);
    let lens: Lens = (state_root.to_path_buf(), project.map(str::to_string));
    let content = Content {
        state_root: state_root.to_path_buf(),
        roots: root_sigs(&roots, &files),
        words: FileSig::at(state_root.join("local-names.json")),
    };

    {
        let mut guard = held();
        // The owners of this content's rows, if any view of it is held: they decide this lens's view without a parse.
        let known = guard
            .iter()
            .find(|(k, _)| k.state_root == state_root && *k.content == content && (!strict || k.content.strict_eq(&content)))
            .map(|(k, h)| (k.content.clone(), h.owners.clone()));
        if let Some((shared, owners)) = known {
            let key = Key {
                state_root: state_root.to_path_buf(),
                content: shared,
                view: View::of(project, &owners),
            };
            if let Some(h) = guard
                .get_mut(&key)
                .filter(|h| now < h.until && (!strict || h.unread.is_empty()))
            {
                h.used = time::now();
                h.readers.insert(lens.clone());
                // A cache hit reuses the LANE, but the read report is this call's own: a walk that could
                // not open a dir now must not read as the clean walk the cached lane was built from.
                let mut unread_now = unread;
                unread_now.extend(h.unread.iter().cloned());
                let read = LaneRead {
                    lane: h.lane.clone(),
                    examined: h.examined,
                    unread: unread_now,
                };
                let before_len = guard.len();
                release(&mut guard, &lens, &key);
                if guard.len() != before_len {
                    sync_held_snapshot(&guard);
                }
                drop(guard);
                update_stats(state_root, |entry| {
                    entry.hits += 1;
                });
                return read;
            }
        }
    }

    // Lock-free walk/parse/build, reusing settled Arc<StoreEntry> across lenses and 1-file edits.
    let racy = racy_s(state_root);
    let read = crate::store_model::rows_of_read_shared(state_root, &roots, &files, racy, now);
    let unread = unread.into_iter().chain(read.unread).collect::<Vec<_>>();
    let rows = &read.rows;
    let owners: BTreeSet<String> = rows
        .iter()
        .map(|e| e.project_owner())
        .filter(|o| *o != "*")
        .map(str::to_string)
        .collect();
    let view = View::of(project, &owners);
    let generic = Generic::new(&host_generic_words(state_root));
    let built = Arc::new(store_resolve::Lane::from_shared(&read.rows, project, &generic, now));
    let until = next_expiry_shared(&read.rows, now);
    update_stats(state_root, |entry| {
        entry.builds += 1;
        entry.parses += read.parsed as u64;
    });

    let wall = time::now();
    if !read.unverified
        && !(strict && !unread.is_empty())
        && !content
            .roots
            .iter()
            .flat_map(|r| r.files.iter())
            .chain(content.words.iter())
            .any(|s| wall - s.changed_s() < racy)
    {
        let cap = held_lenses(state_root);
        let mut cached_unread = unread.clone();
        cached_unread.shrink_to_fit();
        let meta_bytes = Held::compute_meta_bytes(&cached_unread);
        let mut guard = held();
        // One copy of the content's signatures, however many views of it are held.
        let shared = guard
            .keys()
            .find(|k| k.state_root == state_root && *k.content == content && (!strict || k.content.strict_eq(&content)))
            .map(|k| k.content.clone())
            .unwrap_or_else(|| Arc::new(content));
        let key = Key {
            state_root: state_root.to_path_buf(),
            content: shared,
            view,
        };
        release(&mut guard, &lens, &key);
        while guard
            .iter()
            .filter(|(k, _)| k.state_root == state_root)
            .count()
            .saturating_add(usize::from(!guard.contains_key(&key)))
            > cap
        {
            let stalest = guard
                .iter()
                .filter(|(k, _)| k.state_root == state_root)
                .min_by(|a, b| a.1.used.total_cmp(&b.1.used))
                .map(|(k, _)| k.clone());
            match stalest {
                Some(k) => {
                    guard.remove(&k);
                }
                None => break,
            }
        }
        let mut readers = guard
            .remove(&key)
            .map(|h| h.readers)
            .unwrap_or_default();
        readers.insert(lens);
        guard.insert(
            key,
            Held {
                owners: Arc::new(owners),
                readers,
                until,
                lane: built.clone(),
                used: wall,
                examined: read.examined,
                unread: cached_unread,
                entries: read.rows.len(),
                meta_bytes,
            },
        );
        sync_held_snapshot(&guard);
    }
    LaneRead { lane: built, examined: read.examined, unread }
}

/// Each root's signature: the files the walk found under it, in walk order. A root with no file is left out.
fn root_sigs(roots: &[StoreRoot], files: &[crate::store_model::ScopedFile]) -> Vec<Arc<RootSig>> {
    let mut sigs: Vec<RootSig> = roots
        .iter()
        .map(|r| RootSig {
            root: r.clone(),
            files: Vec::new(),
        })
        .collect();
    for f in files {
        sigs[f.root_idx].files.push(f.sig.clone());
    }
    sigs.into_iter()
        .filter(|s| !s.files.is_empty())
        .map(|mut s| {
            s.files.shrink_to_fit();
            Arc::new(s)
        })
        .collect()
}

/// `lens` now reads `key`: it stops reading any other held lane, and a lane no lens reads any more is dropped, so a
/// store change leaves no stale copy behind.
fn release(guard: &mut HashMap<Key, Held>, lens: &Lens, key: &Key) {
    guard.retain(|k, h| {
        if k == key {
            return true;
        }
        h.readers.remove(lens);
        !h.readers.is_empty()
    });
}

/// A JIT lane with the read report it was built from.
pub struct LaneRead {
    pub lane: Arc<store_resolve::Lane>,
    /// Entry files whose text was read and parsed.
    pub examined: usize,
    /// Inputs the walk found but could not read: never counted as examined, never silently zero.
    pub unread: Vec<crate::store_model::UnreadInput>,
}

/// Resolve `text` against the stat-keyed JIT lane at `now`, returning ranked `(StoreEntry, score)`.
pub fn resolve_prompt_scored_at(
    state_root: &Path,
    text: &str,
    project: Option<&str>,
    now: f64,
    cap: usize,
) -> Vec<(StoreEntry, f64)> {
    let active_lane = lane(state_root, project, now);
    let census = Census::load_cached(state_root);
    let multi = store_resolve::rank_multi(state_root);
    active_lane
        .resolve(text, &census, multi, cap)
        .into_iter()
        .map(|(e, s)| (e.clone(), s))
        .collect()
}

/// Resolve `text` against the stat-keyed JIT lane at `now`, returning ranked entries.
pub fn resolve_prompt_at(
    state_root: &Path,
    text: &str,
    project: Option<&str>,
    now: f64,
) -> Vec<StoreEntry> {
    resolve_prompt_scored_at(
        state_root,
        text,
        project,
        now,
        resolve_prompt_cap(state_root),
    )
        .into_iter()
        .map(|(e, _)| e)
        .collect()
}

/// The earliest `valid_until` after `now` among shared `rows`, or `f64::INFINITY`.
fn next_expiry_shared(rows: &[Arc<StoreEntry>], now: f64) -> f64 {
    rows.iter()
        .filter_map(|e| {
            let until = e.valid_until.trim();
            (!until.is_empty() && until.is_ascii())
                .then(|| time::iso_epoch(until))
                .flatten()
        })
        .filter(|t| *t > now)
        .fold(f64::INFINITY, f64::min)
}

/// The resolved store lanes held per lens (store root, scope), from the lock-free snapshot each change to the held map
/// writes ([`held_snapshot`]), plus the bounded parsed-file caches (`PARSED_FILES`, one per `state_root`, summed),
/// read non-blocking.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let s = held_snapshot();
    let lanes = fleetd_infra::heap::Reading::new("store.jit.lanes", "store_jit.rs:HELD", "store.held_lenses")
        .entries(s.lenses)
        .bytes(s.bytes);
    let parsed_base = fleetd_infra::heap::Reading::new(
        "store.jit.parsed_files",
        "store_jit.rs:PARSED_FILES",
        "PARSED_FILE_CACHE_MAX",
    )
    .bound(PARSED_FILE_CACHE_MAX);
    // The parsed-file cache is partitioned per `state_root`; the census reports the sum across roots.
    let parsed = match PARSED_FILES.get() {
        Some(lock) => parsed_base.read(lock, |r, caches| {
            fleetd_infra::heap::take_sampled();
            let entry_size =
                std::mem::size_of::<(ParsedFileKey, (u64, Option<Arc<StoreEntry>>))>() + 1;
            let mut entries = 0usize;
            let mut bytes = 0u64;
            for cache in caches.roots.values() {
                let table_bytes = cache.map.capacity().saturating_mul(entry_size) as u64;
                let items_bytes = fleetd_infra::heap::sampled(
                    cache.map.len(),
                    cache.map.iter(),
                    |(((path, _), _, scope), (_, entry))| {
                        let entry_b = entry.as_ref().map_or(0, |e| {
                            (2 * std::mem::size_of::<usize>())
                                .saturating_add(std::mem::size_of::<StoreEntry>())
                                .saturating_add(e.heap_bytes())
                        });
                        path.capacity()
                            .saturating_add(scope.capacity())
                            .saturating_add(entry_b)
                    },
                );
                entries = entries.saturating_add(cache.map.len());
                bytes = bytes.saturating_add(table_bytes).saturating_add(items_bytes as u64);
            }
            r.entries(entries).bytes(bytes)
        }),
        None => parsed_base.entries(0).bytes(0),
    };
    let parsed_roots_base = fleetd_infra::heap::Reading::new(
        "store.jit.parsed_roots",
        "store_jit.rs:PARSED_FILES",
        "PARSED_FILE_ROOTS_MAX",
    )
    .bound(PARSED_FILE_ROOTS_MAX);
    let parsed_roots = match PARSED_FILES.get() {
        Some(lock) => parsed_roots_base.read(lock, |r, caches| r.entries(caches.roots.len())),
        None => parsed_roots_base.entries(0),
    };
    let stats_roots_base = fleetd_infra::heap::Reading::new(
        "store.jit.stats_roots",
        "store_jit.rs:STATS",
        "STATS_ROOTS_MAX",
    )
    .bound(STATS_ROOTS_MAX);
    let stats_roots = match STATS.get() {
        Some(lock) => stats_roots_base.read(lock, |r, stats| r.entries(stats.roots.len())),
        None => stats_roots_base.entries(0),
    };
    vec![lanes, parsed, parsed_roots, stats_roots]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn root(tag: &str) -> (PathBuf, PathBuf) {
        let home = std::env::temp_dir()
            .join(format!("current-jit-lane-{tag}-{}", std::process::id()))
            .join("home");
        let _ = fs::remove_dir_all(&home);
        let state_root = home.join(".fleet").join("_global");
        let premises = state_root.join("premises");
        fs::create_dir_all(&premises).unwrap();
        (state_root, premises)
    }

    fn prior(dir: &Path, id: &str, keywords: &str, valid_until: &str) -> PathBuf {
        let path = dir.join(format!("prior-{id}.md"));
        let until = if valid_until.is_empty() {
            String::new()
        } else {
            format!("  valid_until: {valid_until}\n")
        };
        fs::write(
            &path,
            format!(
                "---\nname: prior-{id}\nmetadata:\n  type: prior\n  id: {id}\n  statement: {id} holds.\n  confidence: 1.00\n  \
                 load_class: jit\n  status: live\n  keywords: {keywords}\n{until}  stated_ts: 2026-11-01T00:00:00Z\n---\n\n{id} holds.\n"
            ),
        )
        .unwrap();
        path
    }

    fn settle(path: &Path) {
        let then = SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(then)
            .unwrap();
    }

    fn ids(state_root: &Path, text: &str, now: f64) -> Vec<String> {
        resolve_prompt_at(state_root, text, None, now)
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    #[cfg(unix)]
    fn unreadable(path: &Path, yes: bool) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if yes { 0o000 } else { 0o644 }),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unchanged_store_is_not_read_again_on_the_next_prompt() {
        let (state_root, premises) = root("unchanged");
        let path = prior(&premises, "flux-capacitor-drift", "flux capacitor", "");
        settle(&path);
        let now = time::now();
        assert_eq!(
            ids(&state_root, "the flux capacitor broke again", now),
            ["flux-capacitor-drift"]
        );
        unreadable(&path, true);
        let again = ids(&state_root, "the flux capacitor broke again", now + 1.0);
        unreadable(&path, false);
        assert_eq!(
            again,
            ["flux-capacitor-drift"],
            "the second prompt read the store again"
        );
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn an_edit_an_addition_and_a_removal_reach_the_next_prompt() {
        let (state_root, premises) = root("changed");
        let path = prior(&premises, "warp-coil-heat", "warp coil", "");
        settle(&path);
        let now = time::now();
        assert_eq!(
            ids(&state_root, "the warp coil runs hot", now),
            ["warp-coil-heat"]
        );
        prior(
            &premises,
            "warp-coil-heat",
            "plasma conduit,plasma conduit leak",
            "",
        );
        assert!(ids(&state_root, "the warp coil runs hot", now).is_empty());
        assert_eq!(
            ids(&state_root, "a plasma conduit leak", now),
            ["warp-coil-heat"]
        );
        let added = prior(
            &premises,
            "dilithium-crystal-crack",
            "dilithium crystal",
            "",
        );
        settle(&added);
        settle(&path);
        assert_eq!(
            ids(&state_root, "the dilithium crystal cracked", now),
            ["dilithium-crystal-crack"]
        );
        fs::remove_file(&added).unwrap();
        assert!(ids(&state_root, "the dilithium crystal cracked", now).is_empty());
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_valid_until_and_a_racy_write_rebuild_the_lane() {
        let (state_root, premises) = root("expiry");
        let now = time::now();
        let until = time::iso_utc(now + 600.0).unwrap();
        let path = prior(&premises, "tachyon-pulse-window", "tachyon pulse", &until);
        settle(&path);
        assert_eq!(
            ids(&state_root, "send a tachyon pulse", now),
            ["tachyon-pulse-window"]
        );
        assert!(
            ids(&state_root, "send a tachyon pulse", now + 1200.0).is_empty(),
            "held past its valid_until"
        );
        let fresh = prior(&premises, "subspace-relay-lag", "subspace relay", "");
        assert_eq!(
            ids(&state_root, "the subspace relay lags", now),
            ["subspace-relay-lag"]
        );
        unreadable(&fresh, true);
        let again = ids(&state_root, "the subspace relay lags", now);
        unreadable(&fresh, false);
        assert!(again.is_empty(), "a racy signature was held");
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn warm_preloads_settled_store_so_first_resolve_has_zero_cold_builds() {
        let (state_root, premises) = root("prewarm");
        let path = prior(&premises, "chrono-crystal-sync", "chrono crystal", "");
        settle(&path);
        let now = time::now();
        assert!(!is_warm(&state_root));

        let report = warm(&state_root, &[], now);
        assert!(is_warm(&state_root));
        assert_eq!(report.lenses_warmed, 1);
        assert_eq!(report.total_candidates, 1);

        let before = stats_for(&state_root);
        assert_eq!(before.warmups, 1);
        assert_eq!(before.builds, 1);
        assert_eq!(before.hits, 0);

        let hits = ids(&state_root, "sync the chrono crystal", now + 1.0);
        assert_eq!(hits, ["chrono-crystal-sync"]);

        let after = stats_for(&state_root);
        assert_eq!(
            after.builds, before.builds,
            "first resolve after warm() must not trigger a cold build"
        );
        assert_eq!(after.hits, before.hits + 1);

        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn held_snapshot_tracks_bytes_and_enforces_lru_lens_bound() {
        let (state_root, premises) = root("snapshot-bound");
        let fleet_home = state_root.parent().unwrap();
        let big = "b".repeat(16_384);
        let global_path = premises.join("prior-global-big.md");
        fs::write(
            &global_path,
            format!(
                "---\nname: prior-global-big\nmetadata:\n  type: prior\n  id: global-big\n  statement: {big}\n  confidence: 1.00\n  load_class: jit\n  status: live\n  keywords: globalbig\n  stated_ts: 2026-11-01T00:00:00Z\n---\n\n{big}\n"
            ),
        )
        .unwrap();
        settle(&global_path);
        let now = time::now();

        for i in 0..10usize {
            let proj = format!("proj-{i}");
            let pdir = fleet_home.join(&proj).join("premises");
            fs::create_dir_all(&pdir).unwrap();
            let pfile = prior(&pdir, &format!("p-{i}"), &format!("projkey{i}"), "");
            settle(&pfile);
            let _ = lane(&state_root, Some(&proj), now);
        }

        let snap = held_snapshot();
        assert_eq!(snap.bound_lenses, DEFAULT_HELD_LENSES);
        let own = held().iter().filter(|(k, _)| k.state_root == state_root).count();
        assert!(
            own > 0 && own <= DEFAULT_HELD_LENSES,
            "held lenses must stay bounded at DEFAULT_HELD_LENSES ({DEFAULT_HELD_LENSES}), got {own} of {snap:?}"
        );
        assert!(
            snap.bytes >= 16_384,
            "held_snapshot must report real cached lane bytes, got {snap:?}"
        );
        let stats = owner_stats(&state_root);
        assert!(stats["bytes"].as_u64().is_some_and(|b| b >= 16_384), "{stats}");
        assert_eq!(stats["bound_lenses"], DEFAULT_HELD_LENSES, "{stats}");
        let _ = fs::remove_dir_all(fleet_home.parent().unwrap());
    }

    #[test]
    fn one_states_roots_lanes_never_evict_another_states_root_held_lane() {
        let (root_a, premises_a) = root("per-root-a");
        let (root_b, premises_b) = root("per-root-b");
        let a_file = prior(&premises_a, "a-lane", "a-key", "");
        let b_file = prior(&premises_b, "b-lane", "b-key", "");
        settle(&a_file);
        settle(&b_file);
        let now = time::now();

        // Each root holds exactly one lane of its own.
        let _ = lane(&root_a, None, now);
        std::thread::sleep(Duration::from_millis(2));
        let _ = lane(&root_b, None, now);
        let held_of = |state_root: &Path| {
            held().iter().filter(|(k, _)| k.state_root == state_root).count()
        };
        assert_eq!(held_of(&root_a), 1);
        assert_eq!(held_of(&root_b), 1);

        // Fill root A past its own cap with sibling project lanes of its own: A's LRU bound is A's cap over A's
        // lanes, and evicting past it reaches only A's lanes.
        let fleet_home_a = root_a.parent().unwrap();
        let cap = held_lenses(&root_a);
        for i in 0..=(DEFAULT_HELD_LENSES + 2) {
            let proj = format!("proj-{i}");
            let pdir = fleet_home_a.join(&proj).join("premises");
            fs::create_dir_all(&pdir).unwrap();
            let pf = prior(&pdir, &format!("p-{i}"), &format!("akey{i}"), "");
            settle(&pf);
            let _ = lane(&root_a, Some(&proj), now);
        }
        assert!(
            held_of(&root_a) <= cap,
            "root A held {} lanes past its own cap {cap}",
            held_of(&root_a)
        );
        assert_eq!(
            held_of(&root_b),
            1,
            "root A filling its own cap evicted root B's held lane: each root's cap must be enforced against its OWN held map"
        );

        // Root B's lane is still the one it held: a read of it is a warm hit, not a rebuild.
        let _ = lane(&root_b, None, now);
        let stats = stats_for(&root_b);
        assert_eq!(
            (stats.hits, stats.builds),
            (1, 1),
            "root B rebuilt a lane root A should never have evicted: {stats:?}"
        );
        let _ = fs::remove_dir_all(root_a.parent().unwrap().parent().unwrap());
        let _ = fs::remove_dir_all(root_b.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn r6_jit_lenses_share_entries_rebuild_incrementally_and_invalidate_on_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let thread_rchar = || -> u64 {
            let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            io.lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .expect("rchar line")
                .trim()
                .parse()
                .expect("parse rchar")
        };

        let (state_root, premises) = root("r6-shared-jit");
        let fleet_home = state_root.parent().unwrap();
        let pad = "x".repeat(8_192);
        let mut files = Vec::new();
        for i in 0..200usize {
            let p = premises.join(format!("prior-r6-{i:03}.md"));
            fs::write(
                &p,
                format!(
                    "---\nname: prior-r6-{i:03}\nmetadata:\n  type: prior\n  id: r6-{i:03}\n  statement: Statement for r6-{i:03}\n  confidence: 0.95\n  load_class: jit\n  status: live\n  keywords: r6kw{i:03}, sharedtoken\n  project: \"*\"\n  stated_ts: 2026-11-01T00:00:00Z\n---\n\n{pad}\n"
                ),
            )
            .unwrap();
            settle(&p);
            files.push(p);
        }
        for p in ["alpha", "beta", "gamma", "delta"] {
            let pdir = fleet_home.join(p).join("premises");
            fs::create_dir_all(&pdir).unwrap();
            let pf = prior(&pdir, &format!("only-{p}"), &format!("onlykw{p}"), "");
            settle(&pf);
        }

        let now = time::now();
        let _ = lane(&state_root, Some("alpha"), now);
        let after_one = held_snapshot().bytes;
        for p in ["beta", "gamma", "delta"] {
            let _ = lane(&state_root, Some(p), now);
        }
        let after_four = held_snapshot().bytes;
        let extra_for_3_lenses = after_four.saturating_sub(after_one);
        assert!(
            extra_for_3_lenses < 1_500_000,
            "3 additional project lenses added {extra_for_3_lenses} bytes (after_one={after_one}, after_four={after_four}) instead of sharing global StoreEntry Arcs"
        );

        // 1-file edit must rebuild incrementally (only reading/parsing the 1 changed file).
        let edited = &files[42];
        fs::write(
            edited,
            format!(
                "---\nname: prior-r6-042\nmetadata:\n  type: prior\n  id: r6-042\n  statement: Edited statement for r6-042\n  confidence: 0.95\n  load_class: jit\n  status: live\n  keywords: r6kw042, editedtoken42\n  project: \"*\"\n  stated_ts: 2026-11-01T00:00:00Z\n---\n\n{pad}\n"
            ),
        )
        .unwrap();
        settle(edited);
        let parses_before = stats_for(&state_root).parses;
        let rchar_before = thread_rchar();
        let rebuilt = lane(&state_root, Some("alpha"), now + 1.0);
        let rchar_delta = thread_rchar().saturating_sub(rchar_before);
        let parses_delta = stats_for(&state_root).parses - parses_before;
        assert!(
            rebuilt.resolve("editedtoken42", &Census::default(), false, 4).iter().any(|(e, _)| e.id == "r6-042"),
            "edited entry must be visible immediately after incremental rebuild"
        );
        assert!(
            rchar_delta < 96_000 && parses_delta <= 2,
            "1-file edit across 200-file store read {rchar_delta} bytes and parsed {parses_delta} files instead of incremental 1-file parse"
        );

        // chmod 000 on a cached settled file must invalidate lane_read_strict (and ParsedFileCache)
        // and surface unread (never fail open), while preserving non-strict FileSig semantics.
        let target = &files[7];
        fs::set_permissions(target, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(target).is_err() {
            let read = lane_read_strict(&state_root, Some("alpha"), now + 2.0);
            fs::set_permissions(target, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                !read.unread.is_empty(),
                "chmod 000 on a warm cached store file must invalidate lane_read_strict and report unread"
            );
        } else {
            fs::set_permissions(target, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _ = fs::remove_dir_all(fleet_home.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn r6_codex_6378_strict_lane_retries_held_unread_errors() {
        use std::os::unix::fs::PermissionsExt;

        let (state_root, premises) = root("r6-codex-6378-strict-retry");
        let ok_file = prior(&premises, "strict-retry-ok", "strictretrykw", "");
        settle(&ok_file);
        let heuristics = state_root.join("heuristics");
        fs::create_dir_all(&heuristics).unwrap();

        let now = time::now();
        fs::set_permissions(&heuristics, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&heuristics).is_ok() {
            fs::set_permissions(&heuristics, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
            return;
        }

        // Non-strict lane_read caches the Held lane along with the saved walk unread error.
        let cached_err = lane_read(&state_root, None, now);
        assert!(
            !cached_err.unread.is_empty(),
            "initial non-strict read with chmod 000 dir must record unread"
        );

        // Still unreadable: lane_read_strict must retry (not serve stale/duplicated h.unread).
        let builds_before_still = stats_for(&state_root).builds;
        let strict_still = lane_read_strict(&state_root, None, now + 0.5);
        assert!(
            stats_for(&state_root).builds > builds_before_still,
            "lane_read_strict must retry when held lane carries saved unread errors"
        );
        assert_eq!(
            strict_still.unread.len(),
            1,
            "live strict retry must report exact live unread without duplicating saved h.unread: {:?}",
            strict_still.unread
        );

        // Restore directory readability (still empty so FileSig list is unchanged!):
        // lane_read_strict must retry and recover cleanly with zero unread.
        fs::set_permissions(&heuristics, fs::Permissions::from_mode(0o755)).unwrap();
        let builds_before_recover = stats_for(&state_root).builds;
        let strict_recovered = lane_read_strict(&state_root, None, now + 1.0);
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());

        assert!(
            stats_for(&state_root).builds > builds_before_recover,
            "lane_read_strict must retry cached lane with saved unread errors after dir recovers"
        );
        assert!(
            strict_recovered.unread.is_empty(),
            "lane_read_strict must clear stale saved unread errors once readable, got: {:?}",
            strict_recovered.unread
        );
    }

    fn lane_ids(state_root: &Path, project: &str, text: &str, now: f64) -> Vec<String> {
        resolve_prompt_at(state_root, text, Some(project), now)
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    #[test]
    fn projects_over_one_store_share_one_lane_and_a_store_change_rebuilds_it_once() {
        let (state_root, premises) = root("shared");
        let path = prior(&premises, "nebula-drift", "nebula drift", "");
        settle(&path);
        let now = time::now();
        let builds = |state_root: &Path| stats_for(state_root).builds;
        let before = builds(&state_root);
        assert_eq!(lane_ids(&state_root, "alpha", "the nebula drift grows", now), ["nebula-drift"]);
        assert_eq!(lane_ids(&state_root, "beta", "the nebula drift grows", now), ["nebula-drift"]);
        assert_eq!(
            builds(&state_root) - before,
            1,
            "two projects over one store built the lane twice: the cache is keyed by the project, not the store"
        );
        let shared = held()
            .keys()
            .filter(|k| k.state_root == state_root)
            .count();
        assert_eq!(shared, 1, "two projects over one store hold {shared} lanes");

        let added = prior(&premises, "ion-storm-front", "ion storm", "");
        settle(&added);
        let changed = builds(&state_root);
        assert_eq!(lane_ids(&state_root, "alpha", "an ion storm front", now), ["ion-storm-front"]);
        assert_eq!(lane_ids(&state_root, "beta", "an ion storm front", now), ["ion-storm-front"]);
        assert_eq!(
            builds(&state_root) - changed,
            1,
            "one store change rebuilt the shared lane more than once"
        );
        let after = held()
            .keys()
            .filter(|k| k.state_root == state_root)
            .count();
        assert_eq!(after, 1, "the lane of the store before the change is still held");

        // A row owned by one project splits the views: alpha sees its own row, beta never does.
        let own = premises.join("prior-alpha-warp-trim.md");
        fs::write(
            &own,
            "---\nname: prior-alpha-warp-trim\nmetadata:\n  type: prior\n  id: alpha-warp-trim\n  statement: alpha trims warp.\n  \
             confidence: 1.00\n  load_class: jit\n  status: live\n  keywords: warp trim\n  project: alpha\n  \
             stated_ts: 2026-11-01T00:00:00Z\n---\n\nalpha trims warp.\n",
        )
        .unwrap();
        settle(&own);
        assert_eq!(lane_ids(&state_root, "alpha", "the warp trim slips", now), ["alpha-warp-trim"]);
        assert!(lane_ids(&state_root, "beta", "the warp trim slips", now).is_empty());
        assert!(lane_ids(&state_root, "gamma", "the warp trim slips", now).is_empty());
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn the_held_lane_count_is_the_store_held_lenses_setting() {
        let (state_root, _) = root("heldcap");
        assert_eq!(held_lenses(&state_root), DEFAULT_HELD_LENSES);
        fs::write(state_root.join("settings.json"), r#"{"store.held_lenses": 3}"#).unwrap();
        assert_eq!(held_lenses(&state_root), 3);
        fs::write(state_root.join("settings.json"), r#"{"store.held_lenses": 0}"#).unwrap();
        assert_eq!(held_lenses(&state_root), DEFAULT_HELD_LENSES);
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn store_jit_census_reports_bounded_parsed_file_cache() {
        let (state_root, premises) = root("parsed-census");
        let file = prior(&premises, "parsed-census-item", "census cache", "");
        settle(&file);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let got = lane_ids(&state_root, "alpha", "check census cache", now);
        assert_eq!(got, ["parsed-census-item"]);

        // Retry briefly if a sibling parallel test (e.g. the 200-file r6 rebuild test)
        // momentarily holds the process-global PARSED_FILES lock while census() calls try_lock().
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let parsed = loop {
            let readings = census();
            let reading = readings
                .into_iter()
                .find(|r| r.owner == "store.jit.parsed_files")
                .expect("missing store.jit.parsed_files in store_jit::census()");
            if reading.skipped.is_none() || std::time::Instant::now() >= deadline {
                break reading;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(parsed.skipped, None, "expected non-skipped reading: {parsed:?}");
        assert_eq!(parsed.bound, Some(PARSED_FILE_CACHE_MAX), "{parsed:?}");
        assert!(
            parsed.entries >= 1 && parsed.entries <= PARSED_FILE_CACHE_MAX,
            "expected 1..={PARSED_FILE_CACHE_MAX} cached parsed files: {parsed:?}"
        );
        assert!(
            parsed.bytes.is_some_and(|b| b > 0),
            "expected non-zero bytes for store.jit.parsed_files: {parsed:?}"
        );
        let _ = fs::remove_dir_all(state_root.parent().unwrap().parent().unwrap());
    }
}
