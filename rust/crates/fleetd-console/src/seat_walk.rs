//! Seat state walks over the process census, pane hosts, chat roster, and seat books.
//! Live walks are bound by `fleetd-front` (`LiveWalk`); without a walk, records stay as read.

use fleetd_seats::census::Census;
use fleetd_seats::gather::{Boot, ChatReads, Gatherer, Instruments, LivePanes, Panes};
use fleetd_seats::host::Settings as SeatSettings;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;

use std::time::{Duration, Instant};

const WALK_WORKERS: usize = 4;
/// Maximum completed walk snapshots held in [`WALK_CACHE`].
const WALK_CACHE_MAX_ENTRIES: usize = 8;
/// Short reuse window for live `/proc` completed walks (`LiveWalk::cache_ttl`).
const WALK_CACHE_TTL: Duration = Duration::from_secs(5);
/// Maximum cached Orca version snapshots held for live `/proc` walks.
const ORCA_CACHE_MAX_ENTRIES: usize = 8;
/// Maximum seconds a live `/proc` Orca snapshot is reused while runtime/tag stamps and live PIDs hold.
const ORCA_CACHE_TTL_S: f64 = 300.0;

pub const ASSISTANT_BIN_DIRS_KEY: &str = "assistant.bin_dirs";

#[derive(Clone, Debug, Default)]
pub struct WalkResult {
    pub states: Vec<(String, String)>,
    pub panes: Option<Result<u64, String>>,
    pub census: Option<Census>,
    /// Each seat's live waiter state for its badge: Some(waiter pids) when one runs, Some(empty) when none does, None
    /// when the walk did not measure it.
    pub waiters: Option<BTreeMap<String, Vec<i32>>>,
    /// The settings this walk reads its culture keys from (the vendor CLI homes), for the badge books.
    pub culture: Option<Culture>,
}

/// The culture keys a walk can answer: the vendor CLI skills homes and the user home they expand from, and what a guide
/// render reads (None when the settings did not read).
#[derive(Clone, Debug, Default)]
pub struct Culture {
    pub vendor_words: Vec<String>,
    pub user_home: Option<PathBuf>,
    /// Whether the configured assistant binary (`assistant.command`) is on PATH or in `assistant.bin_dirs`, and its
    /// name, for the mcps badge.
    pub assistant_on_path: bool,
    pub assistant_name: String,
    /// What a start's guide render reads (fleetd_seats::guide), for the rules badge; None leaves the guide unjudged.
    pub guides: Option<fleetd_seats::guide::Reads>,
}

#[derive(Clone, Debug, Default)]
pub struct SeatChildren {
    pub agents: Vec<Value>,
    pub why: Option<String>,
}

/// Live child-session census seam bound by `fleetd-front` over `fleetd_planner::census::Census`.
pub trait ChildCensus: Send + Sync {
    fn snapshot(&self, sessions: &BTreeMap<String, (String, PathBuf)>, now: f64) -> BTreeMap<String, SeatChildren>;
}

pub type SeatHealthReader = Arc<dyn Fn() -> Result<Map<String, Value>, String> + Send + Sync>;

#[derive(Clone)]
pub struct RosterSources {
    pub global_dir: PathBuf,
    pub chat_dir: PathBuf,
    pub settings: Arc<dyn SeatSettings + Send + Sync>,
    pub seat_health: Option<SeatHealthReader>,
}

pub trait SeatWalk: Send + Sync {
    fn states(&self, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)>;
    fn global_dir(&self) -> Option<&Path> { None }
    fn show_claimed_faces(&self) -> bool { true }
    fn walk(&self, records: &[(String, Map<String, Value>)]) -> WalkResult {
        WalkResult { states: self.states(records), panes: None, census: None, waiters: None, culture: None }
    }
    /// Short-TTL reuse window for completed [`coalesced_walk`] results. Default is zero so mock/test walks never
    /// observe stale results across sub-second `seats_ttl_s` refills; [`LiveWalk`] returns 5s on real `/proc`.
    fn cache_ttl(&self) -> std::time::Duration { std::time::Duration::ZERO }
    /// The versions /seats reads (crate::seat_card::eval_harness, the Orca line): `{"bound", "harness", "orca"}`, or None when
    /// this walk reads no machine.
    fn versions(&self, _now: f64) -> Option<Value> { None }
    /// Seats still running on an older Orca daemon/terminal-host, and since when (None on non-Orca hosts or mock walks).
    fn old_orca_daemon_seats(&self, _records: &[(String, Map<String, Value>)], _now: f64) -> Option<Value> { None }
}

