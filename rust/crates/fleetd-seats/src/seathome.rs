//! LOCAL REFS ONLY, no fetch: `behind` is as of the repository's last fetch. COST: at most every [`TTL_KEY`] seconds,
//! however many seats share a home or pages load, three stats of its git folder; one `git status` when they say its HEAD
//! or index moved, else one in [`UNMOVED_HOLDS`]; and one `rev-list --count` more only when its HEAD or its trunk moved
//! (fleetd-infra's count cache).

use fleetd_infra::filecache::FileStamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds one home's reading is served before it is read again.
const TTL_DEFAULT_S: u64 = 300;
/// How many of those seconds a `git status` answer is good for while the home's HEAD and index stand still. A plain
/// edit moves neither, so its dirt is told at most this late: an hour.
const UNMOVED_HOLDS: u32 = 12;
/// The bound on one git call: a read that runs past it is unknown.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a checkout says, whoever's home it is.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Checkout {
    behind: Option<i64>,
    /// `Some(None)`: detached HEAD. Three states, so serde keeps them apart (`branch` helpers below).
    #[serde(with = "branch_wire")]
    branch: Option<Option<String>>,
    dirty: Option<bool>,
    /// Why something above is `None`.
    why: Option<String>,
    repo: String,
    /// HEAD's commit, None before the first one.
    head: Option<String>,
    /// The trunk commit `behind` counts against; a kept answer is reused only while it still resolves to this.
    base: Option<String>,
}

/// `branch` on the wire: `null` unread, `""` detached, the name otherwise — a branch name is never empty.
mod branch_wire {
    use serde::{Deserialize, Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(b: &Option<Option<String>>, s: S) -> Result<S::Ok, S::Error> {
        match b {
            None => s.serialize_none(),
            Some(None) => s.serialize_some(""),
            Some(Some(name)) => s.serialize_some(name),
        }
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Ok(match Option::<String>::deserialize(d)? {
            None => None,
            Some(name) if name.is_empty() => Some(None),
            Some(name) => Some(Some(name)),
        })
    }
}

/// One seat's home. `lane`: `Some("")` for no lane (detached, the trunk, or the seat's own home branch).
#[derive(Debug, Clone)]
pub struct Home {
    pub behind: Option<i64>,
    pub lane: Option<String>,
    pub dirty: Option<bool>,
    pub why: Option<String>,
}

impl Home {
    fn unread(why: &str) -> Self {
        Self { behind: None, lane: None, dirty: None, why: Some(why.to_owned()) }
    }

    /// The column's words: `3 behind, lane lane/x, dirty`, or `unknown` when nothing read.
    pub fn words(&self) -> String {
        if self.behind.is_none() && self.lane.is_none() && self.dirty.is_none() {
            return "unknown".to_owned();
        }
        let behind = self.behind.map_or_else(|| "behind unknown".to_owned(), |n| format!("{n} behind"));
        let lane = match self.lane.as_deref() {
            None => "lane unknown".to_owned(),
            Some("") => "no lane".to_owned(),
            Some(l) => format!("lane {l}"),
        };
        let dirty = match self.dirty { None => "dirty unknown", Some(true) => "dirty", Some(false) => "clean" };
        format!("{behind}, {lane}, {dirty}")
    }

