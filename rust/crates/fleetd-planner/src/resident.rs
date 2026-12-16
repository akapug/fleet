//! The resident that holds this duty's capacity reading for the spawn door: one read of the inputs, kept in memory and
//! answered by function call, recomputed when an input moves.
//!
//! THE GEN3 FAILURE IT REPLACES (12-03, hook.stats on gen3's native front at 11:50am PT: plan-pace 246 and subagent-cap
//! about 35 hand-backs to the Python front after one front start). Gen3's door facts were a snapshot file the Python
//! resident wrote only when something read it (the sensor look, a subscription of the main clock's pass), each entry good
//! for 60 s. After a start the first pass ran for minutes, nothing read, nothing published, and the native reader judged the
//! file stale and handed every call back. Gen5 has no snapshot and no hand-back: the reading is computed before the front
//! takes its first call (`Resident::start` returns after round 0), held here, and recomputed on the kernel's change signal
//! for each input it reads (the settings override file, the seat register, the seat catalog: inotify through their
//! directories, fleetd_infra::wait), at the next instant a standing word or budget ends (its owner-zone day), and at once
//! after this duty's own write (`capacity set`). At rest it makes no wakeup. A reader always gets the held answer with its
//! age; nothing it reads can be too old to answer, because nothing but an input change makes it older than the truth.
//! (Design row: PLAN.md 11:53am PT, 5b350a8; DECISIONS 12:35pm PT, measured gen3 failures are redesigned.)

use crate::capacity::Inputs;
use crate::census::{Census, Knobs};
use crate::facts;
use crate::board::LiveReader;
use crate::pace::{self, Pace};
use crate::reading::{self, Room, MEMO_PREFIX};
use crate::settings::{Settings, OVERRIDES};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::wait::{Signal, Waiter, Waker};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// One round's reading: the inputs as they read at `at`, and the plan-pace reading over them.
pub struct Held {
    pub at: f64,
    pub inputs: Inputs,
    pub knobs: pace::Knobs,
    pub pace: pace::Reading,
    /// The capacity reading's records: the pools, the seats' free-slots memos, the modes ledger's last rows.
    pub room: Room,
}

impl Held {
    /// Read every input at `at`; the plan-pace shelf moves from its cursors in `state`, and its family census asks
    /// `program` (duty 2's process census) which seats with no fresh memo are gone.
    fn read(root: &Path, at: f64, state: &mut Pace, program: Option<&LiveReader>, verdicts: Option<&LiveReader>) -> Held {
        let (mut inputs, shared) = Inputs::load_with_shared(root, at);
        if let Some(verdicts) = verdicts {
            inputs = inputs.with_verdicts(Arc::clone(verdicts));
        }
        let records: pace::Records = match &inputs.register {
            Ok(seats) => Ok(seats.iter().filter_map(|(n, s)| Some((n.clone(), s.record.clone()?))).collect()),
            Err(why) => Err(why.clone()),
        };
        // Settings that do not read read nothing under the defaults: the plan-pace reading says so (its knobs only format
        // the lines that say it), and so does every capacity record.
        let mut room = Room::load_with_shared(root, &inputs.settings, at, shared);
        let (knobs, pace) = match &inputs.settings {
            Ok(s) => {
                let knobs = pace::Knobs::of(root, s);
                let mut census = pace::Census {
                    dir: s.path(root, "planner.slots_dir"),
                    max_bytes: s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64,
                    stopped: Default::default(),
                };
                // One process census a round: seats with no fresh memo for plan-pace, plus spend-roster seats when a
                // multi-pool family uses capacity.bind_only_spent_pools (gen3 3a14592de230 `_gone`).
                if let Some(program) = program {
                    let unproven: std::collections::BTreeSet<String> = records
                        .as_ref()
                        .map_or_else(|_| Default::default(), |r| census.unproven(r.keys().cloned(), at, &knobs).into_iter().collect());
                    let mut ask = unproven.clone();
                    ask.extend(reading::roster_asks(&inputs, &room, s));
                    if !ask.is_empty() {
                        let seats: Vec<String> = ask.into_iter().collect();
                        let gone = reading::proven_gone(program(&seats));
                        census.stopped = gone.iter().filter(|seat| unproven.contains(*seat)).cloned().collect();
                        room.gone = gone;
                    }
                }
                let pace = state.refresh(at, &knobs, &records, &census);
                (knobs, pace)
            }
            Err(why) => (pace::Knobs::of(root, &Settings::empty()), pace::Reading::unread(at, format!("settings unread ({why})"))),
        };
        // The family budgets split over the seats spending them, from the census this round already took (no second one:
        // a seat with no live process is idle) AND from its own proxy's 429s over the window (`proxy429`, gen3's other
        // half of `activity_of`). One ledger pass answers every seat the census did not prove gone.
        if !room.gone.is_empty() {
            // The board's own window (`planpace.error_window_s` through Knobs::window_s), in whole minutes.
            let window_min = if knobs.window_s > 0.0 {
                ((knobs.window_s / 60.0).round() as i64).max(1)
            } else {
                crate::proxy429::DEFAULT_WINDOW_MIN
            };
            // Owned, because the closure outlives this call: `read` takes `&Path` and the Activity it returns lives in
            // the `Held` beside it.
            let reader_root: std::path::PathBuf = root.to_path_buf();
            inputs = inputs.with_activity(crate::familylanes::gone_activity(
                room.gone.clone(),
                std::sync::Arc::new(move |seats: &[String], now: f64| {
                    crate::proxy429::activity_of(&reader_root, seats, now, window_min)
                }),
            ));
        }
        Held { at, inputs, knobs, pace, room }
    }