/// One open gatherer's verdict for each record.
pub fn states_of(gatherer: &Gatherer<'_>, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)> {
    records.iter().map(|(seat, record)| {
        let v = gatherer.gather(seat, &Ok(Some(Value::Object(record.clone())))).verdict;
        (v.state.to_owned(), v.reason)
    }).collect()
}

#[derive(Clone)]
pub struct LiveWalk {
    pub global_dir: PathBuf,
    /// The front's state root (`<global>/fleetd-front`): where the hook host files `<pid>.json` under
    /// `harness-sessions/`, the same `state_dir` `SeatsDuty::walk_options` hands the census for `fleet chat seats`.
    pub state_root: PathBuf,
    pub settings: Arc<dyn SeatSettings + Send + Sync>,
    pub chat_dir: PathBuf,
    pub proc_root: PathBuf,
}

impl SeatWalk for LiveWalk {
    fn global_dir(&self) -> Option<&Path> { Some(&self.global_dir) }
    fn versions(&self, now: f64) -> Option<Value> { Some(versions(&*self.settings, &self.global_dir, &self.proc_root, now)) }
    fn old_orca_daemon_seats(&self, records: &[(String, Map<String, Value>)], now: f64) -> Option<Value> {
        let hs_dir = self.state_root.join("harness-sessions");
        old_orca_daemon_seats_with_sessions(&*self.settings, &self.proc_root, records, Some(&hs_dir), now)
    }
    fn show_claimed_faces(&self) -> bool { self.settings.get("face.show_console").ok().and_then(|v| v.as_bool()).unwrap_or(true) }
    fn cache_ttl(&self) -> Duration {
        if self.proc_root == Path::new("/proc") { WALK_CACHE_TTL } else { Duration::ZERO }
    }
    fn states(&self, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)> { self.walk(records).states }