    pub fn json(&self) -> Value {
        json!({"behind": self.behind, "lane": self.lane, "dirty": self.dirty, "why": self.why})
    }
}

/// One bounded git call.
fn git(top: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.trustctime=false", "-C"]).arg(top).args(args)
        .env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE");
    let ran = fleetd_infra::child::bounded(&mut cmd, None, GIT_TIMEOUT).map_err(|e| format!("git did not run: {e}"))?;
    if !ran.finished() {
        return Err(format!("git did not finish in {}s", GIT_TIMEOUT.as_secs()));
    }
    if !ran.ok() {
        return Err(ran.err_text().trim().chars().take(200).collect());
    }
    Ok(ran.out_text())
}

/// What moves when a home commits, switches, resets, stages or merges: its HEAD, HEAD's log and its index.
type Stamp = [Option<FileStamp>; 3];

fn stamp(path: &Path) -> Option<Stamp> {
    let (own, _) = fleetd_infra::revlist_cache::gitdirs_no_spawn(path)?;
    let of = |name: &str| std::fs::symlink_metadata(own.join(name)).ok().map(|m| FileStamp::from_meta(&m));
    Some([of("HEAD"), of("logs/HEAD"), of("index")])
}

/// One `git status` for HEAD, branch and dirt; an answer with a `why` is not one to keep.
fn status(path: &Path) -> Checkout {
    let mut out = Checkout::default();
    if !path.is_dir() {
        out.why = Some("the home folder is not there".to_owned());
        return out;
    }
    let status = match git(path, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"]) {
        Ok(s) => s,
        Err(why) => { out.why = Some(why); return out; }
    };
    let mut dirty = false;
    for row in status.split('\0').filter(|r| !r.is_empty()) {
        if let Some(oid) = row.strip_prefix("# branch.oid ") {
            out.head = (oid != "(initial)").then(|| oid.to_owned());
        } else if let Some(name) = row.strip_prefix("# branch.head ") {
            out.branch = Some((name != "(detached)").then(|| name.to_owned()));
        } else if !row.starts_with('#') {
            dirty = true;
        }
    }
    out.dirty = Some(dirty);
    out
}

/// `out` with its count against the trunk, from the cache.
fn counted(path: &Path, mut out: Checkout) -> Checkout {
    if out.why.is_some() { return out; }
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(path).unwrap_or_else(|| path.to_path_buf());
    let common = fleetd_infra::revlist_cache::gitdirs_no_spawn(&top).map(|(_, common)| common);
    out.repo = common.as_deref().and_then(Path::parent).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // The trunk the home refresh counts against (fleetd_infra::trunk), read without a fetch.
    let base = fleetd_infra::trunk::start_from(&top, None).ok().flatten().map(|t| t.sha);
    out.base = base.clone();
    let (Some(head), Some(base)) = (out.head.clone(), base) else {
        out.why = Some("no HEAD commit, or no origin/main or origin/HEAD to count against".to_owned());
        return out;
    };
    let cache_repo = common.unwrap_or_else(|| top.clone());
    match fleetd_infra::revlist_cache::count_one_way(&cache_repo, &head, &base, || {
        git(&top, &["rev-list", "--count", &format!("{head}..{base}")])
            .and_then(|w| w.trim().parse::<u64>().map_err(|e| format!("git rev-list answered no number: {e}")))
    }) {
        Ok(n) => out.behind = i64::try_from(n).ok(),
        Err(why) => out.why = Some(why),
    }
    out
}

/// One home's kept answer: what it last told, the `git status` under it, and the home's stamp from before it ran.
struct Read {
    at: Instant,
    told: Checkout,
    /// The `git status` below it: when it ran, what it said, and the home's stamp from before it.
    asked: Instant,
    /// `asked` as unix seconds, for the snapshot; a reused status keeps its own, never the recount's.
    asked_s: f64,
    status: Checkout,
    stamp: Option<Stamp>,
    /// A snapshot-restored entry whose status is already past [`UNMOVED_HOLDS`]: it verifies, then re-asks.
    stale_ask: bool,
}

type Kept = Arc<Mutex<Option<Read>>>;
type Homes = Mutex<HashMap<PathBuf, Kept>>;

static CACHE: OnceLock<Homes> = OnceLock::new();

/// Whether the trunk `path` resolves to now is still `expected` — the ref a kept `behind` counted against. A fetch
/// moves it without touching the home's stamp, so this is asked on every reuse; the resolve is the same no-spawn read
/// `counted` pays, and a `behind` between two unchanged commits cannot change (revlist_cache's own guarantee).
fn trunk_same(path: &Path, expected: Option<&str>) -> bool {
    let Some(expected) = expected else { return false };
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(path).unwrap_or_else(|| path.to_path_buf());
    fleetd_infra::trunk::start_from(&top, None).ok().flatten().is_some_and(|t| t.sha == expected)
}

fn cached_in(cache: &Homes, path: &Path, ttl: Duration, snap: Option<&Snap>) -> Checkout {
    if let Some(snap) = snap {
        snap.ensure_loaded(cache, ttl);
    }
    // One lock a home: a slow one does not hold up the others' cached answers, and two who ask for the same one (the board
    // and the console, together after a start) share one read.
    let kept = Arc::clone(cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(path.to_path_buf()).or_default());
    let mut kept = kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(held) = kept.as_ref().filter(|held| held.at.elapsed() < ttl) {
        return held.told.clone();
    }
    let now = stamp(path);
    let prior = kept.take().filter(|held| {
        now.is_some() && held.stamp == now && held.status.why.is_none() && !held.stale_ask && held.asked.elapsed() < ttl * UNMOVED_HOLDS
    });
    let (asked, asked_s, status, prev) = match prior {
        Some(held) => (held.asked, held.asked_s, held.status, Some(held.told)),
        None => (Instant::now(), unix_now_s(), status(path), None),
    };
    // An unmoved home's status is reused, and its count too while the trunk still names the commit it counted against;
    // anything else is `counted` fresh, exactly as before the snapshot existed.
    let (told, changed) = match prev {
        Some(t) if t.why.is_none() && trunk_same(path, t.base.as_deref()) => (t, false),
        Some(_) | None => (counted(path, status.clone()), true),
    };
    *kept = Some(Read { at: Instant::now(), told: told.clone(), asked, asked_s, status, stamp: now, stale_ask: false });
    if changed {
        if let (Some(snap), Some(read)) = (snap, kept.as_ref()) {
            snap.put(path, read);
        }
    }
    told
}

fn cached(path: &Path, ttl: Duration, snap: Option<&Snap>) -> Checkout {
    cached_in(CACHE.get_or_init(Default::default), path, ttl, snap)
}

const WARM_WORKERS: usize = 8;

pub fn warm_all(global_dir: Option<&Path>, paths: &[PathBuf]) {
    let snap = global_dir.map(snap_for);
    let ttl = Duration::from_secs(TTL_DEFAULT_S);
    let cache = CACHE.get_or_init(Default::default);
    let ask = |path: &PathBuf| {
        #[cfg(test)]
        let _flight = WarmFlight::enter();
        let _ = cached_in(cache, path, ttl, snap.as_deref());
    };
    // A handful of homes is not worth threads: the row loop's own asks are soon enough.
    if paths.len() < 4 {
        for path in paths {
            ask(path);
        }
        return;
    }
    let workers = WARM_WORKERS.min(paths.len());
    let snap = snap.as_deref();
    std::thread::scope(|scope| {
        for chunk in paths.chunks(paths.len().div_ceil(workers)) {
            scope.spawn(move || {
                for path in chunk {
                    #[cfg(test)]
                    let _flight = WarmFlight::enter();
                    let _ = cached_in(cache, path, ttl, snap);
                }
            });
        }
    });
}

#[cfg(test)]
static WARM_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static WARM_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
struct WarmFlight;
#[cfg(test)]
impl WarmFlight {
    fn enter() -> WarmFlight {
        let n = WARM_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        WARM_PEAK.fetch_max(n, std::sync::atomic::Ordering::SeqCst);
        WarmFlight
    }
}
#[cfg(test)]
impl Drop for WarmFlight {
    fn drop(&mut self) {
        WARM_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
#[cfg(test)]
fn warm_peak() -> usize {
    WARM_PEAK.load(std::sync::atomic::Ordering::SeqCst)
}


/// The snapshot's schema version: bumped when `Checkout`/`Stamp` gain fields old files would misread.
const SNAP_VERSION: u8 = 1;
const SNAP_NAME: &str = "seathome-last.json";

/// One home's persisted answer: the stamp its status was asked under, when, and both checkouts.
#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    stamp: Option<Stamp>,
    /// Unix seconds the `git status` ran; the [`UNMOVED_HOLDS`] window is measured from it.
    asked_s: f64,
    status: Checkout,
    told: Checkout,
}

#[derive(Serialize, Deserialize)]
struct SnapFile {
    v: u8,
    homes: HashMap<String, Saved>,
}

/// One global dir's snapshot: its file, and the homes it last wrote or loaded.
struct Snap {
    file: PathBuf,
    inner: Mutex<SnapInner>,
}

#[derive(Default)]
struct SnapInner {
    loaded: bool,
    homes: HashMap<String, Saved>,
}

static SNAPS: OnceLock<Mutex<HashMap<PathBuf, Arc<Snap>>>> = OnceLock::new();

fn snap_for(global: &Path) -> Arc<Snap> {
    let file = global.join(".state").join(SNAP_NAME);
    let mut held = SNAPS.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(held.entry(global.to_path_buf()).or_insert_with(|| {
        Arc::new(Snap { file, inner: Mutex::new(SnapInner::default()) })
    }))
}

fn unix_now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

impl Snap {
    /// The file's homes, or none: a missing or torn snapshot is no state.
    fn read_file(&self) -> HashMap<String, Saved> {
        // fail-open-allow: the snapshot is a cache; none or a torn one seeds nothing and every home reads cold, as before.
        std::fs::read_to_string(&self.file).ok().and_then(|text| {
            serde_json::from_str::<SnapFile>(&text).ok().filter(|s| s.v == SNAP_VERSION).map(|s| s.homes)
        }).unwrap_or_default()
    }

