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

const WALK_WORKERS: usize = 4;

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
    /// Whether the configured assistant binary (`assistant.command`) is on PATH, and its name, for the mcps badge.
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
        old_orca_daemon_seats_of(&*self.settings, &self.proc_root, records, now)
    }
    fn show_claimed_faces(&self) -> bool { self.settings.get("face.show_console").ok().and_then(|v| v.as_bool()).unwrap_or(true) }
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
        let assistant_on_path = assistant.first().is_some_and(|name| {
            std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| is_executable_file(&d.join(name))))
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

/// THE BOARD'S VERSION SENSOR: each seat's last harness reading (the seat-harness pass's record,
/// fleetd_seats::harnessver::readings) and the Orca GUI's and daemons' releases (fleetd_seats::versionlag), under
/// one lag bound (`seats.version_lag_releases`, `seats.version_lag_days`). It only reads. A bound that does not
/// resolve leaves the reading UNKNOWN (`why`), never a guessed bar.
pub fn versions(settings: &dyn SeatSettings, global_dir: &Path, proc_root: &Path, now: f64) -> Value {
    use fleetd_seats::versionlag::{judge_orca, read_orca, LagBound, OrcaLook, LAG_DAYS_KEY, LAG_RELEASES_KEY, RELEASE_TAG_KEY, RUNTIME_KEY};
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
        out["orca"] = judge_orca(&read_orca(&look), now, bound);
    }
    out
}

/// Read which seats still run on an older Orca daemon or `orca-terminal-host` binary, and since when.
/// Returns `None` on non-Orca pane hosts (e.g. `tmux`).
pub fn old_orca_daemon_seats_of(
    settings: &dyn SeatSettings,
    proc_root: &Path,
    records: &[(String, Map<String, Value>)],
    now: f64,
) -> Option<Value> {
    use fleetd_seats::versionlag::{read_old_daemon_seats, OrcaLook, LAG_DAYS_KEY, RELEASE_TAG_KEY, RUNTIME_KEY};
    use std::os::unix::fs::MetadataExt as _;
    let pane_host = settings.get("seats.pane_host").ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    if !pane_host.is_empty() && pane_host.split('@').next() != Some("orca") {
        return None;
    }
    let overdue_days = settings.get(LAG_DAYS_KEY).ok().and_then(|v| v.as_u64()).unwrap_or(1);
    let path = |key: &str| settings.get(key).ok().and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.trim().is_empty())
        .map(|s| fleetd_infra::fs::configwrite::expand_path(s.trim(), None));
    let (runtime, tag) = (path(RUNTIME_KEY), path(RELEASE_TAG_KEY));
    let seat_pids: Vec<(String, u32)> = records
        .iter()
        .filter_map(|(seat, rec)| {
            let pid = rec.get("session_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()).filter(|p| *p > 0)?;
            Some((seat.clone(), pid))
        })
        .collect();
    let look = OrcaLook {
        proc_root,
        uid: std::fs::metadata(proc_root.join("self")).ok().map(|m| m.uid()),
        runtime_file: runtime.as_deref(),
        release_tag_file: tag.as_deref(),
    };
    Some(read_old_daemon_seats(&look, &seat_pids, now, overdue_days))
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

/// Coalesce concurrent in-flight walks over the same `(walk, root, seats)` into one shared walk.
pub(crate) fn coalesced_walk(root: &Path, walk: &dyn SeatWalk, records: &[(String, Map<String, Value>)]) -> WalkResult {
    let key: WalkKey = (std::ptr::from_ref(walk).cast::<()>() as usize, root.to_path_buf(), records.iter().map(|(s, _)| s.clone()).collect());
    let map = WALK_FLIGHTS.get_or_init(|| Mutex::new(BTreeMap::new()));
    loop {
        let (slot, leader) = {
            let mut m = map.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = m.get(&key) { (Arc::clone(existing), false) } else {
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
}