    fn walk(&self, records: &[(String, Map<String, Value>)]) -> WalkResult {
        let global_dir = self.global_dir.as_path();
        let vendored = records.iter().flat_map(|(_, rec)| fleetd_seats::census::vendor_names(rec)).collect();
        let options = fleetd_seats::census::WalkOptions { vendored, state_dir: Some(self.state_root.clone()), global_dir: Some(global_dir.to_path_buf()), ..Default::default() };
        let census = if self.proc_root == Path::new("/proc") {
            fleetd_seats::census_cache::walk_cached_proc(&options)
        } else {
            fleetd_seats::census::walk(&fleetd_seats::census::RealProc { root: self.proc_root.clone() }, &options)
        };
        // A seat renamed while it runs keeps its former name in its environ: file its process under its current name, the
        // one way every duty census reader does (SeatsDuty::by_current_names), or the renamed seat reads gone here.
        let census = fleetd_seats::SeatsDuty::new(global_dir, &self.state_root, Some(self.chat_dir.clone())).by_current_names(census);
        // Proven live waiters only; unproven waiters stay on `census.waiters_unproven` so they read yellow, never green.
        let waiters = census.waiters.clone();
        let (panes, stat, boot, chat) = (
            LivePanes::new(&*self.settings),
            fleetd_seats::lifecycle::RealStat::at(&self.proc_root),
            Boot::read(&self.proc_root),
            ChatFacts::new(&self.chat_dir, global_dir),
        );
        let pane_count = panes.panes(None).map(|list| list.len() as u64);
        let make = || Gatherer::new(Instruments {
            global_dir, settings: &*self.settings, chat: &chat, census: Ok(&census),
            panes: &panes, stat: &stat, boot: &boot, now: fleetd_seats::record::now_epoch(),
        });
        let states = if records.len() < WALK_WORKERS {
            states_of(&make(), records)
        } else {
            let next = AtomicUsize::new(0);
            let slots: Mutex<Vec<Option<(String, String)>>> = Mutex::new(vec![None; records.len()]);
            thread::scope(|scope| {
                let mut hs = Vec::with_capacity(WALK_WORKERS);
                for _ in 0..WALK_WORKERS {
                    let run = || {
                        let g = make();
                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            if idx >= records.len() { break; }
                            let (seat, record) = &records[idx];
                            let v = g.gather(seat, &Ok(Some(Value::Object(record.clone())))).verdict;
                            slots.lock().unwrap_or_else(PoisonError::into_inner)[idx] = Some((v.state.to_owned(), v.reason));
                        }
                    };
                    if let Ok(h) = thread::Builder::new().name("fleetd-seat-walk".into()).spawn_scoped(scope, run) { hs.push(h); } else { run(); }
                }
                for h in hs { let _ = h.join(); }
            });
            slots.into_inner().unwrap_or_else(PoisonError::into_inner)
                .into_iter()
                .map(|s| s.unwrap_or_else(|| ("Unknown".to_owned(), "seat walk worker did not finish".to_owned())))
                .collect()
        };
        let vendor_words = self.settings.get(fleetd_seats::home::VENDOR_SKILLS_KEY).ok()
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
            .unwrap_or_default();
        let assistant: Vec<String> = self
            .settings
            .get("assistant.command")
            .ok()
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
            .unwrap_or_default();
        let bin_dirs: Vec<String> = self
            .settings
            .get(ASSISTANT_BIN_DIRS_KEY)
            .ok()
            .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
            .unwrap_or_default();
        let home = global_dir.parent().and_then(Path::parent);
        let assistant_on_path = assistant.first().is_some_and(|name| {
            std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| is_executable_file(&d.join(name))))
                || bin_dirs.iter().any(|dir| {
                    let dir = fleetd_infra::fs::configwrite::expand_path(dir.trim(), home);
                    is_executable_file(&dir.join(name))
                })
        });
        let culture = Culture {
            vendor_words,
            user_home: global_dir.parent().and_then(Path::parent).map(Path::to_path_buf),
            assistant_on_path,
            assistant_name: assistant.first().cloned().unwrap_or_default(),
            guides: fleetd_seats::guide::Reads::of(global_dir).ok(),
        };
        WalkResult { states, panes: Some(pane_count), census: Some(census), waiters: Some(waiters), culture: Some(culture) }
    }
}

type OrcaFileStamp = Option<(u64, u64, u64, i64, i64, i64, i64)>;

struct CachedOrca {
    key: (Option<PathBuf>, Option<PathBuf>),
    at: f64,
    runtime_stamp: OrcaFileStamp,
    tag_stamp: OrcaFileStamp,
    part_pids: Vec<(u32, String)>,
    reading: Value,
}

static ORCA_VERSIONS_CACHE: OnceLock<Mutex<Vec<CachedOrca>>> = OnceLock::new();

fn orca_versions_cache() -> &'static Mutex<Vec<CachedOrca>> {
    ORCA_VERSIONS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.seat_walk.orca_versions_cache",
                "seat_walk.rs:ORCA_VERSIONS_CACHE",
                "validated Orca version-lag snapshot cache",
            )
            .bound(ORCA_CACHE_MAX_ENTRIES);
            let Some(held) = ORCA_VERSIONS_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

fn orca_file_stamp(path: Option<&Path>) -> OrcaFileStamp {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::symlink_metadata(path?).ok()?;
    Some((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()))
}