    /// The next instant this reading moves with no input moving: a standing word's or budget's end, a plan-pace row
    /// leaving its window or turning stale.
    fn next_expiry(&self) -> Option<f64> {
        let s = self.inputs.settings.as_ref().ok();
        let memo = s.and_then(|s| self.room.next_expiry(s, self.at));
        [self.inputs.next_expiry(), self.pace.next_expiry, memo].into_iter().flatten().reduce(f64::min)
    }
}

/// What the resident's thread and its readers share.
struct Shared {
    root: PathBuf,
    held: RwLock<Arc<Held>>,
    stop: AtomicBool,
    rounds: AtomicU64,
    /// The live census's incremental memos (stop-envelope cursors, shell owners), kept across calls.
    census: Mutex<Census>,
    /// The plan-pace shelf's cursors and rows and the kept targets, moved by each round.
    pace: Mutex<Pace>,
    /// Duty 2's process census, asked which seats are gone (the front's composition binds it; None: none proven gone).
    program: Option<LiveReader>,
    /// Duty 2's seat verdicts (the front's `live` reader): each spawn-reading row's liveness word.
    verdicts: Option<LiveReader>,
    /// Ordered latest-wins off-lock writer for native capacity snapshots (`2ea800a560cd`, `7c85c255022b`).
    native_writer: reading::NativeWriter,
}

impl Shared {
    /// Read every input once and hold the answer; readers keep the old one until the swap.
    fn round(&self) -> Arc<Held> {
        let at = now();
        let held = Arc::new(Held::read(&self.root, at, &mut self.pace.lock().unwrap_or_else(|p| p.into_inner()), self.program.as_ref(), self.verdicts.as_ref()));
        *self.held.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&held);
        self.rounds.fetch_add(1, Ordering::SeqCst);
        self.publish_native(&held);
        held
    }

    fn publish_native(&self, held: &Arc<Held>) {
        let state_dir = self.root.join(".state");
        if !state_dir.is_dir() {
            return;
        }
        let seats = reading::spawn_seats(&held.inputs, None);
        if seats.is_empty() {
            return;
        }
        let held = Arc::clone(held);
        let root = self.root.clone();
        // A writer that cannot start says so here (task/13855): the job is dropped, never silently.
        if let Err(e) = self.native_writer.submit(Box::new(move || {
            let _ = reading::publish_native_all(&held.inputs, &held.room, &root, &seats, held.at, &state_dir, 120.0, None);
        })) {
            eprintln!("fleetd: native-capacity writer did not start ({e})");
        }
    }

    fn held(&self) -> Arc<Held> {
        Arc::clone(&self.held.read().unwrap_or_else(|p| p.into_inner()))
    }
}