    /// Seed `cache` from the file once per process: entries land expired (`at` past `ttl`), so the first ask of each
    /// home still runs the stamp check — a moved home re-reads exactly as a cold one would. An entry whose status is
    /// already older than the unmoved window loads marked `stale_ask` and re-asks after verifying. File homes merge
    /// under what `put` already wrote — those are newer — so a `put` racing the first load is not dropped.
    fn ensure_loaded(&self, cache: &Homes, ttl: Duration) {
        if self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).loaded {
            return;
        }
        let homes = self.read_file();
        let limit = ttl.as_secs_f64() * f64::from(UNMOVED_HOLDS);
        let now = Instant::now();
        let now_s = unix_now_s();
        let mut inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.loaded {
            return;
        }
        for (name, saved) in homes {
            inner.homes.entry(name).or_insert(saved);
        }
        let mut homes_cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, saved) in &inner.homes {
            let age = now_s - saved.asked_s;
            let fresh_ask = age >= 0.0 && age < limit;
            let asked = now.checked_sub(fleetd_infra::time::safe_duration_secs(if fresh_ask { age } else { limit })).unwrap_or(now);
            let kept = Arc::clone(homes_cache.entry(PathBuf::from(name)).or_default());
            let mut kept = kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if kept.is_none() {
                *kept = Some(Read {
                    at: now.checked_sub(ttl + Duration::from_secs(1)).unwrap_or(now),
                    told: saved.told.clone(),
                    asked,
                    asked_s: saved.asked_s,
                    status: saved.status.clone(),
                    stamp: saved.stamp,
                    stale_ask: !fresh_ask,
                });
            }
        }
        inner.loaded = true;
    }