fn read_orca_cached(look: &fleetd_seats::versionlag::OrcaLook<'_>, now: f64) -> Value {
    if look.proc_root != Path::new("/proc") {
        return fleetd_seats::versionlag::read_orca(look);
    }
    let key = (look.runtime_file.map(Path::to_path_buf), look.release_tag_file.map(Path::to_path_buf));
    let rt_stamp = orca_file_stamp(look.runtime_file);
    let tag_stamp = orca_file_stamp(look.release_tag_file);
    let cached = orca_versions_cache()
        .lock()
        .ok()
        .and_then(|held| {
            held.iter()
                .find(|e| {
                    e.key == key
                        && now >= e.at
                        && (now - e.at) < ORCA_CACHE_TTL_S
                        && e.runtime_stamp == rt_stamp
                        && e.tag_stamp == tag_stamp
                })
                .map(|e| (e.part_pids.clone(), e.reading.clone()))
        });
    if let Some((part_pids, reading)) = cached {
        let alive = part_pids
            .iter()
            .all(|(pid, ticks)| fleetd_seats::versionlag::proc_start_ticks(look.proc_root, *pid).as_deref() == Some(ticks.as_str()));
        if alive {
            return reading;
        }
    }
    let mut reading = fleetd_seats::versionlag::read_orca(look);
    // Keep the observation time through cache hits; client freshness still uses the request clock.
    reading["read_at"] = serde_json::json!(now);
    let part_pids: Vec<(u32, String)> = reading
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let pid = u32::try_from(p.get("pid")?.as_u64()?).ok()?;
            let ticks = fleetd_seats::versionlag::proc_start_ticks(look.proc_root, pid)?;
            Some((pid, ticks))
        })
        .collect();
    if let Ok(mut held) = orca_versions_cache().lock() {
        held.retain(|e| e.key != key);
        while held.len() >= ORCA_CACHE_MAX_ENTRIES {
            held.remove(0);
        }
        held.push(CachedOrca {
            key,
            at: now,
            runtime_stamp: rt_stamp,
            tag_stamp,
            part_pids,
            reading: reading.clone(),
        });
    }
    reading
}

/// THE BOARD'S VERSION SENSOR: each seat's last harness reading (the seat-harness pass's record,
/// fleetd_seats::harnessver::readings) and the Orca GUI's and daemons' releases (fleetd_seats::versionlag), under
/// one lag bound (`seats.version_lag_releases`, `seats.version_lag_days`). It only reads. A bound that does not
/// resolve leaves the reading UNKNOWN (`why`), never a guessed bar.
pub fn versions(settings: &dyn SeatSettings, global_dir: &Path, proc_root: &Path, now: f64) -> Value {
    use fleetd_seats::versionlag::{judge_clients, judge_orca, read_clients, ClientRule, ClientSkew, LagBound, OrcaLook, CLIENT_DIR_KEY, CLIENT_SKEW_KEY,
                                   CLIENT_STALE_KEY, LAG_DAYS_KEY, LAG_RELEASES_KEY, RELEASE_TAG_KEY, RUNTIME_KEY};
    use std::os::unix::fs::MetadataExt as _;
    let num = |key: &str| settings.get(key).ok().and_then(|v| v.as_u64());
    let harness: Map<String, Value> = fleetd_seats::harnessver::readings(global_dir).into_iter().collect();
    let (Some(releases), Some(days)) = (num(LAG_RELEASES_KEY), num(LAG_DAYS_KEY)) else {
        return serde_json::json!({"harness": harness, "why": format!("{LAG_RELEASES_KEY} or {LAG_DAYS_KEY} did not resolve to a number")});
    };
    let bound = LagBound { releases, days };
    let path = |key: &str| settings.get(key).ok().and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.trim().is_empty())
        .map(|s| fleetd_infra::fs::configwrite::expand_path(s.trim(), None));
    // On a pane host that is not Orca (a tmux install, a node's tmux), there is no Orca GUI or daemon to read: its
    // runtime and release-feed files are absent by design, and reading them anyway puts a file error on the Seats page.
    let pane_host = settings.get("seats.pane_host").ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    let hosts_orca = pane_host.is_empty() || pane_host.split('@').next() == Some("orca");
    let mut out = serde_json::json!({"bound": {"releases": releases, "days": days}, "harness": harness});
    if hosts_orca {
        let (runtime, tag) = (path(RUNTIME_KEY), path(RELEASE_TAG_KEY));
        let look = OrcaLook {
            proc_root,
            uid: std::fs::metadata(proc_root.join("self")).ok().map(|m| m.uid()),
            runtime_file: runtime.as_deref(),
            release_tag_file: tag.as_deref(),
        };
        out["orca"] = judge_orca(&read_orca_cached(&look, now), now, bound);
        // Each remote Orca client against the hub's window. The rule is two settings; one that does not resolve leaves
        // every client UNKNOWN, never a guessed rule.
        let skew = settings.get(CLIENT_SKEW_KEY).ok().and_then(|v| v.as_str().and_then(ClientSkew::parse));
        let rule = match (skew, num(CLIENT_STALE_KEY)) {
            (Some(skew), Some(stale_s)) => Ok(ClientRule { skew, stale_s }),
            _ => Err(format!("{CLIENT_SKEW_KEY} or {CLIENT_STALE_KEY} did not resolve")),
        };
        if let (Some(dir), false) = (path(CLIENT_DIR_KEY), rule.as_ref().is_ok_and(|r| r.skew == ClientSkew::Off)) {
            judge_clients(&mut out["orca"], &read_clients(&dir), now, rule);
        }
    }
    out
}