/// The resident: its held reading, and the thread that keeps it current.
pub struct Resident {
    shared: Arc<Shared>,
    waker: Option<Waker>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Why the thread could not watch, when it could not: the held reading then moves only on `refresh` and expiry.
    pub watch_why: Option<String>,
}

fn now() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

impl Resident {
    /// Compute round 0, then keep it current on a thread of its own. Returns after round 0, so the first call the front
    /// takes reads a held answer.
    pub fn start(root: &Path) -> Resident {
        Resident::start_with(root, None)
    }

    /// `start`, with duty 2's process census the plan-pace family census asks which memo-less seats are gone.
    pub fn start_with(root: &Path, program: Option<LiveReader>) -> Resident {
        Resident::start_full(root, program, None)
    }

    /// `start_with`, plus duty 2's seat verdicts, which the spawn reading's rows carry.
    pub fn start_full(root: &Path, program: Option<LiveReader>, verdicts: Option<LiveReader>) -> Resident {
        let init_settings = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        let buffer = init_settings
            .number("planner.watch_buffer_bytes")
            .filter(|n| n.is_finite() && *n > 0.0)
            .map_or(0, |n| n.min((16 * 1024 * 1024) as f64) as usize);
        // The watches are taken BEFORE round 0 reads: a change after round 0's read is then always signalled, and one
        // before it is in round 0 (12-03, the resident test: a write right after start was missed when the thread took
        // its watches only once it ran).
        let waiter = Waiter::new(buffer).map(|mut w| {
            for (dir, _) in watched_with(root, &init_settings)
                .into_iter()
                .chain(pace_watched_with(root, &init_settings))
                .chain(memo_watched_with(root, &init_settings))
            {
                if dir.is_dir() {
                    let _ = w.watch_dir(&dir);
                }
            }
            w
        });
        let mut state = Pace::default();
        let held = Held::read(root, now(), &mut state, program.as_ref(), verdicts.as_ref());
        let shared = Arc::new(Shared {
            root: root.to_path_buf(),
            held: RwLock::new(Arc::new(held)),
            stop: AtomicBool::new(false),
            rounds: AtomicU64::new(1),
            census: Mutex::new(Census::default()),
            pace: Mutex::new(state),
            program,
            verdicts,
            native_writer: reading::NativeWriter::new(),
        });
        let (waker, thread, watch_why) = match waiter {
            Ok(waiter) => {
                let waker = waiter.waker();
                let s = Arc::clone(&shared);
                match std::thread::Builder::new()
                    .name("planner-resident".into())
                    .spawn(move || watch(&s, waiter))
                {
                    Ok(t) => (Some(waker), Some(t), None),
                    Err(e) => (None, None, Some(format!("no thread to watch on: {e}"))),
                }
            }
            Err(e) => (None, None, Some(format!("no inotify watch: {e}"))),
        };
        Resident {
            shared,
            waker,
            thread: Mutex::new(thread),
            watch_why,
        }
    }

    /// Recompute now, on the caller's thread (after this duty's own write, so its answer and the door agree at once).
    pub fn refresh(&self) {
        self.shared.round();
    }

    /// The held reading.
    pub fn held(&self) -> Arc<Held> {
        self.shared.held()
    }

    /// How many rounds have run (round 0 included).
    pub fn rounds(&self) -> u64 {
        self.shared.rounds.load(Ordering::SeqCst)
    }