    /// Keep one home's fresh answer and write the snapshot whole by one atomic replace; a write that fails leaves the
    /// last good file, and the next process reads it or goes cold, as before.
    fn put(&self, path: &Path, read: &Read) {
        let saved = Saved {
            stamp: read.stamp,
            asked_s: read.asked_s,
            status: read.status.clone(),
            told: read.told.clone(),
        };
        let doc = {
            let mut inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inner.loaded {
                // A `put` can beat the first `ensure_loaded` (two homes asked at once): take the file's homes as the
                // base so this write does not drop them. `loaded` stays false — the seed is still owed.
                for (name, saved) in self.read_file() {
                    inner.homes.entry(name).or_insert(saved);
                }
            }
            inner.homes.insert(path.to_string_lossy().into_owned(), saved);
            SnapFile { v: SNAP_VERSION, homes: inner.homes.clone() }
        };
        let Some(dir) = self.file.parent() else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let Ok(text) = serde_json::to_string(&doc) else { return };
        let _ = fleetd_infra::fs::replace_atomic(&self.file, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

/// The home of `seat`, its record's `worktree`. A seat on another node is unknown: its path is not this box's.
/// `global_dir` names the fleet home the answers snapshot under (`.state/seathome-last.json`); none keeps them in memory only.
pub fn home_of(global_dir: Option<&Path>, seat: &str, record: &Map<String, Value>) -> Home {
    let Some(path) = record.get("worktree").and_then(Value::as_str).filter(|p| !p.is_empty()) else {
        return Home::unread("its record names no home folder");
    };
    if crate::duty::is_remote_node(record) {
        return Home::unread("its home is on another node");
    }
    let snap = global_dir.map(snap_for);
    let got = cached(Path::new(path), Duration::from_secs(TTL_DEFAULT_S), snap.as_deref());
    let own = crate::seattree::BRANCH_DEFAULT.replace("{seat}", seat).replace("{repo}", &got.repo);
    let lane = got.branch.map(|b| b.filter(|b| b != "main" && b != "master" && *b != own).unwrap_or_default());
    Home { behind: got.behind, lane, dirty: got.dirty, why: got.why }
}

#[cfg(test)]
#[path = "seathome_tests.rs"]
mod tests;