/// Read which seats still run on an older Orca daemon or `orca-terminal-host` binary, and since when: the one report
/// [`fleetd_seats::versionlag::old_daemon_report`] (the seat roll, crate fleetd-seats orcaroll.rs, reads the same).
/// Returns `None` on non-Orca pane hosts (e.g. `tmux`).
fn old_orca_daemon_seats_with_sessions(
    settings: &dyn SeatSettings,
    proc_root: &Path,
    records: &[(String, Map<String, Value>)],
    harness_sessions_dir: Option<&Path>,
    now: f64,
) -> Option<Value> {
    fleetd_seats::versionlag::old_daemon_report(&|key| settings.get(key).ok(), proc_root, records, harness_sessions_dir, now)
}

/// Whether `path` names an executable file, following links: a versioned install puts the real binary under a
/// version directory and a symlink on PATH, and that link runs exactly like the file it names (the kernel follows it).
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub struct ChatFacts {
    store: fleetd_chat::store::ChatStore,
    roster_cache: OnceLock<Result<Map<String, Value>, String>>,
}

impl ChatFacts {
    pub fn new(chat_dir: &Path, global_dir: &Path) -> Self {
        Self { store: fleetd_chat::store::ChatStore::new(chat_dir, global_dir), roster_cache: OnceLock::new() }
    }
}

impl ChatReads for ChatFacts {
    fn roster(&self) -> Result<Map<String, Value>, String> {
        self.roster_cache
            .get_or_init(|| match fleetd_chat::roster::roster_checked(&self.store) {
                (rows, false) => Ok(rows),
                (_, true) => Err(format!("the chat roster in {} would not read", self.store.chat_dir.display())),
            })
            .clone()
    }

    fn last_seen(&self, seat: &str, row: &Map<String, Value>) -> Result<Option<f64>, String> {
        let key = fleetd_chat::store::seat_key(seat);
        let mut best: Option<f64> = None;
        for beat in [self.store.state_path("seen", &format!(".seen.{key}")), self.store.chat_dir.join(format!(".seen.{key}"))] {
            let at = match std::fs::metadata(&beat).and_then(|m| m.modified()) {
                Ok(at) => at,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("presence beat {} would not stat: {e}", beat.display())),
            };
            let at = at.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
            best = Some(best.map_or(at, |b| b.max(at)));
        }
        Ok(best.or_else(|| row.get("last_seen").and_then(crate::roster::epoch_secs)))
    }
}

type WalkKey = (usize, PathBuf, Vec<String>);
type WalkSlot = Arc<(Mutex<Option<Option<WalkResult>>>, Condvar)>;
type WalkMap = Mutex<BTreeMap<WalkKey, WalkSlot>>;
static WALK_FLIGHTS: OnceLock<WalkMap> = OnceLock::new();

struct CachedWalk {
    key: WalkKey,
    at: Instant,
    seats_dir_stamp: OrcaFileStamp,
    records_digest: u64,
    result: WalkResult,
}

static WALK_CACHE: OnceLock<Mutex<Vec<CachedWalk>>> = OnceLock::new();