    /// One door fact by name, from the held reading, with its age; the live census is counted at the call, for the
    /// session the call's `payload` names, with the held settings. None for a name this duty does not serve.
    pub fn fact(&self, name: &str, args: &Value, payload: &Value) -> Option<Result<Value, String>> {
        let held = self.held();
        // The live census is counted under the held settings; settings that do not read count nothing (live UNKNOWN, said),
        // never under the defaults.
        let census = |enough: Option<u64>| match held.inputs.settings.as_ref() {
            Ok(s) => self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).live(payload, enough, now(), &Knobs::of(s)),
            Err(why) => serde_json::json!({"live": null, "why": {"what": "the settings", "how": format!("did not read ({why})"),
                                                                 "reader": "settings"}, "parts": {}}),
        };
        if name == facts::CENSUS {
            return Some(Ok(census(args.get("enough").and_then(Value::as_u64))));
        }
        let seat = args.as_str().unwrap_or_default();
        if name == facts::READ {
            if let (Some(s), Some(dir)) = (
                args.get("seat").and_then(Value::as_str),
                args.get("from_native").and_then(Value::as_str),
            ) {
                return Some(reading::read_native_capacity(Path::new(dir), s, now()));
            }
            return Some(Ok(reading::read(&held.inputs, &held.room, &self.shared.root, seat, &census(None), now())));
        }
        let k = &held.knobs;
        let answer = match name {
            facts::PACE => pace::pace(&held.pace.held, seat, now(), k),
            facts::READING => pace::reading(&held.pace, seat, now(), k),
            facts::LINE => pace::line(args, k),
            facts::SUMMARY => Value::from(pace::summary(args)),
            facts::TOKENS => Value::from(pace::tokens(args)),
            facts::ERROR_PRESSURE => Value::from(pace::error_pressure(&args["own"], &args["tokens"], k)),
            facts::CAPACITY_LINE => Value::from(reading::line(args)),
            facts::SEAT_RECORD => held.inputs.register.as_ref().ok().and_then(|r| r.get(seat)?.record.clone()).unwrap_or_default(),
            _ => return facts::fact(&held.inputs, name, seat).map(|v| Ok(facts::aged(v, now() - held.at))),
        };
        Some(Ok(answer))
    }

    /// The session's live subagents by the spawn door's own count (`subagents.live`, under the held settings), or None when
    /// it did not read: what the free-slots memo writer recounts.
    pub fn live_count(&self, payload: &Value) -> Option<i64> {
        let held = self.held();
        let s = held.inputs.settings.as_ref().ok()?;
        let got = self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).live(payload, None, now(), &Knobs::of(s));
        got["live"].as_i64()
    }

    /// The lane ledger's read for the session `payload` names (`census::Census::lanes`), or an UNKNOWN naming why the
    /// settings did not read. This is THE ONE reader `fleet q lanes` prints from, so a census budget that ran out is the
    /// same UNKNOWN line here as at the spawn door, never a zero.
    pub fn lanes(&self, payload: &Value) -> Value {
        let held = self.held();
        let read = |c: &mut crate::census::Census, now: f64, k: &Knobs| c.lanes(payload, now, k);
        match held.inputs.settings.as_ref() {
            Ok(s) => read(&mut self.shared.census.lock().unwrap_or_else(|p| p.into_inner()), now(), &Knobs::of(s)),
            Err(why) => serde_json::json!({"why": format!("settings unread ({why})"), "live": {"live": null}}),
        }
    }

    /// Each subagent of the session `payload` names, with its running verdict at `now` (`census::Census::running`, the
    /// ONE census `fleet q lanes` and the spawn door read), or UNKNOWN naming why it did not read.
    pub fn running(&self, payload: &Value, now: f64) -> Result<std::collections::BTreeMap<String, Option<bool>>, String> {
        let held = self.held();
        let s = held.inputs.settings.as_ref().map_err(|why| format!("settings unread ({why})"))?;
        self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).running(payload, now, &Knobs::of(s))
    }

    /// End the thread and wait for it.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(w) = &self.waker {
            let _ = w.wake();
        }
        if let Some(t) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = t.join();
        }
        let _ = self.shared.native_writer.idle(Duration::from_secs(2));
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.stop();
    }
}

type WatchList = Vec<(PathBuf, Option<Vec<std::ffi::OsString>>)>;

/// The directories whose entries this duty reads, and the entry names that matter in each (None: every entry).
fn watched_with(root: &Path, s: &Settings) -> WatchList {
    // Which directories to watch, not a reading: settings that do not read watch the default places (the settings file's own
    // directory always), and every reading says them UNKNOWN until they read.
    let seats = s.path(root, "planner.seats_dir");
    let catalog = s.path(root, "planner.catalog_file");
    let mut out: Vec<(PathBuf, Option<Vec<std::ffi::OsString>>)> = Vec::new();
    let mut name_in = |dir: PathBuf, name: Option<&std::ffi::OsStr>| {
        match out.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, names)) => {
                if let (Some(names), Some(n)) = (names.as_mut(), name) {
                    names.push(n.to_owned());
                } else {
                    *names = None;
                }
            }
            None => out.push((dir, name.map(|n| vec![n.to_owned()]))),
        }
    };
    name_in(root.to_path_buf(), Some(std::ffi::OsStr::new(OVERRIDES)));
    // The capacity reading's records: the pools record, the modes ledger, and every free-slots memo (a name ending in `*`
    // names a prefix).
    for key in ["planner.pace_record", "planner.modes_ledger"] {
        let file = s.path(root, key);
        if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
            name_in(dir.to_path_buf(), Some(name));
        }
    }
    if let (Some(dir), Some(name)) = (catalog.parent(), catalog.file_name()) {
        name_in(dir.to_path_buf(), Some(name));
    }
    // The register's directory, and its own entry in its parent (so a register made after the start is seen).
    if let (Some(dir), Some(name)) = (seats.parent(), seats.file_name()) {
        name_in(dir.to_path_buf(), Some(name));
    }
    name_in(seats, None);
    out
}

/// The free-slots memos: every seat's memo writer restamps on its own hook events (about one write a second across the
/// estate on 12-07), so a memo that moved is read at most once per `planner.memo_round_floor_s` after the last round, never a
/// round per write (12-07, meta b70cab24: a round per memo write held planner-resident at 32-82% of a core). A name ending
/// in `*` names a prefix.
fn memo_watched_with(root: &Path, s: &Settings) -> WatchList {
    vec![(s.path(root, "planner.slots_dir"), Some(vec![format!("{MEMO_PREFIX}*").into()]))]
}

/// The plan-pace inputs' directories: the collector's usage folder (every entry), the limits record's and the kept
/// targets' (their own names).
fn pace_watched_with(root: &Path, s: &Settings) -> WatchList {
    let k = pace::Knobs::of(root, s);
    let mut out = vec![(k.usage_dir.clone(), None)];
    // The usage folder's own entry in its parent too, so a folder made after the start is seen.
    for file in [&k.usage_dir, &k.limits_file, &k.state_file] {
        if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
            out.push((dir.to_path_buf(), Some(vec![name.to_owned()])));
        }
    }
    out
}

fn watch_sets(root: &Path, settings: &Result<Settings, String>) -> (WatchList, WatchList, WatchList) {
    let fallback;
    let s = match settings {
        Ok(s) => s,
        Err(_) => {
            fallback = Settings::empty();
            &fallback
        }
    };
    (watched_with(root, s), pace_watched_with(root, s), memo_watched_with(root, s))
}

/// `planner.memo_round_floor_s` under the held settings (0: a memo is read at once, the old behaviour).
fn memo_floor_s(held: &Held) -> f64 {
    let s = held.inputs.settings.as_ref().ok();
    s.and_then(|s| s.number("planner.memo_round_floor_s"))
        .filter(|f| f.is_finite() && *f > 0.0)
        .map_or(0.0, |f| f.min(86_400.0))
}