fn walk_cache() -> &'static Mutex<Vec<CachedWalk>> {
    WALK_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.seat_walk.walk_cache",
                "seat_walk.rs:WALK_CACHE",
                "short-TTL completed seat walk cache",
            )
            .bound(WALK_CACHE_MAX_ENTRIES);
            let Some(held) = WALK_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

struct Fnv1a64(u64);
impl Fnv1a64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    fn new() -> Self { Self(Self::OFFSET) }
}
impl io::Write for Fnv1a64 {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &b in buf {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn records_digest(records: &[(String, Map<String, Value>)]) -> Option<u64> {
    let mut h = Fnv1a64::new();
    serde_json::to_writer(&mut h, records).ok()?;
    Some(h.0)
}

struct WalkGuard<'a> { map: &'a WalkMap, key: WalkKey, slot: Option<WalkSlot> }
impl WalkGuard<'_> {
    fn publish(&mut self, res: Option<WalkResult>) {
        if let Some(slot) = self.slot.take() {
            let mut m = self.map.lock().unwrap_or_else(PoisonError::into_inner);
            if m.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &slot)) { m.remove(&self.key); }
            drop(m);
            let mut st = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
            if st.is_none() { *st = Some(res); slot.1.notify_all(); }
        }
    }
}
impl Drop for WalkGuard<'_> {
    fn drop(&mut self) { self.publish(None); }
}

/// Coalesce concurrent in-flight walks and reuse short-TTL completed walks over the same `(walk, root, seats)`.
pub(crate) fn coalesced_walk(root: &Path, walk: &dyn SeatWalk, records: &[(String, Map<String, Value>)]) -> WalkResult {
    coalesced_walk_at(root, walk, records, Instant::now())
}

fn coalesced_walk_at(
    root: &Path,
    walk: &dyn SeatWalk,
    records: &[(String, Map<String, Value>)],
    now: Instant,
) -> WalkResult {
    let key: WalkKey = (std::ptr::from_ref(walk).cast::<()>() as usize, root.to_path_buf(), records.iter().map(|(s, _)| s.clone()).collect());
    let ttl = walk.cache_ttl();
    let seats_dir = root.join("seats");
    let cache_meta = if !ttl.is_zero() {
        records_digest(records).map(|digest| (orca_file_stamp(Some(&seats_dir)), digest))
    } else {
        None
    };
    let cached_hit = |dir_stamp: OrcaFileStamp, digest: u64| {
        walk_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|e| {
                e.key == key
                    && e.seats_dir_stamp == dir_stamp
                    && e.records_digest == digest
                    && now >= e.at
                    && now.saturating_duration_since(e.at) < ttl
            })
            .map(|e| e.result.clone())
    };
    if let Some((dir_stamp, digest)) = cache_meta {
        if let Some(res) = cached_hit(dir_stamp, digest) {
            return res;
        }
    }
    let map = WALK_FLIGHTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    loop {
        let (slot, leader) = {
            let mut m = map.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = m.get(&key) {
                (Arc::clone(existing), false)
            } else {
                // Re-check completed walk cache under WALK_FLIGHTS lock so a leader that just populated
                // WALK_CACHE and exited WALK_FLIGHTS cannot race past a concurrent arrival.
                if let Some((dir_stamp, digest)) = cache_meta {
                    if let Some(res) = cached_hit(dir_stamp, digest) {
                        return res;
                    }
                }
                let s = Arc::new((Mutex::new(None), Condvar::new()));
                m.insert(key.clone(), Arc::clone(&s));
                (s, true)
            }
        };
        if !leader {
            let mut st = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
            while st.is_none() { st = slot.1.wait(st).unwrap_or_else(PoisonError::into_inner); }
            if let Some(Some(res)) = st.as_ref() { return res.clone(); }
            continue;
        }
        let mut guard = WalkGuard { map, key: key.clone(), slot: Some(slot) };
        let res = walk.walk(records);
        if let Some((dir_stamp, digest)) = cache_meta {
            if orca_file_stamp(Some(&seats_dir)) == dir_stamp {
                let mut held = walk_cache().lock().unwrap_or_else(PoisonError::into_inner);
                held.retain(|e| e.key != key);
                while held.len() >= WALK_CACHE_MAX_ENTRIES {
                    held.remove(0);
                }
                held.push(CachedWalk {
                    key: key.clone(),
                    at: now,
                    seats_dir_stamp: dir_stamp,
                    records_digest: digest,
                    result: res.clone(),
                });
            }
        }
        guard.publish(Some(res.clone()));
        return res;
    }
}