/// Whether a signal names an entry of one of `dirs`.
fn names(dirs: &[(PathBuf, Option<Vec<std::ffi::OsString>>)], sig: &Signal) -> bool {
    match sig {
        Signal::Dir { dir, name, .. } => dirs.iter().any(|(d, names)| {
            d == dir
                && match (names, name) {
                    (None, _) | (_, None) => true,
                    (Some(names), Some(n)) => names.iter().any(|w| match w.to_str().and_then(|w| w.strip_suffix('*')) {
                        Some(prefix) => n.to_str().is_some_and(|n| n.starts_with(prefix)),
                        None => w == n,
                    }),
                }
        }),
        Signal::Overflow => true,
        _ => false,
    }
}

/// The thread: watch every input directory that exists, wait for a change or the next expiry, recompute. A bursty input
/// is read at its floor past the last round, never once per write: a plan-pace input at `planpace.refresh_s` (the
/// collector appends in bursts), a free-slots memo at `planner.memo_round_floor_s`. Settings, register and catalog
/// changes are read at once.
fn watch(shared: &Shared, mut waiter: Waiter) {
    let (mut dirs, mut pace_dirs, mut memo_dirs) = watch_sets(&shared.root, &shared.held().inputs.settings);
    let mut pending: Option<f64> = None;
    loop {
        for (dir, _) in dirs.iter().chain(&pace_dirs).chain(&memo_dirs) {
            if !waiter.watching(dir) && dir.is_dir() {
                let _ = waiter.watch_dir(dir);
            }
        }
        let held = shared.held();
        let end = [held.next_expiry(), pending].into_iter().flatten().reduce(f64::min);
        let timeout = end.map(|end| {
            let secs = end - now();
            let clamped = if secs.is_finite() { secs.clamp(0.0, 86_400.0 * 365.0) } else { 0.0 };
            fleetd_infra::time::safe_duration_secs(clamped)
        });
        // A poll that fails cannot wait: the thread ends, and the held reading still answers with its age (and moves on
        // this duty's own writes).
        let Ok(signals) = waiter.wait(timeout) else {
            return;
        };
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        // A deadline that passed is due even when the wait came back on other entries of a watched directory: .state takes
        // hundreds of unrelated writes a second, so a wait that ends on its timeout is rare, and a floored memo or an
        // expiry waited on it (12-07, neon's read of meta b70cab24).
        let timed_out = signals.is_empty() || end.is_some_and(|e| now() >= e);
        let moved = signals.iter().any(|sig| names(&dirs, sig));
        let paced = signals.iter().any(|sig| names(&pace_dirs, sig));
        let memo = signals.iter().any(|sig| names(&memo_dirs, sig));
        // The earliest floor among the bursty inputs that moved: one round then reads them all.
        let floor = [paced.then_some(held.knobs.refresh_s), memo.then(|| memo_floor_s(&held))]
            .into_iter()
            .flatten()
            .reduce(f64::min)
            .map(|f| held.at + f);
        if let (Some(floor), false, false) = (floor, moved, timed_out) {
            if now() < floor {
                pending = Some(pending.map_or(floor, |p| p.min(floor)));
                continue;
            }
        }
        if moved || paced || memo || timed_out {
            pending = None;
            let fresh = shared.round();
            // A settings change may move the register, the catalog or a plan-pace input to another directory;
            // reuse the Settings already loaded by this round instead of re-reading settings.json 3x.
            (dirs, pace_dirs, memo_dirs) = watch_sets(&shared.root, &fresh.inputs.settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::Instant;

    /// A directory of this test's own. Named by a counter, never by the clock: the two tests start on two threads at
    /// once, and two reads of the f64 clock less than its step (about 0.24 us at today's epoch) apart named ONE directory,
    /// so each test renamed the other's settings file (job_0d6bd600027f3492a61cb240: NotFound at the rename, cap 2 where
    /// 0 was written).
    fn root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("g5res-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("seats")).unwrap();
        fs::write(dir.join("seats/seat-a.json"), br#"{"family": "flash", "project": "p"}"#).unwrap();
        dir
    }

    fn put_words(root: &Path, words: &[&str]) {
        let doc = json!({"subagent_cap.by_family": words});
        let tmp = root.join("settings.json.tmp");
        fs::write(&tmp, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        fs::rename(tmp, root.join("settings.json")).unwrap();
    }

    fn cap_of(r: &Resident) -> Value {
        r.fact("subagent_cap.qualification", &json!("seat-a"), &Value::Null).unwrap().unwrap()["cap"].clone()
    }

    /// Wait until the held reading shows the change, bounded: the product never polls; this test waits on its own
    /// signal-driven rounds. It waits for the reading, not for a round count: a write that is not atomic signals more
    /// than once (the create, then the bytes), and the first round may read the file before its bytes are there.
    fn settle(r: &Resident, what: &str, shows: impl Fn(&Resident) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !shows(r) {
            assert!(Instant::now() < end, "after {} rounds the held reading does not show {what}", r.rounds());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_first_answer_is_held_before_start_returns_and_a_change_moves_it() {
        let root = root();
        put_words(&root, &["seat-a=0"]);
        let r = Resident::start(&root);
        assert!(r.watch_why.is_none(), "{:?}", r.watch_why);
        assert_eq!(cap_of(&r), json!(0), "round 0 is held when start returns");
        put_words(&root, &["seat-a=3"]);
        settle(&r, "an atomic replace of the settings (cap 3)", |r| cap_of(r) == json!(3));
        fs::write(root.join("seats/seat-b.json"), br#"{"family": "flash"}"#).unwrap();
        let class = "no budget: 1-lane class (subagent_cap.default=1)";
        let limit_b = |r: &Resident| r.fact("subagent_cap.limit", &json!("seat-b"), &Value::Null).unwrap().unwrap();
        settle(&r, "a seat written after start, in its 1-lane class", |r| limit_b(r)["source"] == class);
        let b = limit_b(&r);
        assert_eq!(b["source"], class, "{b}");
        r.stop();
        let _ = fs::remove_dir_all(root);
    }


    /// Work per write is bounded: N free-slots memo writes inside `planner.memo_round_floor_s` of the last round are one
    /// round at the floor, never N (12-07, meta b70cab24: a round per memo write, about one a second across the estate,
    /// held planner-resident at 32-82% of a core; each round re-reads every input and walks /proc).
    #[test]
    fn a_burst_of_memo_writes_is_one_round_at_the_floor() {
        let root = root();
        let doc = json!({"planner.memo_round_floor_s": 5});
        let tmp = root.join("settings.json.tmp");
        fs::write(&tmp, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        fs::rename(tmp, root.join("settings.json")).unwrap();
        fs::create_dir_all(root.join(".state")).unwrap();
        let r = Resident::start(&root);
        assert!(r.watch_why.is_none(), "{:?}", r.watch_why);
        let before = r.rounds();
        for i in 0..20 {
            let tmp = root.join(".state/.memo.tmp");
            fs::write(&tmp, fleetd_infra::json::encode(&json!({"v": 1, "at": i, "seat": "seat-a", "running": i})).unwrap()).unwrap();
            fs::rename(&tmp, root.join(".state").join(format!("{MEMO_PREFIX}seat-a.json"))).unwrap();
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(r.rounds(), before, "20 memo writes inside the floor ran rounds of their own");
        // Unrelated writes in the same directory keep the wait waking on signals; the floor still comes due.
        let stop = Arc::new(AtomicBool::new(false));
        let noise = {
            let (stop, path) = (Arc::clone(&stop), root.join(".state/unrelated.json"));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let _ = fs::write(&path, b"{}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        settle(&r, "the memos read at the floor, under unrelated writes", |r| r.rounds() > before);
        stop.store(true, Ordering::SeqCst);
        let _ = noise.join();
        std::thread::sleep(Duration::from_millis(300));
        assert!(r.rounds() - before <= 2, "{} rounds for one burst", r.rounds() - before);
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_old_reading_answers_with_its_age_and_never_refuses_to_answer() {
        let root = root();
        put_words(&root, &["seat-a=2"]);
        let r = Resident::start(&root);
        r.stop();
        // The watcher is gone: nothing will move the reading again. It still answers, with its age.
        std::thread::sleep(Duration::from_millis(20));
        let got = r.fact("subagent_cap.limit", &json!("seat-a"), &Value::Null).unwrap().unwrap();
        assert_eq!((got["limit"].clone(), got["source"].clone()), (json!(2), json!("seat word seat-a=")));
        assert!(got["age_s"].as_f64().unwrap() >= 0.02, "{got}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn wave3_start_clamps_huge_watch_buffer_and_memo_floor() {
        let root = root();
        let doc = json!({
            "planner.watch_buffer_bytes": 1e30,
            "planner.memo_round_floor_s": 1e30,
        });
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let r = Resident::start(&root);
        let floor = memo_floor_s(&r.held());
        assert!(
            Duration::try_from_secs_f64(floor).is_ok() && floor <= 86_400.0,
            "memo_floor_s must stay bounded for Duration::from_secs_f64: {floor}"
        );
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn round_dedup_reads_settings_and_even_pace_once_with_identical_output() {
        let root = root();
        fs::create_dir_all(root.join(".state")).unwrap();
        // Pad settings.json (~60 KiB) and even-pace.json (~80 KiB) so duplicate reads show up cleanly in rchar.
        let settings_doc = json!({
            "subagent_cap.by_family": ["seat-a=4"],
            "planner.pace_record": ".state/even-pace.json",
            "autoswitch.agy_usage_record": "agy-usage.json",
            "x.pad": "s".repeat(60_000),
        });
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&settings_doc).unwrap()).unwrap();
        let pace_doc = json!({
            "at": 1_800_000_000.0,
            "rooms": [{
                "name": "claude-pool",
                "family": "anthropic",
                "provider": "anthropic",
                "scope": "shared",
                "state": "READ",
                "left_pct": 85.0,
                "capacity_pct": 100.0,
                "read_at": 1_800_000_000.0,
                "fresh_until": 1_800_003_600.0,
                "pad": "e".repeat(80_000),
            }]
        });
        fs::write(root.join(".state/even-pace.json"), fleetd_infra::json::encode(&pace_doc).unwrap()).unwrap();
        let agy_doc = json!({
            "v": 1,
            "at": 1_800_000_000.0,
            "bucket": "gemini-weekly",
            "accounts": [{
                "name": "acct1",
                "remaining": 0.9,
                "resets_at": 1_800_600_000.0,
                "group": "gemini",
                "why": null,
            }]
        });
        fs::write(root.join(".state/agy-usage.json"), fleetd_infra::json::encode(&agy_doc).unwrap()).unwrap();

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        let at = 1_800_000_010.0;
        // Measure one deduplicated round + watch_sets refresh.
        let mut pace_state = Pace::default();
        let b0 = rchar();
        let held = Held::read(&root, at, &mut pace_state, None, None);
        let (d1, p1, m1) = watch_sets(&root, &held.inputs.settings);
        let delta = rchar().saturating_sub(b0);

        // Single pass reads ~60 KiB settings + ~80 KiB even-pace + tiny files (~150 KiB total).
        // Duplicate 4x settings (~240 KiB) + 2x even-pace (~160 KiB) would exceed 400 KiB.
        assert!(delta < 230_000, "deduped round + watch_sets read {delta} B (expected single read < 230 KiB)");
        assert!(!d1.is_empty() && !p1.is_empty() && !m1.is_empty());

        // Output matches uncached Inputs::load + Room::load identically.
        let uncached_inputs = Inputs::load(&root, at);
        let uncached_room = Room::load(&root, &uncached_inputs.settings, at);
        assert_eq!(held.inputs.agy_room, uncached_inputs.agy_room);
        assert_eq!(held.inputs.door("seat-a"), uncached_inputs.door("seat-a"));
        assert_eq!(
            held.room.pools.as_ref().map(|v| v.iter().map(|p| &p.name).collect::<Vec<_>>()),
            uncached_room.pools.as_ref().map(|v| v.iter().map(|p| &p.name).collect::<Vec<_>>()),
        );
        let _ = fs::remove_dir_all(root);
    }
}