#[cfg(all(test, unix))]
mod assistant_on_path_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("fleet-assistant-path-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn executable(path: &Path) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A versioned install: the real binary lives under a version directory and PATH holds a link to it.
    /// The link is an executable as far as the kernel and a shell are concerned, so it must read on PATH.
    #[test]
    fn a_symlinked_executable_reads_on_path() {
        let dir = Scratch::new("link");
        let install = dir.0.join("versions/1.2.3");
        std::fs::create_dir_all(&install).unwrap();
        let real = install.join("astool");
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        executable(&real);
        symlink(&real, dir.0.join("astool")).unwrap();
        assert!(std::fs::metadata(dir.0.join("astool")).is_ok(), "control: the link resolves");
        assert!(is_executable_file(&dir.0.join("astool")), "an executable symlink must read present, not absent");
    }

    /// A directory named after the assistant, or a plain file without an execute bit, still reads absent.
    #[test]
    fn a_directory_or_non_executable_reads_absent() {
        let dir = Scratch::new("absent");
        std::fs::create_dir_all(dir.0.join("astool")).unwrap();
        assert!(!is_executable_file(&dir.0.join("astool")), "a directory must read absent");
        let plain = dir.0.join("plain/astool");
        std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
        std::fs::write(&plain, "").unwrap();
        assert!(!is_executable_file(&plain), "a non-executable file must read absent");
        symlink(dir.0.join("missing"), dir.0.join("dangling")).unwrap();
        assert!(!is_executable_file(&dir.0.join("dangling")), "a dangling link must read absent");
    }

    struct CountingCachedWalk {
        calls: AtomicUsize,
        ttl: std::time::Duration,
    }

    impl SeatWalk for CountingCachedWalk {
        fn states(&self, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            records.iter().map(|_| ("Working".to_owned(), format!("walk-{n}"))).collect()
        }
        fn cache_ttl(&self) -> std::time::Duration {
            self.ttl
        }
    }

    #[test]
    fn coalesced_walk_reuses_completed_walk_within_ttl_and_invalidates_on_change_or_expiry() {
        let dir = Scratch::new("walk-ttl");
        let seats_dir = dir.0.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        let seat_file = seats_dir.join("alpha.json");
        std::fs::write(&seat_file, r#"{"seat":"alpha","family":"claude"}"#).unwrap();

        let rec = |note: &str| {
            let mut m = Map::new();
            m.insert("seat".into(), Value::String("alpha".into()));
            m.insert("note".into(), Value::String(note.into()));
            vec![("alpha".to_owned(), m)]
        };

        let walk = CountingCachedWalk { calls: AtomicUsize::new(0), ttl: std::time::Duration::from_secs(5) };
        let t0 = std::time::Instant::now();
        let r1 = coalesced_walk_at(&dir.0, &walk, &rec("v1"), t0);
        assert_eq!(walk.calls.load(Ordering::SeqCst), 1, "cold walk runs once");
        assert_eq!(r1.states[0].1, "walk-1");

        // Sequential call within 5s TTL with unchanged seats dir & records must reuse cached result.
        let r2 = coalesced_walk_at(&dir.0, &walk, &rec("v1"), t0 + std::time::Duration::from_secs(2));
        assert_eq!(walk.calls.load(Ordering::SeqCst), 1, "sequential call within TTL must reuse cached walk");
        assert_eq!(r2.states[0].1, "walk-1");

        // Mutating a seat record immediately invalidates the cache even within TTL.
        let r3 = coalesced_walk_at(&dir.0, &walk, &rec("v2"), t0 + std::time::Duration::from_secs(3));
        assert_eq!(walk.calls.load(Ordering::SeqCst), 2, "mutating seat records must invalidate walk cache");
        assert_eq!(r3.states[0].1, "walk-2");

        // Advancing clock past 5s TTL expires the cached walk.
        let r4 = coalesced_walk_at(&dir.0, &walk, &rec("v2"), t0 + std::time::Duration::from_secs(9));
        assert_eq!(walk.calls.load(Ordering::SeqCst), 3, "TTL expiry must trigger a fresh walk");
        assert_eq!(r4.states[0].1, "walk-3");

        // Zero-TTL walks (mock/test default) never reuse across sequential calls.
        let no_ttl = CountingCachedWalk { calls: AtomicUsize::new(0), ttl: std::time::Duration::ZERO };
        let _ = coalesced_walk_at(&dir.0, &no_ttl, &rec("v1"), t0);
        let _ = coalesced_walk_at(&dir.0, &no_ttl, &rec("v1"), t0);
        assert_eq!(no_ttl.calls.load(Ordering::SeqCst), 2, "zero-TTL walks must not cache sequentially");

        // LiveWalk uses 5s TTL on real /proc and 0 on synthetic proc_root (test isolation).
        struct NoSettings;
        impl SeatSettings for NoSettings {
            fn get(&self, key: &str) -> Result<Value, String> { Err(key.to_owned()) }
        }
        let live = LiveWalk {
            global_dir: dir.0.clone(),
            state_root: dir.0.clone(),
            settings: Arc::new(NoSettings),
            chat_dir: dir.0.clone(),
            proc_root: PathBuf::from("/proc"),
        };
        assert_eq!(live.cache_ttl(), WALK_CACHE_TTL);
        let synthetic = LiveWalk { proc_root: dir.0.join("proc"), ..live };
        assert_eq!(synthetic.cache_ttl(), Duration::ZERO);
    }
}

#[cfg(all(test, unix))]
mod assistant_bin_dirs_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("fleet-assistant-bin-dirs-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    struct MapSettings(BTreeMap<String, Value>);
    impl SeatSettings for MapSettings {
        fn get(&self, key: &str) -> Result<Value, String> {
            self.0.get(key).cloned().ok_or_else(|| format!("{key} not set"))
        }
    }

    /// A front launched with a bare system PATH (a unit's `Environment=PATH=/usr/local/bin:/usr/bin:/bin`, the live
    /// wallfront) still finds the assistant when `assistant.bin_dirs` names its install dir: the badge must read it
    /// present, or say neither named nor on PATH of a real install.
    #[test]
    fn a_configured_bin_dir_reads_present_off_path() {
        let scratch = Scratch::new("offpath");
        let home = scratch.0.join("home");
        let global = home.join(".fleet/_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(scratch.0.join("proc")).unwrap();
        let install = home.join(".local/bin");
        std::fs::create_dir_all(&install).unwrap();
        let tool = install.join("astool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Control: the dir is really off this process's PATH, so only the setting can find it.
        let path = std::env::var_os("PATH").unwrap_or_default();
        assert!(!std::env::split_paths(&path).any(|d| d == install), "control: {install:?} must not be on PATH");

        let walk = |bin_dirs: Option<Value>| {
            let mut map = BTreeMap::new();
            map.insert("assistant.command".to_owned(), json!(["astool", "pa"]));
            if let Some(dirs) = bin_dirs {
                map.insert(ASSISTANT_BIN_DIRS_KEY.to_owned(), dirs);
            }
            let walk = LiveWalk {
                global_dir: global.clone(),
                state_root: global.join("fleetd-front"),
                settings: Arc::new(MapSettings(map)),
                chat_dir: global.join("chat"),
                proc_root: scratch.0.join("proc"),
            };
            walk.walk(&[]).culture.expect("the walk reads its culture keys")
        };

        let culture = walk(Some(json!(["~/.local/bin"])));
        assert!(culture.assistant_on_path, "assistant.bin_dirs names {install:?}, so astool reads present");
        assert_eq!(culture.assistant_name, "astool", "the configured first word is the assistant's name");

        let culture = walk(None);
        assert!(!culture.assistant_on_path, "control: with no bin dirs and PATH bare, astool reads absent: the badge says neither named nor on PATH");
    }
}
