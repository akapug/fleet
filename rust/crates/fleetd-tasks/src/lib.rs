//! Duty 8: tasks, custody, lanes, owner asks.

#![deny(unsafe_code)]


// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
pub mod actuator;
pub mod archive;
pub mod argv;
pub(crate) mod argv_usage;
pub mod automeld;
pub mod board;
mod boardgate;
pub mod books;
pub mod brief;
pub mod burn;
pub mod burndown;
// Keep the ledger verifier's existing import path for Duty 13.
pub use fleetd_infra::fs::chain;
pub mod clock;
pub mod close_proposal;
pub mod comment_ask;
pub mod commitproof;
pub mod custody;
pub mod custodyserve;
pub mod duetruth;
pub mod fence;
pub mod finished;
pub mod verdict_due;
mod fromoutside;
pub use fromoutside::{asked_line, hand_to, handed_of};
pub mod git;
pub mod gitfiles;
pub mod gitread;
pub mod goalcriteria;
pub mod goalround;
pub mod goals;
pub mod handoff;
pub mod health;
pub mod kept;
pub mod lane_census;
pub mod lanes_unlanded;
pub mod moved;
pub mod movein;
pub mod lane_ledger;
pub mod laneboard;
pub mod lane_spawn;
pub mod lanes;
pub use fleetd_infra::ledger;
pub mod legacy;
pub mod notes;
pub mod override_door;
pub mod owner;
pub use owner::dispatch::PlanAssignment;
pub mod pause;
pub mod paused;
pub mod peek;
pub mod places;
pub use verbs::close::REVERT_WORDS;
/// Whose a thing is, for the landing, which asks the seats through this crate and has no tie of its own to theirs.
pub use fleetd_seats::realms::keeper_of;
/// Landing and task close must agree on which release is live and where its follow state lives.
pub use fleetd_seats::duty::{fabd_follows, live_estate_root, live_release_commit};
pub mod record;
pub(crate) mod reopen;
/// How one task row is dated, ended and closed: the one reader the burn-down and the health report fold by.
pub mod rowfold;
pub mod report;
pub mod resident;
pub mod gone;
pub mod retire;
pub mod secondtime;
pub mod settings;
pub mod spare;
pub mod stale;
pub mod stash;
pub mod taskmirror;
pub mod text;
pub mod trash_release;
pub mod trunkgain;
pub mod union;
pub mod vcs;
pub mod update;
pub mod waits;
pub mod verbs;
pub mod wallhandoff;
pub mod warmup;
pub mod work;
pub mod workgc;
pub mod workgc_rescue;
pub mod workgc_rotation;

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "tasks, custody, lanes, owner asks";

/// The ops this crate answers. The front's route ledger marks exactly these `duty` (fleetd-front routes tests).
pub const SERVED_OPS: &[&str] = &[
    "owner.run",
    "pause.cmd",
    "task.add",
    "task.burn",
    "task.claim",
    "task.close",
    "task.comment",
    "task.handoff",
    "task.health",
    "task.history",
    "task.list",
    "task.observed",
    "task.place",
    "task.priorities",
    "task.reopen",
    "task.report",
    "task.show",
    "task.standdown",
    "task.update",
    "work.claim",
    "work.list",
    "work.peek",
    "work.release",
    "work.stash",
    "work.gc",
    "work.reap",
];

/// The `cli.run` verbs this duty answers, each the first words of a CLI ledger row naming duty 8 (ledger/duty8.jsonl): the
/// routes `fleet lanes`, `fleet note`, `fleet stale` and the `fleet q` books it owns.
pub const VERBS: &[&str] = &[
    "lanes",
    "q lanes",
    "task mirror",
    "note",
    "stale",
    "stale sweep",
    "q places",
    "q saiddone",
    "q acts",
    "q asks",
    "q lane-end",
    "q lane-fill",
    "q idle-seat",
    "q paused-work",
    "q compat fleet run-next",
    "q compat fleet queue-pull",
    "q compat fleet park-handoff",
    "q compat fleet advisor",
];

fn words_write(request: &Map<String, Value>) -> bool {
    fleetd_infra::duty::words(request).is_some_and(|w| {
        notes::writes(&w)
            || lanes::writes(&w)
            || stale::writes(&w)
            || taskmirror::writes(&w)
            || custodyserve::writes(&w)
    })
}

pub type PlanAnswer = std::sync::Arc<dyn Fn(&[String]) -> fleetd_infra::duty::CliAnswer + Send + Sync>;

pub type HolderLiveness = std::sync::Arc<dyn Fn(&str, Option<&str>) -> Option<&'static str> + Send + Sync>;

/// What a seat duty alone reads of one seat, by name ([`fleetd_seats::duty::OwnReads`]).
pub type OwnReader = std::sync::Arc<dyn Fn(&str) -> fleetd_seats::duty::OwnReads + Send + Sync>;

/// How long a READ waits for the record's fold lock before it answers UNKNOWN (1 s).
const READ_LOCK_LABEL: &str = "read lock wait";
/// How long a WRITE waits for the record's fold lock before it answers UNKNOWN (15 s).
const WRITE_LOCK_WAIT_MS: u64 = 15_000;
const WRITE_LOCK_LABEL: &str = "write lock wait";
const WARM_ESTIMATE_BASELINE_S: u64 = 20;
const WARMING_PREFIX: &str = "the task list is being read in after a new version";

fn caller_place(loc: &std::panic::Location<'_>) -> String {
    let file = Path::new(loc.file())
        .file_name()
        .map_or_else(|| loc.file().to_owned(), |f| f.to_string_lossy().into_owned());
    format!("{file}:{}", loc.line())
}

fn warming_message(started: std::time::Instant) -> String {
    let est = WARM_ESTIMATE_BASELINE_S.saturating_sub(started.elapsed().as_secs()).max(1);
    format!("{WARMING_PREFIX}, about {est} s; run it again")
}

fn unavailable_refusal(why: &str) -> Refusal {
    let detail = if why.starts_with(WARMING_PREFIX) {
        text::cut(why, 300)
    } else {
        format!("the native task record could not be read safely ({})", text::cut(why, 300))
    };
    Refusal::with("task_unavailable", detail)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WarmState {
    #[default]
    Idle,
    Running,
    Done,
}

/// Clears `Folds::holder` on drop (including early error returns and panics); declare AFTER the `record` mutex guard
/// so the holder label is cleared while `record` is still held and can never clobber a subsequent holder.
struct RecordHolderGuard<'a>(&'a Mutex<Option<(std::time::Instant, Option<String>)>>);

impl<'a> RecordHolderGuard<'a> {
    fn new(slot: &'a Mutex<Option<(std::time::Instant, Option<String>)>>, by: Option<&str>) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::time::Instant::now(), by.map(str::to_owned)));
        Self(slot)
    }
}

impl Drop for RecordHolderGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Records `warming_since` if not already set by an outer warmer, and clears it on drop only when this guard set it.
struct WarmingSinceGuard<'a> {
    slot: &'a Mutex<Option<std::time::Instant>>,
    owned: bool,
}

impl<'a> WarmingSinceGuard<'a> {
    fn enter(slot: &'a Mutex<Option<std::time::Instant>>) -> Self {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        let owned = g.is_none();
        if owned {
            *g = Some(std::time::Instant::now());
        }
        Self { slot, owned }
    }
}

impl Drop for WarmingSinceGuard<'_> {
    fn drop(&mut self) {
        if self.owned {
            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// Owns the initial startup warm lifecycle on `Folds`: transitions `Idle -> Running` and records `warming_since` on
/// creation, and ALWAYS clears `warming_since`, marks `Done`, and notifies `wait_warm` waiters on drop (normal finish,
/// spawn failure, error, or panic).
struct WarmRunGuard {
    folds: std::sync::Arc<Folds>,
    owns_warming: bool,
}

impl WarmRunGuard {
    fn begin(folds: std::sync::Arc<Folds>) -> Option<Self> {
        let (lock, _) = &folds.warm_state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *state != WarmState::Idle {
            return None;
        }
        *state = WarmState::Running;
        drop(state);
        let mut warming = folds.warming_since.lock().unwrap_or_else(|e| e.into_inner());
        let owns_warming = warming.is_none();
        if owns_warming {
            *warming = Some(std::time::Instant::now());
        }
        drop(warming);
        Some(Self { folds, owns_warming })
    }
}

impl Drop for WarmRunGuard {
    fn drop(&mut self) {
        if self.owns_warming {
            *self.folds.warming_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        let (lock, cvar) = &self.folds.warm_state;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = WarmState::Done;
        cvar.notify_all();
    }
}

/// The task folds one state root holds: the native record and the routed union, each behind its own lock, the
/// union's always taken before the record's.
#[derive(Default)]
pub(crate) struct Folds {
    union: Mutex<union::Union>,
    record: Mutex<Option<record::Record>>,
    holder: Mutex<Option<(std::time::Instant, Option<String>)>>,
    warming_since: Mutex<Option<std::time::Instant>>,
    /// Lifecycle of the single cold-start background warmer (`warm_start` / `wait_warm`).
    warm_state: (Mutex<WarmState>, std::sync::Condvar),
    /// Where a write that lifts a hold is posted (`resident::after::LIFTED`), bound by the front's composition.
    poster: std::sync::OnceLock<fleetd_bones::Poster>,
    /// Last published `(view, rows)` snapshot for nonblocking hook readers while `union`/`record` is contended.
    last_union: Mutex<Option<TaskUnion>>,
}

impl Folds {
    #[track_caller]
    pub(crate) fn with_record<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let wait_ms = settings.follow_read_lock_wait_ms;
        let by = caller_place(std::panic::Location::caller());
        self.with_record_wait(root, settings, wait_ms, Some(&by), READ_LOCK_LABEL, f)
    }

    pub(crate) fn with_record_write<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        by: &str,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        self.with_record_wait(root, settings, WRITE_LOCK_WAIT_MS, Some(by), WRITE_LOCK_LABEL, f)
    }

    /// [`Folds::with_record`] that NAMES `by` as the hold while it works, keeping the read's own wait (`settings.follow_read_lock_wait_ms`).
    pub(crate) fn with_record_named<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        by: &str,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let wait_ms = settings.follow_read_lock_wait_ms;
        self.with_record_wait(root, settings, wait_ms, Some(by), READ_LOCK_LABEL, f)
    }

    /// [`Folds::with_record`], bounded by `wait_ms` and naming `by` as this call's holder while it works.
    fn with_record_wait<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        wait_ms: u64,
        by: Option<&str>,
        key: &'static str,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        let mut held = loop {
            match self.record.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if wait_ms == 0 || std::time::Instant::now() >= deadline {
                        if let Some(started) = *self.warming_since.lock().unwrap_or_else(|e| e.into_inner()) {
                            return Err(warming_message(started));
                        }
                        let had = self.holder.lock().unwrap_or_else(|e| e.into_inner());
                        return Err(match had.as_ref() {
                            Some((since, who)) => format!(
                                "UNKNOWN: task record fold lock busy past {key} ({wait_ms}ms); {} has held it since {} ({:.1}s); run it again",
                                who.as_deref().unwrap_or("another call"),
                                crate::clock::iso(crate::clock::now() - since.elapsed().as_secs_f64()),
                                since.elapsed().as_secs_f64(),
                            ),
                            None => format!(
                                "UNKNOWN: task record fold lock busy past {key} ({wait_ms}ms); the holder is not named on this call; run it again"
                            ),
                        });
                    }
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(std::time::Duration::from_millis(5).min(rem));
                }
            }
        };
        let _holder = RecordHolderGuard::new(&self.holder, by);
        match held.as_mut() {
            Some(record) => record.reread(settings),
            None => *held = Some(record::Record::open(root, settings)?),
        }
        let record = held.as_mut().expect("opened above");
        let out = f(record);
        let lifted = std::mem::take(&mut record.lifted);
        drop(_holder);
        drop(held);
        if let Some(poster) = self.poster.get() {
            for (kind, seat) in lifted {
                if let Err(why) = poster.post(kind, &seat, serde_json::json!({"seat": seat})) {
                    eprintln!("after-free: {kind} was not posted, the next look finds it: {why}");
                }
            }
        }
        out
    }

    fn lock_union(&self, wait_ms: u64) -> Result<std::sync::MutexGuard<'_, union::Union>, String> {
        let mut deadline = None;
        loop {
            match self.union.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let Some(started) = *self.warming_since.lock().unwrap_or_else(|e| e.into_inner()) else {
                        return Ok(self.union.lock().unwrap_or_else(|e| e.into_inner()));
                    };
                    let end = *deadline.get_or_insert_with(|| {
                        std::time::Instant::now() + std::time::Duration::from_millis(wait_ms)
                    });
                    if wait_ms == 0 || std::time::Instant::now() >= end {
                        return Err(warming_message(started));
                    }
                    let rem = end.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(std::time::Duration::from_millis(5).min(rem));
                }
            }
        }
    }

    /// The routed union's rows, read on (`Union::read_kept`); `save` is whether this read may write the checkpoint.
    pub(crate) fn union_rows(&self, root: &Path, st: &settings::Settings, save: bool) -> Result<std::sync::Arc<union::Rows>, String> {
        let paths = union::Paths::of(st)?;
        self.lock_union(st.follow_read_lock_wait_ms)?.read_kept(root, st, &paths, save)
    }

    /// Single-lock read of both the merged task view and the routed union rows (one union lock, one record refresh,
    /// reusing `st` instead of re-reading settings.json), updating the lock-free snapshot kept for hook callers.
    pub(crate) fn task_union(&self, root: &Path, st: &settings::Settings, save: bool) -> Result<TaskUnion, String> {
        self.task_union_inner(root, st, save, true)
    }

    /// Blocking variant used by `warm_start` itself so the warmer never times out on its own `warming_since`.
    pub(crate) fn task_union_warm(&self, root: &Path, st: &settings::Settings) -> Result<TaskUnion, String> {
        self.task_union_inner(root, st, true, false)
    }

    fn task_union_inner(&self, root: &Path, st: &settings::Settings, save: bool, bound_while_warming: bool) -> Result<TaskUnion, String> {
        let paths = union::Paths::of(st)?;
        let mut reader = if bound_while_warming {
            self.lock_union(st.follow_read_lock_wait_ms)?
        } else {
            self.union.lock().unwrap_or_else(|e| e.into_inner())
        };
        let (first, began) = (reader.unread(), std::time::Instant::now());
        let rows = reader.read_kept(root, st, &paths, save)?;
        let read_s = began.elapsed().as_secs_f64();
        if first { self.warm_record(root, st); }
        let view = self.with_record(root, st.clone(), |record| {
            record.refresh()?;
            if first && (reader.stats.stood > 0 || record.stood.is_ok()) {
                let members = (reader.stats.stood, reader.ledgers());
                eprintln!("{}", warmup::stood_line(members, reader.stats.whole_ms as f64 / 1e3, &record.stood, read_s + record.opened_s));
            }
            Ok(reader.current_with_native(&rows, record))
        })?;
        *self.last_union.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::sync::Arc::clone(&view), std::sync::Arc::clone(&rows)));
        Ok((view, rows))
    }

    /// The record, opened before its first reader. One that was read whole was written down as it opened; it is let go and
    /// taken up from there, for the reason [`union::Union`] is (its `take_up_again`). A fault is said by the reader that meets it.
    /// native-only: the record itself, opened for the merged view and read back from its checkpoint
    pub(crate) fn warm_record(&self, root: &Path, st: &settings::Settings) {
        let mut held = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_some() { return; }
        let _holder = RecordHolderGuard::new(&self.holder, Some("startup task fold"));
        let _warming = WarmingSinceGuard::enter(&self.warming_since);
        let open = || record::Record::open(root, st.clone());
        let Ok(mut record) = open() else { return };
        if let (Err(why), true) = (record.stood.clone(), record.saved()) {
            drop(record);
            fleetd_infra::alloc::trim();
            let Ok(again) = open() else { return };
            record = again;
            record.stood = Err(why);
        }
        *held = Some(record);
    }

    /// Wait up to `timeout` for the initial `warm_start` fold to complete; returns `true` when done (or never started).
    pub(crate) fn wait_warm(&self, timeout: std::time::Duration) -> bool {
        let (lock, cvar) = &self.warm_state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *state != WarmState::Running {
            return true;
        }
        let deadline = std::time::Instant::now() + timeout;
        while *state == WarmState::Running {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if rem.is_zero() {
                return false;
            }
            let (next, waited) = cvar.wait_timeout(state, rem).unwrap_or_else(|e| e.into_inner());
            state = next;
            if waited.timed_out() && *state == WarmState::Running {
                return false;
            }
        }
        true
    }

    /// Write the record's fold for the next start, when it is worth it (`Record::kept`): encoded under the record's lock,
    /// written outside it.
    pub(crate) fn keep_record(&self, at_stop: bool) {
        let held = || self.record.lock().unwrap_or_else(|e| e.into_inner());
        let Some(keep) = held().as_mut().and_then(|record| record.kept(at_stop)) else { return };
        match keep.write() {
            Ok(_) => if let Some(record) = held().as_mut() { record.written(&keep) },
            Err(why) => eprintln!("fleetd: task record: its fold was not kept ({why})"),
        }
    }

    /// Read and fold whole again, beside the readers and with no lock of theirs, each ledger whose last whole read is half as
    /// old as a start may trust (24 h), so no start has to. One that holds other bytes than its fold
    /// was made of, or that this program folds to other rows, is let go with what was kept and every view of it: its next
    /// reader takes it whole, and says what is wrong.
    pub(crate) fn prove_aged(&self, root: &Path, st: &settings::Settings) {
        let limit = st.ledger.stand_for / 2;
        if limit.is_zero() { return; }
        let routed = self.union.lock().unwrap_or_else(|e| e.into_inner()).aged(limit);
        let native = self.record.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|r| r.aged(limit));
        let judge = |got: Result<bool, String>, kept: Option<PathBuf>| match got {
            Ok(false) => {}
            Ok(true) => {
                if let Some(kept) = kept { let _ = std::fs::remove_file(kept); }
                self.union.lock().unwrap_or_else(|e| e.into_inner()).let_views_go();
                *self.last_union.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            // It moved while it was read, three times: the next round asks again, and no start trusts it past its time.
            Err(why) => eprintln!("fleetd: a task ledger was not proved again: {why}"),
        };
        for proof in routed {
            let kept = union::Paths::of(st).ok().map(|paths| union::checkpoint_path(root, &paths));
            judge(union::Union::prove(&self.union, &proof, st.ledger), kept);
        }
        if let Some(proof) = native {
            judge(record::Record::prove(&self.record, &proof, st), Some(record::checkpoint_path(root, &proof.path)));
        }
    }

}

/// Duty 8 over one state root: its settings and its records, each behind its own lock.
pub struct Tasks {
    root: PathBuf,
    /// The record and the routed union, shared with the custody actuator (`Folds`).
    folds: std::sync::Arc<Folds>,
    owner: Mutex<Option<owner::Queues>>,
    dispatches: Mutex<Option<owner::dispatch::Book>>,
    /// The lane board's resident (its kept git answers, made at the first reader), who holds it, and the boards its
    /// walks last answered (`boardgate`).
    board: Arc<boardgate::Gate>,
    /// Where the owner queue's DMs go: duty 9's chat, unbound until it lands.
    chat: Box<dyn owner::Chat>,
    /// Duty 14's owner phone notifier (`fleetd-actuators::notify_cli`), bound by the front's composition for
    /// `fleet decide file|revise` reachability and delivery. Unbound falls back to [`owner::NO_PUSH`].
    owner_notifier: Option<Arc<dyn owner::OwnerNotifier>>,
    card_reader: Option<owner::CardReader>,
    /// The seat domain the custody verbs read (state root's `seats/`, the chat dir), bound by the composition.
    custody_domain: Mutex<Option<custodyserve::Domain>>,
    /// The bound custody actuator, made at the first custody verb.
    custody: Mutex<Option<custodyserve::Custody>>,
    /// Duty 2's seat-domain holder liveness reader, bound by the front's composition (`release --stale`).
    holder_liveness: Option<HolderLiveness>,
    /// Duty 2's seat verdict reader (the word `fleet seat state` prints), bound by the front's composition; a handoff
    /// refuses a seat that takes no handed work (`handoff::UNTAKEN_STATES`). Unbound, or None from it, never refuses.
    seat_state: Option<SeatState>,
    /// Batch seat verdict reader over ONE process census walk (`SeatsDuty::verdicts`), used by `dead_seat_sweep` so
    /// sweeping N distinct owners walks `/proc` once instead of N times.
    seat_states: Option<SeatStates>,
    land_bench: Option<LandBenchReader>,
    seat_rations: Option<SeatRations>,
    /// Duty 2's reader of a seat's running helpers and armed timers (`fab task list --mine --moved`), bound by the front's
    /// composition; unbound, that page says both are UNKNOWN.
    own_reads: Option<OwnReader>,
    /// The lane ledger's read (`fleet q lanes`), bound by the front's composition to duty 10's one census reader. Unbound
    /// is a named UNKNOWN on that verb, never a zero board. The reader carries BOTH halves of the census (the running
    /// rows and the session's shells), so one call reads one table: a second `shells` reader would be a second instrument
    /// over that table, free to disagree with the first.
    lanes_reader: Mutex<Option<laneboard::LanesReader>>,
    slot_budget_reader: Mutex<Option<SlotBudgetReader>>,
    plan_answer: Mutex<Option<PlanAnswer>>,
    lane_grader: Mutex<Option<laneboard::LaneGrader>>,
    pid_namer: Mutex<Option<PidNamer>>,
    /// The mounted `asks` projection's query reader (`fleet q asks`), bound by the front's composition.
    asks_reader: Mutex<Option<resident::asks::AsksReader>>,
    /// The mounted bones kernel's projection inventory (`fab projections`), bound by the front's composition.
    projections_reader: Mutex<Option<ProjectionsReader>>,
    /// The resident's last count of what is left ([`health::read_left`]); none until the first one of this start.
    left_reading: Mutex<Option<Arc<health::Reading>>>,
    /// When this resident opened.
    opened: f64,
    /// The goal rounds running now, and those held back after a round that did not record (crate::goalround).
    rounds: Mutex<goalround::Rounds>,
    /// Optional mountinfo path override for `fab work gc` (None reads `FLEET_GC_MOUNTINFO` or `/proc/self/mountinfo`).
    pub gc_mountinfo: Option<PathBuf>,
}

/// The numbered lane budget for a dispatch recipient, or why no number can be accepted.
/// (asking seat, pid, room) -> whose the pid is.
pub type PidNamer = Arc<dyn Fn(&str, i64, &str) -> Option<String> + Send + Sync>;
pub type SlotBudgetReader = Arc<dyn Fn(&str) -> Result<u64, String> + Send + Sync>;

/// A seat's verdict (`fleet seat state`'s word), or None when it did not read.
pub type SeatState = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Batch seat verdicts over one census walk: seat -> verdict (or None when unread).
pub type SeatStates = std::sync::Arc<dyn Fn(&[String]) -> std::collections::BTreeMap<String, Option<String>> + Send + Sync>;

pub type LandBenchReader = Arc<dyn Fn(&str, &str, &std::collections::BTreeSet<String>)
    -> Result<fleetd_chat::meld::review::LandBench, String> + Send + Sync>;

/// The capacity mode that rations each named seat, as duty 10's board reads it (fleetd-chat deafwake.rs `Rations`).
pub type SeatRations = Arc<dyn Fn(&[String]) -> fleetd_chat::deafwake::Rations + Send + Sync>;

pub type ProjectionsReader = std::sync::Arc<dyn Fn() -> Result<Value, String> + Send + Sync>;

/// Which records a reader across a duty seam wants copied out (`Tasks::rows_where` takes it as is): the planner's held, owned or ranked rows.
pub type Keep<'a> = dyn Fn(&Map<String, Value>) -> bool + 'a;
/// One selection from a held snapshot of the record (`Tasks::select`): the records `Keep` passes, copied out.
pub type Pick<'a> = dyn Fn(&Keep<'_>) -> Vec<Value> + 'a;
pub type Select<'a> = dyn Fn(&Pick<'_>) -> Vec<Value> + 'a;

/// Why a reader may read the native record alone. Its open rows are half of the open rows, so a reader that means
/// to leave the routed ones out names its reason here; every other door of [`Tasks`] reads both.
#[derive(Clone, Copy, Debug)]
pub enum NativeOnly {
    /// The friction autopilot follows the rows it filed itself, natively, and writes only those.
    FrictionAutopilot,
    /// A hook's second best while the routed union is not folded yet: half the rows now, not none.
    RoutedNotFolded,
}

/// The merged task view paired with the routed union rows that back it.
pub type TaskUnion = (std::sync::Arc<union::View>, std::sync::Arc<union::Rows>);

fn keep_books(books: &mut [owner::Book]) {
    for book in books {
        if let Err(why) = book.keep() { eprintln!("fleetd: the fold of {} is not kept: {why}", book.path()); }
    }
}

impl Tasks {
    /// The duty over `root`. Nothing is read until the first call: a duty never holds the front's start (docs/duty1-front.md
    /// "Duty contract").
    pub fn open(root: &Path) -> Tasks {
        Tasks {
            root: root.to_path_buf(),
            folds: std::sync::Arc::new(Folds::default()),
            owner: Mutex::new(None),
            dispatches: Mutex::new(None),
            board: Arc::default(),
            chat: Box::new(owner::NoChat),
            owner_notifier: None,
            card_reader: None,
            custody_domain: Mutex::new(None),
            custody: Mutex::new(None),
            holder_liveness: None,
            seat_state: None,
            seat_states: None,
            land_bench: None,
            seat_rations: None,
            own_reads: None,
            lanes_reader: Mutex::new(None),
            slot_budget_reader: Mutex::new(None),
            plan_answer: Mutex::new(None),
            lane_grader: Mutex::new(None),
            pid_namer: Mutex::new(None),
            asks_reader: Mutex::new(None),
            projections_reader: Mutex::new(None),
            left_reading: Mutex::new(None),
            opened: clock::now(),
            rounds: Mutex::default(),
            gc_mountinfo: None,
        }
    }

    pub fn warm_start(self: &std::sync::Arc<Self>) {
        let Some(guard) = WarmRunGuard::begin(std::sync::Arc::clone(&self.folds)) else {
            return;
        };
        let tasks = std::sync::Arc::clone(self);
        let git_bin = crate::git::git_bin();
        let _ = std::thread::Builder::new().name("fleetd-tasks-warm".into()).spawn(move || {
            let guard = guard;
            match settings::Settings::load(&tasks.root) {
                Ok(st) => {
                    // The owner's two books beside the record: On You and every other reader of them goes on from what is
                    // kept here, and no page of his reads the whole history.
                    let mut books = [
                        owner::Book::new(tasks.root.join(&st.decisions_file), st.ledger, true),
                        owner::Book::new(tasks.root.join(&st.asks_file), st.ledger, false),
                    ];
                    keep_books(&mut books);
                    let warmed = fleetd_infra::dutyio::fold("fleetd-tasks-warm", || {
                        tasks.folds.task_union_warm(&tasks.root, &st)
                    });
                    if let Ok((_, rows)) = &warmed {
                        crate::git::with_bin(git_bin.as_deref(), || commitproof::warm_out_sets(rows, &tasks.root));
                    }
                    tasks.folds.keep_record(false);
                    drop(guard);
                    let weak = std::sync::Arc::downgrade(&tasks);
                    drop(tasks);
                    loop {
                        std::thread::sleep(union::CHECKPOINT_EVERY);
                        let Some(tasks) = weak.upgrade() else { return };
                        let Ok(st) = settings::Settings::load(&tasks.root) else { continue };
                        fleetd_infra::dutyio::fold("fleetd-tasks-keep", || {
                            tasks.folds.prove_aged(&tasks.root, &st);
                            tasks.folds.keep_record(false);
                            keep_books(&mut books);
                        });
                    }
                }
                Err(why) => {
                    drop(guard);
                    eprintln!("fleetd: task fold: not folded ({why})");
                }
            }
        });
    }

    pub fn wait_warm(&self, timeout: std::time::Duration) -> bool {
        self.folds.wait_warm(timeout)
    }
    /// Bind Duty 9's chat DM port for `fleet decide` (`comment`, `answer`, `deliver`), replacing `NoChat`.
    pub fn with_chat(mut self, chat: Box<dyn owner::Chat>) -> Tasks { self.chat = chat; self }

    /// Bind Duty 14's owner phone notifier for `fleet decide` (`file`, `revise`).
    pub fn with_owner_notifier(mut self, notifier: Arc<dyn owner::OwnerNotifier>) -> Tasks {
        self.owner_notifier = Some(notifier);
        self
    }

    /// Bind the reader of a card about to be filed for the owner (`fleet asks add`, `fleet decide file`).
    pub fn with_card_reader(mut self, reader: owner::CardReader) -> Tasks { self.card_reader = Some(reader); self }

    pub fn with_holder_liveness(mut self, reader: HolderLiveness) -> Tasks { self.holder_liveness = Some(reader); self }

    pub fn with_seat_state(mut self, reader: SeatState) -> Tasks { self.seat_state = Some(reader); self }

    /// Bind Duty 2's batch seat verdict reader (`SeatsDuty::verdicts`) so sweeps share ONE process census walk.
    pub fn with_seat_states(mut self, reader: SeatStates) -> Tasks { self.seat_states = Some(reader); self }

    /// One seat register and availability pass per preflight, outside the dispatch lock.
    pub fn with_land_bench(mut self, reader: LandBenchReader) -> Tasks { self.land_bench = Some(reader); self }

    /// Bind duty 10's capacity modes, so a routine review ask passes over a seat whose family is rationed (SIP).
    pub fn with_seat_rations(mut self, reader: SeatRations) -> Tasks { self.seat_rations = Some(reader); self }
    pub fn with_own_reads(mut self, reader: OwnReader) -> Tasks { self.own_reads = Some(reader); self }

    pub(crate) fn seat_state(&self, seat: &str) -> Option<String> {
        self.seat_state.as_ref().and_then(|f| f(seat))
    }

    /// The capacity mode that rations each of `seats` (duty 10's board); empty where no capacity reading is bound.
    pub fn seat_rations(&self, seats: &[String]) -> fleetd_chat::deafwake::Rations {
        self.seat_rations.as_ref().map_or_else(Default::default, |read| read(seats))
    }

    pub(crate) fn seat_states_batch(&self, seats: &[String]) -> std::collections::BTreeMap<String, Option<String>> {
        if seats.is_empty() {
            return std::collections::BTreeMap::new();
        }
        if let Some(batch) = &self.seat_states {
            return batch(seats);
        }
        seats.iter().map(|s| (s.clone(), self.seat_state(s))).collect()
    }

    pub(crate) fn holder_liveness(&self, holder: &str, session: Option<&str>) -> Option<&'static str> {
        self.holder_liveness.as_ref().and_then(|f| f(holder, session))
    }

    /// `f` over the bound custody owner, made at its first use and kept.
    fn with_custody<T>(&self, f: impl FnOnce(&custodyserve::Custody) -> T) -> Result<T, String> {
        let st = settings::Settings::load(&self.root)?;
        let domain = self.custody_domain.lock().unwrap_or_else(|e| e.into_inner()).clone()
            .ok_or_else(|| "duty 8 custody: the seat domain is not bound".to_owned())?;
        let mut held = self.custody.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f(held.get_or_insert_with(|| custodyserve::Custody::over(&self.root, &domain, &st, std::sync::Arc::clone(&self.folds)))))
    }

    pub fn custody_outbox_tick(&self) -> Result<Value, String> {
        self.with_custody(|c| c.outbox_tick(clock::now()))
    }

    pub fn pull(&self, limit: usize) -> Value {
        self.with_custody(|c| c.pull(None, Some(limit))).unwrap_or_else(|why| serde_json::json!({"state": "UNKNOWN", "why": why, "items": null}))
    }

    pub fn custody_digest(&self, limit: usize) -> Value {
        self.with_custody(|c| c.digest(limit)).unwrap_or_else(|why| serde_json::json!({"state": "UNKNOWN", "why": why, "items": null}))
    }

    pub fn undo_claim(&self, receipt: &str, by: &str) -> Value {
        self.with_custody(|c| c.actuator().undo_claim(receipt, Some(by)))
            .unwrap_or_else(|why| serde_json::json!({"state": "UNKNOWN", "why": why}))
    }

    /// Whether `caller` may return the adoption `receipt` records (`Actuator::may_return_adoption`).
    pub fn may_return_adoption(&self, receipt: &str, caller: &str) -> Result<bool, String> {
        self.with_custody(|c| c.actuator().may_return_adoption(receipt, caller))?
    }

    pub fn project_lead(&self, project: &str) -> Result<String, String> {
        let st = settings::Settings::load(&self.root)?;
        lanes::lead_of(&self.root, project, &lanes::projects(&self.root)?, &st.lanes)
    }

    /// Who is told, asked or handed what `project`'s lead is: that lead, or who stands in for it. Never the answer to "who may".
    pub fn lead_now(&self, project: &str) -> Result<String, String> {
        Ok(fleetd_seats::team::instead(&self.root, project, self.project_lead(project)?, clock::now()))
    }

    pub fn with_custody_domain(self, state_root: &Path, chat_dir: &Path) -> Tasks {
        *self.custody_domain.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(custodyserve::Domain {
                state_root: state_root.to_path_buf(),
                chat_dir: chat_dir.to_path_buf(),
            });
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Who a seat name stored earlier is NOW (`fleetd_seats::duty::SeatsDuty::who_is_now`): the one read every router here
    /// makes in place of trusting the stored name, over this root's lineage, roster and rest records.
    pub fn who_is_now(&self, name: &str) -> Result<fleetd_seats::duty::Resolved, String> {
        self.seat_domain().seats(&self.root).who_is_now(name).map_err(|e| e.to_string())
    }

    /// Where the seat records are read from: the bound custody domain, else the root's own store paths.
    pub(crate) fn seat_domain(&self) -> custodyserve::Domain {
        self.custody_domain().unwrap_or_else(|| {
            let (chat_dir, state_root) = fleetd_chat::store::resolve_store_paths(&self.root, None);
            custodyserve::Domain { state_root, chat_dir }
        })
    }

    /// The fleet global directory (`_global`) this task duty serves.
    pub(crate) fn global_dir(&self) -> &Path {
        &self.root
    }

    /// The bound custody seat domain (`state_root`, `chat_dir`), when composed by the front.
    pub(crate) fn custody_domain(&self) -> Option<custodyserve::Domain> {
        self.custody_domain.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The ONE canonical chat store for this task duty: the front-bound `(chat_dir, state_root)` when composed
    /// (`with_custody_domain`), else `fleetd_chat::store::resolve_chat_store(&self.root, None)`.
    pub fn chat_store(&self) -> fleetd_chat::ChatStore {
        let domain = self.custody_domain();
        fleetd_chat::store::resolve_chat_store(
            &self.root,
            domain.as_ref().map(|d| (d.chat_dir.as_path(), d.state_root.as_path())),
        )
    }

    /// The ONE canonical chat store directory for this task duty.
    pub fn chat_dir(&self) -> PathBuf {
        self.chat_store().chat_dir
    }

    /// The front's state root: the identity store it proves seats in, its reviews dir and its operator bindings. The
    /// front binds it (`with_custody_domain`); unbound, one root serves both and it is `root`, the global dir.
    pub(crate) fn state_root(&self) -> PathBuf {
        self.custody_domain().map_or_else(|| self.root.clone(), |d| d.state_root)
    }

    /// The bound chat DM port (duty 9, or `NoChat` when unbound).
    pub(crate) fn chat_port(&self) -> &dyn owner::Chat {
        &*self.chat
    }

    /// Bind the lane ledger's read (`lane_ledger`, `fleet q lanes`): duty 10's `Planner::lanes_reader`, the ONE census the
    /// spawn door's `subagents.live` counts. Bound late by the front's composition, because duty 8 may not depend on duty 10.
    pub fn with_lanes_reader(&self, reader: laneboard::LanesReader) {
        *self.lanes_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// Bind duty 10's resident authorization through the front, like the lane ledger reader.
    pub fn with_slot_budget_reader(&self, reader: SlotBudgetReader) {
        *self.slot_budget_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// Numbered addresses require 1..=budget. Bare seats and /self do not need a numbered slot.
    pub fn slot_budget(&self, seat: &str) -> Result<u64, String> {
        let reader = self.slot_budget_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
            .ok_or("the lane budget reader is not bound")?;
        reader(seat)
    }

    pub fn with_plan_answer(&self, answer: PlanAnswer) {
        *self.plan_answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer);
    }

    /// `fleet plan`'s answer to `args` from the bound duty 10 reading, or None when this front composed none.
    pub fn plan_answer(&self, args: &[String]) -> Option<fleetd_infra::duty::CliAnswer> {
        let answer = self.plan_answer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        answer.map(|a| a(args))
    }

    /// The bound lane ledger read, or None when this front composed none.
    pub fn lanes_reader(&self) -> Option<laneboard::LanesReader> {
        self.lanes_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn with_lane_grader(&self, grader: laneboard::LaneGrader) {
        *self.lane_grader.lock().unwrap_or_else(|e| e.into_inner()) = Some(grader);
    }

    /// The bound branch-first grading, or None when this front composed none: an unbound front leaves every row's land
    /// half UNKNOWN (and so `on_main` null), never a guessed verdict.
    pub fn lane_grader(&self) -> Option<laneboard::LaneGrader> {
        self.lane_grader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Bind the reader that says whose helper a pid in a room is (duty 10's census: this crate may not depend on it).
    pub fn with_pid_namer(&self, namer: PidNamer) {
        *self.pid_namer.lock().unwrap_or_else(|e| e.into_inner()) = Some(namer);
    }

    /// "live work" for `pid` in `room`, with whose it is when the bound reader proves an owner.
    pub(crate) fn live_work(&self, asker: &str, pid: &str, room: &str) -> String {
        let namer = self.pid_namer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match namer.and_then(|n| n(asker, pid.parse().ok()?, room)) {
            Some(whose) => format!("live work of {whose}"),
            None => "live work".to_owned(),
        }
    }

    /// Bind the mounted `asks` projection's query reader (`fleet q asks`).
    pub fn with_asks_reader(&self, reader: resident::asks::AsksReader) {
        *self.asks_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// The bound mounted `asks` query reader, or None when unmounted.
    pub fn asks_reader(&self) -> Option<resident::asks::AsksReader> {
        self.asks_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// From here on a write that lifts a hold wakes `after-free` (`resident::after::LIFTED`); unbound, its own look finds it.
    pub fn wake_on_lift(&self, poster: fleetd_bones::Poster) {
        let _ = self.folds.poster.set(poster);
    }

    /// Bind the mounted bones kernel's projection inventory reader (`fab projections`).
    pub fn with_projections_reader(&self, reader: ProjectionsReader) {
        *self.projections_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// The bound mounted kernel's projection inventory reader, or None when unmounted.
    pub(crate) fn projections_reader(&self) -> Option<ProjectionsReader> {
        self.projections_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    // THE DOORS. A task row lives in one of two records: the native one (`follow.jsonl`, a row's `state`) or the routed
    // union (`tasks.jsonl` and each project's own ledger, a row's `status`). Every door below reads both and lets
    // `legacy::pick` say which row speaks for an id, so a reader that says nothing gets every row. The native record alone
    // opens only to a reader that names why ([`NativeOnly`]); fleetd-infra tests/one_copy.rs holds the list of them.

    /// Every task row of both records, caught up to their ledgers. UNKNOWN when either does not read.
    pub fn rows(&self) -> Result<Vec<Value>, String> {
        self.rows_where(|_| true)
    }

    /// Every open row ([`record::closed`] reads either record's word).
    pub fn open_rows(&self) -> Result<Vec<Value>, String> {
        let mut rows = self.rows_where(|row| !record::closed(row))?;
        self.with_record(|r| {
            rows.iter_mut().filter_map(Value::as_object_mut).for_each(|row| r.time_card(row));
            Ok(())
        })?;
        Ok(rows)
    }

    /// Visit every open row across both records (same merge as [`Self::open_rows`]) directly under the fold lock
    /// without cloning `Value::Object` maps or annotating `time_card`.
    /// native-only: the merged open-row visitor, with `legacy::routed` beside it
    pub fn visit_open_rows(&self, mut visit: impl FnMut(&Map<String, Value>)) -> Result<(), String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            let r: &record::Record = r;
            let routed: std::collections::BTreeMap<&str, &record::Row> =
                legacy::routed(&union, r).filter(|(_, row)| !legacy::continued(row)).collect();
            for row in r.items_where(|row| {
                if record::closed(row) {
                    return false;
                }
                let id = record::s(row, "id");
                let superseded = routed.contains_key(union.resolve(id))
                    && legacy::pick(Some(row), union.get(id)) == legacy::Home::Legacy;
                !superseded
            }) {
                visit(row);
            }
            for row in routed.values().copied().filter(|row| !record::closed(row)) {
                visit(row);
            }
            Ok(())
        })
    }

    /// Every open row `seat` owns, oldest first, over the native record and the routed union laid together
    /// ([`Self::task_rows`]): the rows `fab task list --owner` shows. The native record alone is half of them: a seat
    /// whose rows are all routed read as holding none. Err is UNKNOWN, never "none".
    pub fn open_rows_of(&self, seat: &str) -> Result<Vec<Value>, String> {
        Ok(open_in(&*self.task_rows(&settings::Settings::load(&self.root)?)?, |row| owned_by(row, seat)))
    }

    /// `seat`'s open rows whose next step is its own now (as [`Self::open_work_of`] counts them), each with its project.
    pub fn next_of(&self, seat: &str, now: f64) -> Result<Vec<(String, String)>, String> {
        use resident::offer::Standing::{InWork, Ready};
        let view = self.task_rows(&settings::Settings::load(&self.root)?)?;
        let rules = resident::offer::Rules::of_root(&self.root);
        Ok(view.values().filter(|row| !record::closed(row) && record::owner_of(row).eq_ignore_ascii_case(seat) && matches!(rules.standing(row, now), Ready | InWork))
            .filter_map(|row| Some((verbs::tagged_project(row)?.to_owned(), record::s(row, "id").to_owned()))).collect())
    }

    pub fn open_work_of(
        &self,
        seats: &std::collections::BTreeSet<String>,
        now: f64,
    ) -> Result<std::collections::BTreeMap<String, usize>, String> {
        let mut out: std::collections::BTreeMap<String, usize> = seats.iter().map(|seat| (seat.clone(), 0)).collect();
        if out.is_empty() {
            return Ok(out);
        }
        let view = self.task_rows(&settings::Settings::load(&self.root)?)?;
        let rules = resident::offer::Rules::of_root(&self.root);
        // `owned_by` matches the owner case-insensitively; the wanted set is keyed the same way.
        let wanted: std::collections::BTreeMap<String, String> =
            seats.iter().map(|seat| (seat.to_ascii_lowercase(), seat.clone())).collect();
        for row in view.values() {
            if record::closed(row) {
                continue;
            }
            let owner = record::owner_of(row).to_ascii_lowercase();
            let Some(seat) = wanted.get(owner.as_str()) else { continue };
            if matches!(rules.standing(row, now), resident::offer::Standing::Ready | resident::offer::Standing::InWork) {
                if let Some(n) = out.get_mut(seat) {
                    *n += 1;
                }
            }
        }
        Ok(out)
    }

    /// The open rows `keep` passes in the merged view ([`Self::task_rows`]), oldest first, for a hook, which never waits on
    /// a held lock or a cold fold ([`Self::task_union_nonblocking`]). While that has nothing to answer yet, an error.
    pub fn open_rows_nonblocking(self: &Arc<Self>, keep: impl Fn(&Map<String, Value>) -> bool) -> Result<Vec<Value>, String> {
        Ok(open_in(&self.view_nonblocking()?.0, keep))
    }

    /// One row of the merged view by its id or an alias of it, for a hook, as [`Self::open_rows_nonblocking`] reads it.
    pub fn row_nonblocking(self: &Arc<Self>, id: &str) -> Result<Option<Arc<record::Row>>, String> {
        let (view, rows) = self.view_nonblocking()?;
        let key = rows.resolve(id);
        let Some(found) = view.get(id).or_else(|| view.get(key)) else { return Ok(None); };
        if rows.rows.get(key).is_some_and(|r| Arc::ptr_eq(r, found)) && rows.cold_loc(key).is_some() {
            if let Some(full) = rows.full(key)? {
                return Ok(Some(Arc::new(full)));
            }
        }
        Ok(Some(Arc::clone(found)))
    }

    fn view_nonblocking(self: &Arc<Self>) -> Result<TaskUnion, String> {
        self.task_union_nonblocking(&settings::Settings::load(&self.root)?)?.ok_or_else(|| "the routed task union is not folded yet".into())
    }

    /// Whether the native ledger held lines that did not decode at its last read, so no row of it proves its answer. A
    /// record another reader holds just now is not asked (a hook waits on no lock).
    pub fn has_unread_lines(&self) -> bool {
        self.folds.record.try_lock().is_ok_and(|held| held.as_ref().is_some_and(|r| r.unread() != 0))
    }

    /// Native-only open rows for a hook fallback when the routed union is unavailable or contended, without ever
    /// blocking on a held record lock or synchronously folding a cold ledger at or above `COLD_WARM_THRESHOLD_BYTES`.
    /// native-only: the door NativeOnly opens
    pub fn native_open_rows_nonblocking(&self, _why: NativeOnly) -> Result<Option<Vec<Value>>, String> {
        use std::sync::TryLockError;
        let st = settings::Settings::load(&self.root)?;
        let mut held = match self.folds.record.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(None),
        };
        let record = match held.as_mut() {
            Some(record) => {
                record.reread(st);
                record
            }
            None => {
                let big = std::fs::symlink_metadata(self.root.join(&st.ledger_file))
                    .is_ok_and(|m| m.len() >= COLD_WARM_THRESHOLD_BYTES);
                if big {
                    return Ok(None);
                }
                held.insert(record::Record::open(&self.root, st)?)
            }
        };
        record.refresh()?;
        Ok(Some(
            record
                .items_where(&|row: &record::Row| !record::closed(row))
                .into_iter()
                .map(|row| Value::Object(row.clone()))
                .collect(),
        ))
    }

    /// The native records `keep` passes, for the reader `why` names: the routed rows are not in this answer.
    /// native-only: the door NativeOnly opens
    pub fn native_rows_where(&self, _why: NativeOnly, keep: impl Fn(&Map<String, Value>) -> bool) -> Result<Vec<Value>, String> {
        self.with_record(|r| {
            r.refresh()?;
            let matched = r.items_where(keep);
            Ok(matched.into_iter().map(|row| Value::Object(row.clone())).collect())
        })
    }

    /// The rows `keep` passes, in `rows`' order, caught up to the ledgers: only those are copied out from under the
    /// record's lock. UNKNOWN when a record does not read. A reader bound across a duty seam hands its filter as a [Keep].
    pub fn rows_where(&self, keep: impl Fn(&Map<String, Value>) -> bool) -> Result<Vec<Value>, String> {
        self.select(|pick| pick(&keep))
    }

    /// `f` over one snapshot of both records, caught up to their ledgers once and held under the record's lock: each [Pick]
    /// it makes copies out the rows its [Keep] passes, all from that same instant: the native rows that speak for their
    /// id, then the routed ones, less any continued as another row. A routed row says `status` where a native one says
    /// `state` ([`record::closed`] and [`record::status_word`] read either), and its project is named as it is called
    /// today. UNKNOWN when either record does not read.
    /// native-only: the door every reader gets, with `legacy::routed` beside it
    pub fn select<T>(&self, f: impl FnOnce(&Pick<'_>) -> T) -> Result<T, String> {
        let today = custodyserve::Today::of(&self.root);
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            let r: &record::Record = r;
            let routed: std::collections::BTreeMap<&str, &record::Row> = legacy::routed(&union, r).filter(|(_, row)| !legacy::continued(row)).collect();
            Ok(f(&|keep: &Keep<'_>| {
                let native = r.items_where(|row| {
                    let id = record::s(row, "id");
                    let superseded = routed.contains_key(union.resolve(id))
                        && legacy::pick(Some(row), union.get(id)) == legacy::Home::Legacy;
                    !superseded && keep(row)
                });
                let routed = routed.values().copied().filter(|row| keep(row));
                native.into_iter().chain(routed).map(|row| {
                    let mut row = row.clone();
                    today.row(&mut row);
                    Value::Object(row)
                }).collect()
            }))
        })
    }

    /// What is left of each project's work for the pass that lays agents to rest (`fleetd_seats::nothingleft`): the one count
    /// ([`health::read_left`]), which is kept for `fab task health` too. `global` holds what the judge reads.
    pub fn left(&self, now: f64, global: &Path) -> Result<fleetd_seats::nothingleft::Left, String> {
        let reading = health::read_left(self, global, now)?;
        let got = reading.remains()?;
        let newest = |project: &str| got.newest.get(project).map(|row| (record::s(row, "id").to_owned(), record::s(row, "title").to_owned(), record::owner_of(row).to_owned()));
        let projects = got.projects.iter().map(|(name, l)| {
            let kinds = fleetd_seats::nothingleft::Kinds {
                substance: l.substance(), person: l.person > 0, event: l.event > 0, upkeep: l.upkeep > 0, paused: l.paused > 0, newest: newest(name),
            };
            (name.clone(), kinds)
        }).collect();
        Ok(fleetd_seats::nothingleft::Left { projects, busy: got.busy.clone() })
    }

    pub fn health_snapshot(&self) -> Result<health::Snapshot, String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            Ok(health::snapshot_record(r, &union, clock::now()))
        })
    }

    pub fn makers(&self, ids: &[String]) -> Result<std::collections::BTreeMap<String, String>, String> {
        self.with_record(|r| {
            r.refresh()?;
            let mut out = std::collections::BTreeMap::new();
            for id in ids {
                if let Some(m) = r.maker(id) {
                    out.insert(id.clone(), m.to_owned());
                }
            }
            Ok(out)
        })
    }

    pub fn full_rows(&self, ids: &[String]) -> Result<std::collections::BTreeMap<String, Value>, String> {
        if ids.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut out = std::collections::BTreeMap::new();
        let mut missing: Vec<&str> = Vec::new();
        self.with_record(|r| {
            r.refresh()?;
            let full = r.full_batch(&id_refs)?;
            for (&id, row) in id_refs.iter().zip(full) {
                match row {
                    Some(row) => {
                        out.insert(id.to_owned(), Value::Object(row));
                    }
                    None => missing.push(id),
                }
            }
            Ok(())
        })?;
        if !missing.is_empty() {
            if let Ok(st) = settings::Settings::load(&self.root) {
                if let Ok(union) = self.union_rows(&st) {
                    if let Ok(routed) = union.full_batch(&missing) {
                        for (&id, row) in missing.iter().zip(routed) {
                            if let Some(row) = row {
                                out.insert(id.to_owned(), Value::Object(row));
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// The row that speaks for `id` in either record, as the merged view words it (`union::task_row`).
    pub fn row(&self, id: &str) -> Result<Option<record::Row>, String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            let (native, routed) = held_rows(r, &union, id);
            Ok(match legacy::pick(native, routed) {
                legacy::Home::Legacy => union.full(id)?,
                _ => match native {
                    Some(n) => r.full(record::s(n, "id"))?,
                    None => None,
                },
            }
            .map(|row| if record::s(&row, "state").is_empty() { row } else { union::task_row(&row) }))
        })
    }

    /// Like [`Self::row`], and fails when the native ledger holds undecodable lines (`unread > 0`) so a corrupt tail
    /// never reads as an older open revision or an absent row. Reuses Duty 8's resident fold and routed union.
    pub fn row_strict(&self, id: &str) -> Result<Option<record::Row>, String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            if r.unread() != 0 {
                return Err(format!("{} holds {} lines that do not decode", r.path().display(), r.unread()));
            }
            let (native, routed) = held_rows(r, &union, id);
            Ok(match legacy::pick(native, routed) {
                legacy::Home::Legacy => union.full(id)?,
                _ => match native {
                    Some(n) => r.full(record::s(n, "id"))?,
                    None => None,
                },
            }
            .map(|row| if record::s(&row, "state").is_empty() { row } else { union::task_row(&row) }))
        })
    }

    /// One row's state word ([`record::state_word`]), copying nothing else: None when neither record has that id.
    pub fn state_of(&self, id: &str) -> Result<Option<String>, String> {
        Ok(self.with_row(id, |row| record::state_word(row).map(str::to_owned))?.flatten())
    }

    /// One row's native `intent` from the resident `Record` fold (never routed rows, never a cold `Record::open`),
    /// failing closed when the native ledger file is absent or holds unread lines (`never_ship::row_in` contract).
    /// Returns `(ledger_path, Some(intent))` when the row exists in the native record, or `(ledger_path, None)` when absent.
    /// native-only: never-ship row intent check: only a native row states intent; reuses Duty 8's resident Record fold instead of cold Record::open
    pub fn native_row_intent(&self, id: &str) -> Result<(PathBuf, Option<Option<String>>), String> {
        let st = settings::Settings::load(&self.root)?;
        let path = self.root.join(&st.ledger_file);
        if !path.is_file() {
            return Err(format!("no task record at {}", path.display()));
        }
        self.with_record(|record| {
            record.refresh()?;
            if record.unread() != 0 {
                return Err(format!("{} holds {} lines that do not decode", path.display(), record.unread()));
            }
            let found = record.get(id).map(|r| r.get("intent").and_then(Value::as_str).map(str::to_owned));
            Ok((path, found))
        })
    }

    /// Whether `id` was written by a writer other than `clock` from `since` to `until`, caught up to the ledgers: None when
    /// neither record has that id. The native record answers off its indexed history (never a ledger scan); a routed row that
    /// speaks for the id, off the writers it names ([`legacy::writes`]). Err is UNKNOWN: an evicted or unread history, or a
    /// routed row written since by a write that names nobody.
    pub fn acted_between(&self, id: &str, clock: &str, since: f64, until: f64) -> Result<Option<bool>, String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        let other = |by: &str| !by.is_empty() && by != clock;
        self.with_record(|r| {
            r.refresh()?;
            let (native, routed) = held_rows(r, &union, id);
            let routed_full = if legacy::pick(native, routed) == legacy::Home::Legacy {
                union.full(id)?
            } else {
                None
            };
            let routed = routed_full.as_ref();
            if native.or(routed).is_none() { return Ok(None); }
            let writes = routed.map(legacy::writes).unwrap_or_default();
            if writes.iter().any(|(by, at)| other(by) && (since..=until).contains(at)) { return Ok(Some(true)); }
            if let Some(native) = native {
                let rows = r.history_between(record::s(native, "id"), since, until)?;
                if rows.iter().any(|row| other(record::s(row, "by"))) { return Ok(Some(true)); }
            }
            match routed.and_then(legacy::last_write) {
                Some(last) if last >= since && !writes.iter().any(|(_, at)| *at == last) =>
                    Err(format!("{id}: its routed row was last written by a write that names no writer")),
                _ => Ok(Some(false)),
            }
        })
    }

    fn with_row<T>(&self, id: &str, f: impl FnOnce(&record::Row) -> T) -> Result<Option<T>, String> {
        let union = self.union_rows(&settings::Settings::load(&self.root)?)?;
        self.with_record(|r| {
            r.refresh()?;
            let (native, routed) = held_rows(r, &union, id);
            Ok(match legacy::pick(native, routed) {
                legacy::Home::Legacy => routed,
                _ => native,
            }.map(f))
        })
    }

    #[track_caller]
    pub(crate) fn with_record<T>(
        &self,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let settings = settings::Settings::load(&self.root)?;
        self.folds.with_record(&self.root, settings, f)
    }

    pub(crate) fn with_record_write<T>(
        &self,
        by: &str,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let settings = settings::Settings::load(&self.root)?;
        self.folds.with_record_write(&self.root, settings, by, f)
    }

    /// [`Tasks::with_record`] that NAMES `by` as the hold while it works, keeping the read's own wait (`settings.follow_read_lock_wait_ms`).
    pub(crate) fn with_record_named<T>(
        &self,
        by: &str,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let settings = settings::Settings::load(&self.root)?;
        self.folds.with_record_named(&self.root, settings, by, f)
    }

    pub fn union_rows(&self, st: &settings::Settings) -> Result<std::sync::Arc<union::Rows>, String> {
        self.folds.union_rows(&self.root, st, true)
    }

    /// A legacy row amended in the ledger it lives in (crate::legacy), through the resident's union reader under that ledger's
    /// own lock (`union::Union::amend`). The union's lock is held across it; the record's is never taken.
    pub(crate) fn legacy_amend(
        &self,
        st: &settings::Settings,
        ledger: &Path,
        id: &str,
        change: impl FnOnce(&ledger::Row) -> Result<Option<ledger::Row>, String>,
    ) -> Result<bool, String> {
        let paths = union::Paths::of(st)?;
        let archive = archive::Archive::of(st);
        let fitted = |prev: &ledger::Row| match change(prev)? {
            Some(mut row) => archive.fit(&mut row).map(|_| Some(row)),
            None => Ok(None),
        };
        self.folds.union.lock().unwrap_or_else(|e| e.into_inner()).amend(&paths, st.ledger, ledger, id, fitted)
    }

    /// Single-lock read of both the merged task view and the routed union rows (one union lock, one record refresh,
    /// reusing `st` instead of re-reading settings.json), updating the lock-free snapshot kept for hook callers.
    pub fn task_union(&self, st: &settings::Settings) -> Result<TaskUnion, String> {
        self.folds.task_union(&self.root, st, true)
    }

    /// Hook-safe read of `(view, rows)` that never stalls a hook on a contended union/record lock or a cold multi-MiB
    /// ledger fold: returns the last published snapshot while contended, or kicks off one background warmer and
    /// returns `Ok(None)` when the cold ledger exceeds 4 MiB and has not yet folded.
    /// native-only: the merged view
    pub fn task_union_nonblocking(
        self: &std::sync::Arc<Self>,
        st: &settings::Settings,
    ) -> Result<Option<TaskUnion>, String> {
        use std::sync::TryLockError;
        let paths = union::Paths::of(st)?;
        let mut reader = match self.folds.union.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Ok(self.folds.last_union.lock().unwrap_or_else(|e| e.into_inner()).clone());
            }
        };
        let mut held = match self.folds.record.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                drop(reader);
                return Ok(self.folds.last_union.lock().unwrap_or_else(|e| e.into_inner()).clone());
            }
        };
        if held.is_none() {
            let big = match std::fs::symlink_metadata(self.root.join(&st.ledger_file)) {
                Ok(m) => m.len() >= COLD_WARM_THRESHOLD_BYTES,
                Err(_) => false,
            };
            if big {
                drop(held);
                drop(reader);
                self.warm_start();
                return Ok(None);
            }
        }
        let rows = reader.read_kept(&self.root, st, &paths, true)?;
        match held.as_mut() {
            Some(record) => record.reread(st.clone()),
            None => *held = Some(record::Record::open(&self.root, st.clone())?),
        }
        let record = held.as_mut().expect("opened above");
        record.refresh()?;
        let view = reader.current_with_native(&rows, record);
        *self.folds.last_union.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::sync::Arc::clone(&view), std::sync::Arc::clone(&rows)));
        Ok(Some((view, rows)))
    }

    pub fn task_rows(&self, st: &settings::Settings) -> Result<std::sync::Arc<union::View>, String> {
        self.task_union(st).map(|(view, _)| view)
    }

    pub fn same_shape_line(&self, row: &Map<String, Value>, limit: usize) -> Option<String> {
        match shape_word(row) {
            ShapeWord::Said(line) => return Some(line),
            ShapeWord::Nothing => return None,
            ShapeWord::Search => {}
        }
        let st = settings::Settings::load(&self.root).ok()?;
        let view = self.task_rows(&st).ok()?;
        brief::same_shape_line(
            row,
            view.values().filter(|r| !record::closed(r)).map(std::sync::Arc::as_ref),
            limit,
        )
    }

    /// Hook-safe non-blocking variant of [`Self::same_shape_line`]: never waits on a held fold lock
    /// or cold native ledger; reads the merged view (native + routed) when available, else silent.
    pub fn same_shape_line_nonblocking(self: &Arc<Self>, row: &Map<String, Value>, limit: usize) -> Option<String> {
        match shape_word(row) {
            ShapeWord::Said(line) => return Some(line),
            ShapeWord::Nothing => return None,
            ShapeWord::Search => {}
        }
        let (view, _) = self.view_nonblocking().ok()?;
        brief::same_shape_line(
            row,
            view.values().filter(|r| !record::closed(r)).map(std::sync::Arc::as_ref),
            limit,
        )
    }
}

enum ShapeWord {
    Said(String),
    Nothing,
    Search,
}

fn shape_word(row: &Map<String, Value>) -> ShapeWord {
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("task");
    if !kind.is_empty() && kind != "task" {
        return ShapeWord::Nothing;
    }
    if let Some(ids) = brief::stored_same_shape(row) {
        return ShapeWord::Said(format!("same shape: {ids}"));
    }
    if brief::inspect(row).has_same_shape {
        return ShapeWord::Nothing;
    }
    ShapeWord::Search
}

/// Cold native ledgers at or above this byte size defer to the background warmer instead of folding on a hook thread.
const COLD_WARM_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

/// `id`'s native row, by the id it resolves to and then its own, and its routed one.
fn held_rows<'a>(r: &'a record::Record, union: &'a union::Rows, id: &str) -> (Option<&'a record::Row>, Option<&'a record::Row>) {
    let resolved = union.resolve(id);
    (r.get(resolved).or_else(|| (resolved != id).then(|| r.get(id)).flatten()), union.get(id))
}

/// The open rows `keep` passes in the merged view, oldest first.
fn open_in(view: &union::View, keep: impl Fn(&record::Row) -> bool) -> Vec<Value> {
    let mut rows: Vec<_> = view.values().filter(|row| !record::closed(row) && keep(row)).collect();
    let created = |row: &record::Row| row.get("created").and_then(Value::as_f64).unwrap_or(0.0);
    rows.sort_by(|a, b| created(a).total_cmp(&created(b)));
    rows.into_iter().map(|row| Value::Object((**row).clone())).collect()
}

fn owned_by(row: &record::Row, seat: &str) -> bool {
    let seat = seat.trim();
    !seat.is_empty() && record::owner_of(row).trim().eq_ignore_ascii_case(seat)
}

/// Duty 11's map index reads the same routed union this fold publishes (`union_rows`): each current
/// id's whole row, as `fleetd_store::map_index::MapTasks` asks for it. fleetd-store cannot depend on
/// this crate (this crate depends on it), so the snapshot seam lives on this side.
impl fleetd_store::map_index::MapTasks for Tasks {
    fn map_union_snapshot(
        &self,
    ) -> Result<Option<Arc<fleetd_store::map_index::TaskUnion>>, String> {
        let st = settings::Settings::load(&self.root)?;
        let rows = self.union_rows(&st)?;
        let mut out = Vec::with_capacity(rows.rows.len());
        for (rid, row) in rows.rows.iter() {
            out.push(fleetd_store::map_index::MapTaskRow {
                rid: rid.clone(),
                whole: Arc::clone(row),
                cold: rows.cold_loc(rid),
            });
        }
        Ok(Some(Arc::new(fleetd_store::map_index::TaskUnion::new(out))))
    }
}

/// The proved caller, as the front's identities name it.
pub struct Caller<'a> {
    pub principal_id: &'a str,
    /// The seat name the key is enrolled under; None when the key names none (a write then refuses: author UNKNOWN).
    pub name: Option<&'a str>,
    pub project_id: Option<&'a str>,
    /// The session the key is enrolled under, which a lease records beside its holder.
    pub session_id: Option<&'a str>,
}

impl<'a> Caller<'a> {
    /// The caller a call's identity row names.
    pub fn of(call: &'a Call<'a>) -> Caller<'a> {
        Caller {
            principal_id: call.caller_text("principal_id").unwrap_or_default(),
            name: call.caller_text("name"),
            project_id: call.caller_text("project_id"),
            session_id: call.session_id(),
        }
    }
}

impl Tasks {
    /// The machine write door for a duty that verified by execution — the land meter's trunk-cite observations
    /// (`trunk: commit <sha> reached <remote>/<branch>`) and its band readings — entering the same write path as
    /// `fab task observed` with the machine door, so the record is stamped `measured` (verbs::Door). This is NOT
    /// an op: no wire caller can reach it, the rank is never a field of any request, and the door restamps it on
    /// every write. `caller` is the machine identity row the caller proved (the front's administrator key's), as
    /// the op path carries it; `cwd` is the checkout the commit-citation door asks first. Ok is the write's stdout.
    #[allow(clippy::too_many_arguments)]
    pub fn machine_observed(
        &self,
        id: &str,
        evidence: &str,
        close: bool,
        repo: Option<&std::path::Path>,
        caller: &Value,
        roster: &dyn fleetd_infra::duty::Roster,
        cwd: Option<&str>,
    ) -> Result<String, String> {
        let text_of = |key: &str| caller.get(key).and_then(Value::as_str);
        let proved = Caller {
            principal_id: text_of("principal_id").unwrap_or_default(),
            name: text_of("name"),
            project_id: text_of("project_id"),
            session_id: text_of("session_id"),
        };
        let repo = repo.map(|p| p.to_string_lossy().into_owned());
        match verbs::machine_observed(self, id, evidence, close, repo.as_deref(), &proved, Some(caller), roster, cwd) {
            Ok(say) if say.code == 0 => Ok(say.stdout()),
            Ok(say) => {
                let err = say.stderr();
                let out = say.stdout();
                Err(if err.trim().is_empty() { out } else { err }.trim().lines().last().unwrap_or("native task refused").chars().take(300).collect())
            }
            Err(verbs::TaskError::Refused(r)) => Err(format!("{}{}", r.reason, r.detail.map(|d| format!(" ({d})")).unwrap_or_default())),
            Err(verbs::TaskError::Unavailable(why)) => Err(format!("the native task record could not be read safely ({why})")),
        }
    }

    pub fn free_after(&self, id: &str, rev: u64, now: f64, because: Option<&str>) -> Result<bool, String> {
        self.free_after_at(id, rev, now, clock::now(), because)
    }

    /// [`free_after`], with the instant the row was filed given: the hours it was given run from the freeing, not from
    /// the filing, because the wait is not its work. The span keeps its length and moves to start at `now`; a row with
    /// no date, or with no filing stamp to read the span from, keeps the date it has. The date typed by hand beside
    /// `--after` stays the backstop it is — only the instant it is counted from moves.
    pub fn free_after_at(&self, id: &str, rev: u64, now: f64, filed: f64, because: Option<&str>) -> Result<bool, String> {
        self.with_record_write("fleetd", |r| {
            r.locked(|r| {
                let Some(current) = r.get(id).cloned() else { return Err("it is not a row of the native record".to_owned()) };
                if record::closed(&current) || current.get("rev").and_then(Value::as_u64) != Some(rev) {
                    return Ok(false);
                }
                let text = current.get("waits_for").and_then(Value::as_str).filter(|w| !w.is_empty());
                if let Some(text) = text.filter(|_| fleetd_bones::row_block::after_wait(&current).is_none()) {
                    let note = format!("free: the wait is over, all it named has ended: {text}");
                    let mut row = current.clone();
                    row.remove("waits_for");
                    if row.get("clock_move").and_then(|m| m.get("waits_for")).and_then(Value::as_str) == Some(text) {
                        row.remove("clock_move");
                    }
                    verbs::stamp(&mut row, "update", "fleetd", Value::from(note), now);
                    row.insert("rev".into(), Value::from(rev + 1));
                    return r.publish(row, record::Expect::Row(&current)).map(|_| true);
                }
                if current.get("after_freed").is_some_and(|v| !v.is_null()) {
                    return Ok(false);
                }
                let items = resident::after::items_of(&current);
                let note = because.map_or_else(
                    || format!("free: {} ended", items.join(", ")),
                    |why| format!("free: {why}"),
                );
                let mut row = current.clone();
                if let Some(why) = because {
                    resident::after::drop_taken_out_live(&mut row, &items, why);
                }
                row.insert("after_freed".into(), Value::from(now));
                if fleetd_bones::row_block::after_wait(&current).is_some() {
                    if let Some(due) = current.get("due").and_then(Value::as_f64).filter(|d| d.is_finite()) {
                        if filed.is_finite() {
                            row.insert("due".into(), Value::from(now + (due - filed).max(0.0)));
                        }
                    }
                }
                if because.is_none() && resident::after::his_word(&current).is_some() {
                    row.insert("state".into(), Value::from("done"));
                    row.insert("closed".into(), serde_json::json!({"why": note, "by": "fleetd", "at": now}));
                }
                verbs::stamp(&mut row, "update", "fleetd", Value::from(note), now);
                row.insert("rev".into(), Value::from(rev + 1));
                r.publish(row, record::Expect::Row(&current)).map(|_| true)
            })
        })
    }

    /// The one comment that ends a row's `BLOCKED:` (`resident::blockend`), by `fleetd`; false where the row moved since it was
    /// read at `rev`, which the next look reads again.
    pub fn end_block(&self, id: &str, rev: u64, text: &str, now: f64) -> Result<bool, String> {
        self.with_record_write("fleetd", |r| {
            r.locked(|r| {
                let Some(current) = r.full(id)? else { return Ok(false) };
                if record::closed(&current) || current.get("rev").and_then(Value::as_u64) != Some(rev) {
                    return Ok(false);
                }
                let mut row = current.clone();
                let comments = row.entry("comments").or_insert_with(|| serde_json::json!([]));
                comments.as_array_mut().ok_or_else(|| format!("{id}: malformed comments"))?
                    .push(serde_json::json!({"by": "fleetd", "text": text, "at": now}));
                verbs::stamp(&mut row, "comment", "fleetd", Value::from(text), now);
                row.insert("rev".into(), Value::from(rev + 1));
                r.publish(row, record::Expect::Row(&current)).map(|_| true)
            })
        })
    }

    pub fn begun_after(&self, id: &str, now: f64) -> Result<(), String> {
        self.with_record_write("fleetd", |r| {
            r.locked(|r| {
                let Some(current) = r.get(id).cloned() else { return Ok(()) };
                let mut row = current.clone();
                if !resident::after::begin(&mut row, now) {
                    return Ok(());
                }
                verbs::stamp(&mut row, "update", "fleetd", Value::from("begun after it was freed"), now);
                row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
                r.publish(row, record::Expect::Row(&current)).map(|_| ())
            })
        })
    }

    /// One `cli.run` verb the words router handed here: `fleet note ...` or `fleet q <book> ...`. The settings are read at
    /// every call; settings that do not read refuse, naming why, and nothing runs.
    fn words(&self, words: &[String], caller: &Caller) -> Result<Value, Refusal> {
        let st = settings::Settings::load(&self.root).map_err(|why| {
            Refusal::with(
                "tasks_unavailable",
                format!(
                    "duty 8's settings could not be read safely ({})",
                    text::cut(&why, 300)
                ),
            )
        })?;
        if let Some((verb, args)) = custodyserve::split(words) {
            return self.custody_words(&st, verb, args, caller);
        }
        let answer = match words {
            [verb, rest @ ..] if verb == "lanes" => {
                return Ok(lanes::command(self, &st, rest, caller.name).to_value())
            }
            [verb, rest @ ..] if verb == "note" => {
                return Ok(notes::command(&self.root, &st, rest, caller.name).to_value())
            }
            [verb, ..] if verb == "stale" => stale::command(self, &st, words),
            [q, lanes, rest @ ..] if q == "q" && lanes == "lanes" => {
                return Ok(laneboard::command(self, &st, rest, caller.name).to_value())
            }
            [task, mirror, rest @ ..] if task == "task" && mirror == "mirror" => taskmirror::command(self, &st, rest),
            [q, book, rest @ ..] if q == "q" && books::BOOKS.contains(&book.as_str()) => {
                books::q(self, &st, book, rest)
            }
            _ => CliAnswer::refuse(
                2,
                format!("fleet {}: not a verb of duty 8", words.join(" ")),
            ),
        };
        Ok(answer.to_value())
    }

    /// One custody verb (`run-next`, `queue-pull`, `park-handoff`, `advisor`): the actuator bound over this duty's
    /// estate, made at the first call and kept (its store lock is the custody store's own).
    fn custody_words(
        &self,
        st: &settings::Settings,
        verb: &str,
        args: &[String],
        caller: &Caller,
    ) -> Result<Value, Refusal> {
        let domain = self
            .custody_domain
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(domain) = domain else {
            return Ok(CliAnswer::refuse(
                1,
                "duty 8 custody: the seat domain is not bound".to_owned(),
            )
            .to_value());
        };
        let mut held = self.custody.lock().unwrap_or_else(|e| e.into_inner());
        let custody = held.get_or_insert_with(|| custodyserve::Custody::over(&self.root, &domain, st, std::sync::Arc::clone(&self.folds)));
        Ok(custodyserve::dispatch(custody, verb, args, caller.name).to_value())
    }
}

impl Duty for Tasks {

    fn number(&self) -> u8 {
        8
    }

    /// The console's Work page reads this duty's own record (fleetd-front server.rs `console_tasks`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn ops(&self) -> &[&'static str] {
        SERVED_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        VERBS
    }

    /// `cli.run` writes by its words (`words_write`), `owner.run` by its verb and first word ([`owner::writes`]); every other
    /// op's writes are the route table's `mutating`.
    fn writes(&self, op: &str) -> Option<Writes> {
        match op {
            WORDS_OP => Some(words_write as Writes),
            "owner.run" => Some(owner::writes as Writes),
            _ => None,
        }
    }

    fn caller_env(&self, request: &serde_json::Map<String, Value>) -> &'static [&'static str] {
        match request.get("op").and_then(Value::as_str) {
            Some("work.peek") => &[fleetd_seats::host::METAHARNESS_ENV],
            Some("task.add" | "task.comment" | "task.update" | "task.list") => &[fleetd_chat::delivery::HELPER_AGENT_ENV],
            _ => &[],
        }
    }

    fn stop(&self) {
        let Ok(st) = settings::Settings::load(&self.root) else { return };
        let Ok(paths) = union::Paths::of(&st) else { return };
        self.folds.union.lock().unwrap_or_else(|e| e.into_inner()).save_at_stop(&self.root, &st, &paths);
        self.folds.keep_record(true);
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let (op, fields, roster) = (call.op, call.request, call.roster);
        let caller = &Caller::of(call);
        if op == WORDS_OP {
            return self.words(&call.words(), caller);
        }
        if !SERVED_OPS.contains(&op) {
            return Err(Refusal::with(
                "unsupported_operation",
                format!("{op} is not a duty 8 op"),
            ));
        }
        if op == "owner.run" {
            return owner::run(self, caller, call);
        }
        if op == "pause.cmd" {
            return pause::command(self, call);
        }
        let args = match fields.get("args") {
            None => Vec::new(),
            Some(Value::Array(words)) => words
                .iter()
                .map(|w| w.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| Refusal::with("invalid_request", "args must be a list of words"))?,
            Some(_) => {
                return Err(Refusal::with(
                    "invalid_request",
                    "args must be a list of words",
                ))
            }
        };
        let answer = |say: verbs::Say| json!({"stdout": say.stdout(), "stderr": say.stderr(), "exit": say.code});
        if let Some(verb) = op.strip_prefix("work.") {
            let cwd = fields
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|c| c.starts_with('/') && !c.contains('\0'))
                .ok_or_else(|| {
                    Refusal::with(
                        "invalid_request",
                        format!("{op} needs string args and an absolute cwd"),
                    )
                })?;
            if verb == "list" {
                let st = settings::Settings::load(&self.root).map_err(|why| {
                    Refusal::with(
                        "work_source_unavailable",
                        format!("the lane board's settings could not be read safely ({})", text::cut(&why, 300)),
                    )
                })?;
                // The walk runs on its own thread; this read waits for it until the time left before the front's
                // deadline (any per-op override included), less the reply's margin (crate::boardgate).
                let env = board::Env::new(&self.root, &self.folds);
                let said = self.board.list(&env, &st, &args, cwd, caller.name, call.left());
                return Ok(json!({"stdout": said.stdout, "stderr": said.stderr, "exit": said.code}));
            }
            let state_root = self.custody_domain().map_or_else(|| self.root.clone(), |domain| domain.state_root);
            let word = if verb == "peek" {
                fields.get("env").and_then(|env| env.get(fleetd_seats::host::METAHARNESS_ENV)).and_then(Value::as_str).unwrap_or_default().to_owned()
            } else {
                std::env::var(fleetd_seats::host::METAHARNESS_ENV).unwrap_or_default()
            };
            let panes = || fleetd_seats::duty::pane_census(&self.root, &state_root, &word);
            if verb == "peek" {
                let st = settings::Settings::load(&self.root).map_err(|why| Refusal::with("work_source_unavailable", format!("the custody settings could not be read safely ({})", text::cut(&why, 300))))?;
                return Ok(answer(peek::run(&st, &self.root, &args, cwd, &panes)));
            }
            let pid = fields.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
            return work::work(self, verb, &args, cwd, caller, pid, &panes)
                .map(answer)
                .map_err(|why| {
                    Refusal::with(
                        "work_source_unavailable",
                        format!(
                            "the custody settings could not be read safely ({})",
                            text::cut(&why, 300)
                        ),
                    )
                });
        }
        let verb = op.strip_prefix("task.").unwrap_or(op);
        if !matches!(fields.get("cwd"), None | Some(Value::String(_)))
            || !matches!(fields.get("whole"), None | Some(Value::Bool(_)))
        {
            return Err(Refusal::with(
                "invalid_request",
                "cwd is a path and whole a switch",
            ));
        }
        let cwd = fields.get("cwd").and_then(Value::as_str);
        if verb == "reopen" {
            return reopen::reopen(self, &args, caller, cwd)
                .map(answer)
                .map_err(|why| unavailable_refusal(&why));
        }
        // A comment keeps its helper's mark; a helper's `list --moved` moves no last look of its parent's.
        let helper = matches!(verb, "add" | "comment" | "update" | "list")
            .then(|| {
                fields
                    .get("env")
                    .and_then(|e| e.get(fleetd_chat::delivery::HELPER_AGENT_ENV))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| fleetd_chat::delivery::valid_helper_id(s))
            })
            .flatten();
        match verbs::task_call(self, verb, &args, caller, call.caller, roster, cwd, helper) {
            Ok(say) => Ok(answer(say)),
            Err(verbs::TaskError::Refused(refusal)) => Err(refusal),
            Err(verbs::TaskError::Unavailable(why)) => Err(unavailable_refusal(&why)),
        }
    }
}

#[cfg(test)]
mod task_union_nonblocking_tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g5-tasks-nb-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_busy_work_list_leaves_time_to_answer_at_the_routes_shorter_deadline() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let dir = tmp_root("board-route-deadline");
        // The read waits 400 ms and leaves the rest: a margin no busy box spends, where the shipped 100 ms was.
        std::fs::write(dir.join("settings.json"), json!({"work.board_reply_margin_ms": 119_600}).to_string()).unwrap();
        // A board is of a checkout: outside one the answer needs no walk and no wait.
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&dir).status().unwrap().success());
        let tasks = Tasks::open(&dir);
        let held = tasks.board.hold("a test holding the board");
        let request = json!({"cwd": dir});
        let deadline = Instant::now() + Duration::from_secs(120);
        let answer = tasks.call(&Call {
            op: "work.list", request: request.as_object().unwrap(), caller: None, roster: &Nobody, deadline,
        }).unwrap();
        assert!(Instant::now() < deadline, "the duty missed its reply deadline: {answer}");
        assert_eq!(answer["exit"], 1);
        assert!(answer["stderr"].as_str().unwrap().contains("UNKNOWN, not absent"));
        drop(held);
        // The read was answered while its walk waited for the board: the walk goes on now, and saves its board under `dir`.
        tasks.board.walk_ended();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A holder that never lets the board's resident go: a read is answered inside its budget the last board walked for its question, marked STALE with its age and naming the holder and since when; who holds each room is what the custody book says now, so a grant is never told wrong; and once the holder lets go the walk the stale reads started lands, and the board is young again.
    #[test]
    fn a_holder_that_never_lets_go_is_named_and_the_last_good_board_is_served_stale_with_its_age() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let dir = tmp_root("board-holder-never-lets-go");
        let (root, repo) = (dir.join("state"), dir.join("proj"));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let board_kept = fleetd_infra::scoped_env::scope_path_env(&root, &[], &[("FLEETD_TEST_BOARD_KEPT_S", "0")]);
        std::fs::create_dir_all(&repo).unwrap();
        let room = dir.join("proj-wt").join("a");
        for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "one"], &["worktree", "add", "-q", "-b", "lane/a", room.to_str().unwrap()]] {
            let ok = std::process::Command::new("git").args(args).current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status().unwrap().success();
            assert!(ok, "git {args:?}");
        }
        let tasks = Tasks::open(&root);
        let list = |args: &[&str], patience: Duration| -> Value {
            let request = json!({"cwd": repo, "args": args});
            tasks.call(&Call { op: "work.list", request: request.as_object().unwrap(), caller: None, roster: &Nobody, deadline: Instant::now() + patience }).unwrap()
        };
        let (text, json_args) = (&[][..], &["--json"][..]);
        let good_text = list(text, Duration::from_secs(60));
        let good_json = list(json_args, Duration::from_secs(60));
        assert_eq!((&good_text["exit"], &good_json["exit"]), (&json!(0), &json!(0)), "{good_text} {good_json}");
        assert!(!good_text["stderr"].as_str().unwrap().contains("STALE"), "{good_text}");

        let held = tasks.board.hold("a walk that never ends");
        let stale_text = list(text, Duration::from_millis(400));
        let stale_json = list(json_args, Duration::from_millis(400));
        for (said, good) in [(&stale_text, &good_text), (&stale_json, &good_json)] {
            let stderr = said["stderr"].as_str().unwrap();
            assert_eq!(said["exit"], good["exit"], "{said}");
            assert!(stderr.contains("lane board STALE") && stderr.contains("s old)") && stderr.contains("as of "), "the board's age: {said}");
            assert!(stderr.contains("a walk that never ends, since "), "the holder and since when: {said}");
        }
        assert_eq!(stale_text["stdout"], good_text["stdout"], "the last good board, never another list");
        let mut doc: Value = serde_json::from_str(stale_json["stdout"].as_str().unwrap()).unwrap();
        let mark = doc.as_object_mut().unwrap().remove("stale").expect("a --json board carries its stale mark");
        assert!(mark["age_s"].is_u64() && mark["as_of"].is_string() && mark["held_by"].as_str().unwrap().starts_with("a walk that never ends"), "{mark}");
        assert_eq!(doc, serde_json::from_str::<Value>(good_json["stdout"].as_str().unwrap()).unwrap());

        // The custody book moved: every reader is told the holder the book names now.
        let st = settings::Settings::load(&root).unwrap();
        let book = root.join(&st.claims_file);
        let before = std::fs::read(&book).ok();
        std::fs::write(&book, br#"{"_fence": 1, "worktree:proj:a": {"holder": "seat-z", "session": null, "lease": "lease-z-fixture", "fence": 1, "exp_wall": 4102444800, "ts": "2026-01-01T00:00:00Z"}}"#).unwrap();
        let moved = [list(json_args, Duration::from_millis(400)), list(text, Duration::from_millis(400))];
        for said in &moved {
            let stdout = said["stdout"].as_str().unwrap();
            assert!(stdout.contains("seat-z") && !stdout.contains("lease-z-fixture"), "{said}");
            assert!(said["stderr"].as_str().unwrap().contains("lane board STALE"), "{said}");
        }
        match before {
            Some(bytes) => std::fs::write(&book, bytes).unwrap(),
            None => std::fs::remove_file(&book).unwrap(),
        }

        drop(held);
        // The stale reads each started (or joined) the one refill behind them; it runs to its end now that the
        // resident is let go, and keeps its board. With the shipped bound that board is young, so the next read is
        // answered as it is, unstaled.
        tasks.board.walk_ended();
        drop(board_kept);
        let fresh = list(text, Duration::from_secs(60));
        assert_eq!(fresh["exit"], 0, "{fresh}");
        assert!(!fresh["stderr"].as_str().unwrap().contains("STALE"), "the holder let go and the walk behind landed, so the board is young again: {fresh}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn task_union_nonblocking_never_stalls_on_contended_union_or_cold_large_ledger() {
        // Part A: Contended union returns last published snapshot immediately without blocking.
        let dir = tmp_root("contended");
        let fab = dir.join("fab");
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let st = settings::Settings::load(&dir).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));
        let (v0, _) = tasks.task_union(&st).unwrap();
        assert!(v0.is_empty());

        let t_bg = Arc::clone(&tasks);
        let (tx, rx) = std::sync::mpsc::channel();
        let (done, read) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = t_bg.folds.union.lock().unwrap();
            tx.send(()).unwrap();
            // Held until the read below has answered: a read that waits for this lock is past HANG when it gets it.
            let _ = read.recv_timeout(crate::testwait::HOLD);
        });
        rx.recv().unwrap();

        let t0 = Instant::now();
        let got = tasks.task_union_nonblocking(&st).unwrap();
        let waited = t0.elapsed();
        assert!(got.is_some(), "warm contended nonblocking read must return cached snapshot");
        assert!(
            waited < crate::testwait::HANG,
            "contended task_union_nonblocking waited {waited:?} for the lock"
        );
        done.send(()).unwrap();
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // Part B: Cold ledger >= 4 MiB kicks off background warm and returns Ok(None) immediately.
        let dir_big = tmp_root("cold-big");
        let fab_big = dir_big.join("fab");
        std::fs::create_dir_all(&fab_big).unwrap();
        std::fs::write(
            dir_big.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab_big.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let ledger_path = dir_big.join("follow.jsonl");
        {
            let mut f = std::fs::File::create(&ledger_path).unwrap();
            let pad = "x".repeat(4000);
            for i in 0..1100usize {
                writeln!(
                    f,
                    "{}",
                    json!({
                        "id": format!("task/{i}"),
                        "kind": "task",
                        "state": "open",
                        "ev": "add",
                        "at": 1_796_000_000.0,
                        "by": "seat-a",
                        "note": pad,
                    })
                )
                .unwrap();
            }
        }
        assert!(std::fs::metadata(&ledger_path).unwrap().len() >= 4 * 1024 * 1024);

        let st_big = settings::Settings::load(&dir_big).unwrap();
        let tasks_big = Arc::new(Tasks::open(&dir_big));
        let cold = tasks_big.task_union_nonblocking(&st_big).unwrap();
        // A read that folded the ledger itself would answer the fold, not None.
        assert!(cold.is_none(), "cold >=4MiB ledger must return Ok(None) while warming in background");
        // Wait for background warm to finish cleanly before deleting temp dir.
        let deadline = Instant::now() + Duration::from_secs(10);
        while tasks_big.folds.last_union.lock().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(tasks_big.folds.last_union.lock().unwrap().is_some(), "background warmer should populate last_union");
        let _ = std::fs::remove_dir_all(&dir_big);
    }

    #[test]
    fn a_resumed_union_respects_the_sweep_turn_when_saving() {
        use fleetd_infra::fs::LockGuard;
        let dir = tmp_root("union-save-turn");
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": dir.join("fab")}).to_string()).unwrap();
        let st = settings::Settings::load(&dir).unwrap();
        let paths = union::Paths::of(&st).unwrap();
        std::fs::create_dir_all(paths.ledger.parent().unwrap()).unwrap();
        {
            let mut writer = crate::ledger::Ledger::open(paths.ledger.clone(), st.ledger).unwrap();
            let _held = writer.lock().unwrap();
            writer.append(json!({"id":"task/1", "status":"open", "owner":"seat-a"}).as_object().unwrap()).unwrap();
        }
        let ckpt = union::checkpoint_path(&dir, &paths);
        let lock = ckpt.with_extension("lock");
        let mut cold = union::Union::default();
        assert_eq!(cold.read_kept(&dir, &st, &paths, true).unwrap().rows.len(), 1);
        assert!(ckpt.is_file(), "a cold save must reuse its own turn");
        let mut resumed = union::Union::default();
        let sweep = LockGuard::try_existing(&lock).unwrap();
        assert_eq!(resumed.read_kept(&dir, &st, &paths, false).unwrap().rows.len(), 1);
        assert!(matches!(resumed.save_checkpoint(&ckpt, &paths, st.ledger, 0), Ok(union::SaveOutcome::Unchanged)));
        // The sweeper removed the old fold but still holds its turn. No writer may replace it yet.
        std::fs::remove_file(&ckpt).unwrap();
        resumed.save_at_stop(&dir, &st, &paths);
        assert!(!ckpt.exists(), "shutdown published under the sweeper's lock");
        assert!(resumed.save_checkpoint(&ckpt, &paths, st.ledger, 0).is_err());
        assert!(!ckpt.exists() && sweep.names(&lock).unwrap());
        drop(sweep);
        resumed.save_at_stop(&dir, &st, &paths);
        assert_eq!(union::Union::default().load_checkpoint(&ckpt).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readers_of_a_new_version_read_the_routed_ledgers_whole_once() {
        let dir = tmp_root("union-once");
        let ledger = dir.join("fab/_global/tasks.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": dir.join("fab").to_string_lossy()}).to_string()).unwrap();
        let st = settings::Settings::load(&dir).unwrap();
        {
            let mut writer = crate::ledger::Ledger::open(ledger.clone(), st.ledger).unwrap();
            let _held = writer.lock().unwrap();
            for n in 0..64 {
                let row = json!({"id": "task/1", "status": "open", "owner": "seat-a", "title": format!("{n} {}", "x".repeat(32 << 10))});
                writer.append(row.as_object().unwrap()).unwrap();
            }
        }
        let size = std::fs::metadata(&ledger).unwrap().len();
        let digest = fleetd_infra::crypto::sha256_hex(union::Paths::of(&st).unwrap().ledger.to_string_lossy().as_bytes());
        let shared = dir.join(".state/folds").join(format!("task-union-{}.ckpt", &digest[..12]));
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let another_version = || fleetd_infra::checkpoint::save(&shared, "t", &[], b"[]").unwrap();
        another_version();

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io").unwrap().lines()
                .find_map(|l| l.strip_prefix("rchar: ")?.parse().ok()).unwrap()
        };
        let start = std::sync::Barrier::new(6);
        let read: u64 = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..6).map(|_| scope.spawn(|| {
                start.wait();
                let before = rchar();
                assert_eq!(Tasks::open(&dir).union_rows(&st).unwrap().rows.len(), 1);
                rchar() - before
            })).collect();
            readers.into_iter().map(|r| r.join().unwrap()).sum()
        });
        eprintln!("MEASURED union-once: 6 readers read {read} B of a {size} B ledger");
        assert!(read > size / 2 && read < size * 3, "6 readers read {read} B of a {size} B ledger");
        another_version();
        let before = rchar();
        assert_eq!(Tasks::open(&dir).union_rows(&st).unwrap().rows.len(), 1);
        assert!(rchar() - before < size / 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a kept fold served as the task record after its ledger, its chain or the program says otherwise.
    /// A start goes on from a kept union only over the ledger and the chain it was proved on, and the proof that runs beside
    /// the work finds a kept fold that is not what this program makes of the ledger: nobody is served the old view after it.
    #[test]
    fn a_kept_union_that_is_not_the_ledgers_fold_is_let_go_with_every_view_of_it() {
        let dir = tmp_root("kept-union");
        let ledger = dir.join("fab/_global/tasks.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"tasks.fab_home": dir.join("fab").to_string_lossy()}).to_string(),
        )
        .unwrap();
        let st = settings::Settings::load(&dir).unwrap();
        let row = json!({"id": "task/1", "status": "open", "owner": "seat-a", "title": "as written"});
        crate::ledger::Ledger::open(ledger.clone(), st.ledger).unwrap().append(row.as_object().unwrap()).unwrap();
        let ckpt = union::checkpoint_path(&dir, &union::Paths::of(&st).unwrap());
        let title = |tasks: &Tasks| tasks.task_union(&st).map(|(_, rows)| record::s(rows.get("task/1").unwrap(), "title").to_owned());
        assert_eq!(title(&Tasks::open(&dir)).unwrap(), "as written");

        let kept = fleetd_infra::checkpoint::load(&ckpt).unwrap();
        let mut doc: Value = serde_json::from_slice(&kept.payload).unwrap();
        assert!(doc[0]["generation"]["stand"].is_object(), "{doc}");
        doc[0]["generation"]["rows"]["task/1"]["title"] = json!("another program's");
        fleetd_infra::checkpoint::save(&ckpt, "t", &kept.cursors, doc.to_string().as_bytes()).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));
        assert_eq!(title(&tasks).unwrap(), "another program's", "the start went on from it");
        let mut old = st.clone();
        old.ledger.stand_for = Duration::from_millis(2);
        tasks.folds.prove_aged(&dir, &old);
        assert!(!ckpt.exists(), "it is kept still");
        let busy = tasks.folds.union.lock().unwrap();
        assert!(tasks.task_union_nonblocking(&st).unwrap().is_none(), "a reader beside the next whole read is served what was let go");
        drop(busy);
        assert_eq!(title(&tasks).unwrap(), "as written");
        tasks.folds.prove_aged(&dir, &old);
        assert!(tasks.folds.last_union.lock().unwrap().is_some(), "a fold that is the ledger's own stays");
        assert_eq!(title(&Tasks::open(&dir)).unwrap(), "as written");
        assert!(ckpt.exists(), "and is kept");

        // The ledger untouched and its chain another: UNKNOWN, as a whole read says it.
        std::fs::set_permissions(fleetd_infra::fs::chain::chain_path(&ledger), std::os::unix::fs::PermissionsExt::from_mode(0o666)).unwrap();
        assert!(title(&Tasks::open(&dir)).is_err_and(|e| e.contains("chain")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fenced_update_rejects_bad_flag_without_taking_fold_lock() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let dir = tmp_root("fenced-no-read-lock");
        std::fs::write(dir.join("settings.json"), json!({"follow.read_lock_wait_ms": 0}).to_string()).unwrap();
        let tasks = Tasks::open(&dir);
        let held = tasks.folds.record.lock().unwrap();
        let request = json!({"args": ["task/1", "--no-such-flag"]});
        let got = tasks.call(&Call {
            op: "task.update",
            request: request.as_object().unwrap(),
            caller: None,
            roster: &Nobody,
            deadline: Instant::now() + Duration::from_secs(10),
        });
        drop(held);
        let answer = got.expect("fenced arg parsing must not fail with task_unavailable while the fold lock is held");
        assert_eq!(answer["exit"], 2, "{answer}");
        assert!(
            answer["stderr"].as_str().unwrap_or("").contains("unrecognized arguments"),
            "expected flag parse error, got: {answer}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_warm_blocks_until_warm_start_finishes_and_read_succeeds_immediately() {
        let dir = tmp_root("wait-warm");
        let fab = dir.join("fab");
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"tasks.fab_home": fab.to_string_lossy(), "follow.read_lock_wait_ms": 0}).to_string(),
        )
        .unwrap();
        let row = json!({
            "id": "task/1", "kind": "task", "state": "open",
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "seat-a", "title": "warmed"
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));
        // Before warm_start is called, wait_warm returns immediately without blocking.
        assert!(tasks.wait_warm(Duration::from_millis(5)));

        // Hold `union` so `warm_start` stays in flight while we assert `wait_warm` blocks.
        let hold_union = tasks.folds.union.lock().unwrap();
        tasks.warm_start();
        assert!(!tasks.wait_warm(Duration::from_millis(20)), "wait_warm must return false while warm_start is running");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let waiter = {
            let tasks = Arc::clone(&tasks);
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                tasks.wait_warm(Duration::from_secs(10))
            })
        };
        started_rx.recv().unwrap();
        drop(hold_union);

        assert!(waiter.join().unwrap(), "wait_warm must return true once warm_start finishes");
        assert!(tasks.folds.record.try_lock().unwrap().is_some(), "record must already be folded after wait_warm");
        assert!(tasks.folds.warming_since.lock().unwrap().is_none(), "warming_since must clear after warm_start");
        let got = tasks.with_record(|r| Ok(r.get("task/1").and_then(|v| v["title"].as_str()).map(str::to_owned))).unwrap();
        assert_eq!(got.as_deref(), Some("warmed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_during_warming_returns_new_version_message_not_unnamed_holder() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let dir = tmp_root("warming-msg");
        let fab = dir.join("fab");
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"tasks.fab_home": fab.to_string_lossy(), "follow.read_lock_wait_ms": 0}).to_string(),
        )
        .unwrap();
        let st = settings::Settings::load(&dir).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));
        let hold_union = tasks.folds.union.lock().unwrap();
        let hold_record = tasks.folds.record.lock().unwrap();
        tasks.warm_start();

        let rec_err = tasks.with_record(|_| Ok(())).expect_err("read during warm must return warming error");
        assert!(
            rec_err.starts_with("the task list is being read in after a new version, about ")
                && rec_err.ends_with(" s; run it again"),
            "unexpected warming message: {rec_err}"
        );
        assert!(!rec_err.contains("holder is not named"), "{rec_err}");
        assert!(!rec_err.contains("ask the operator"), "{rec_err}");

        let union_err = tasks.union_rows(&st).expect_err("union read during warm must return warming error");
        assert!(
            union_err.starts_with("the task list is being read in after a new version, about ")
                && union_err.ends_with(" s; run it again"),
            "unexpected union warming message: {union_err}"
        );

        // RPC refusal surface for a direct native read (`task.history` skips union_rows and hits with_record directly).
        let req = json!({"args": ["task/1"]});
        let refusal = tasks
            .call(&Call {
                op: "task.history",
                request: req.as_object().unwrap(),
                caller: None,
                roster: &Nobody,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .expect_err("task.history during warm returns task_unavailable");
        assert_eq!(refusal.reason, "task_unavailable");
        let detail = refusal.detail.as_deref().unwrap_or("");
        assert!(detail.starts_with("the task list is being read in after a new version, about "), "{detail}");
        assert!(!detail.contains("could not be read safely"), "{detail}");
        assert!(!detail.contains("holder is not named"), "{detail}");

        drop(hold_record);
        drop(hold_union);
        assert!(tasks.wait_warm(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_holds_the_record_lock_is_named_by_its_own_place_not_another_call() {
        let dir = tmp_root("record-holder-named");
        let folds = Arc::new(Folds::default());
        let held_folds = Arc::clone(&folds);
        let held_dir = dir.clone();
        let (inside_tx, inside_rx) = std::sync::mpsc::channel::<()>();
        let (let_go_tx, let_go_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            held_folds.with_record(&held_dir, settings::Settings::load(&held_dir).unwrap(), |_| {
                inside_tx.send(()).unwrap();
                let _ = let_go_rx.recv();
                Ok(())
            })
        });
        inside_rx.recv().unwrap();

        let mut quick = settings::Settings::load(&dir).unwrap();
        quick.follow_read_lock_wait_ms = 50;
        let busy = folds.with_record(&dir, quick, |_| Ok(())).expect_err("the record is held, so this read answers UNKNOWN");
        let_go_tx.send(()).unwrap();
        let _ = holder.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!busy.contains("another call"), "the hold was not named: {busy}");
        let here = std::panic::Location::caller();
        let file = Path::new(here.file()).file_name().map_or_else(|| here.file().to_owned(), |f| f.to_string_lossy().into_owned());
        let named = format!("{file}:");
        assert!(busy.contains(&named), "the hold must name the reading call that holds it ({named}): {busy}");
        let line: u32 = busy.split(&named).nth(1).unwrap_or("").split_whitespace().next().unwrap_or("").parse().unwrap_or(0);
        assert!(line > 0, "the hold must name <file>:<line>: {busy}");
    }

    #[test]
    fn a_write_verb_waits_behind_a_held_record_and_a_read_answers_unknown() {
        struct AllKnown;
        impl fleetd_infra::duty::Roster for AllKnown {
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
        }
        let dir = tmp_root("write-waits-behind-hold");
        let row = json!({
            "id": "task/1", "kind": "task", "state": "open", "rev": 1,
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello"
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));

        // A thread takes the record's fold lock and holds it until the test says let go (a channel, never a clock):
        // the hold outlasts the read's 1 s wait but not the write's 15 s.
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let tasks = Arc::clone(&tasks);
            std::thread::spawn(move || {
                tasks.with_record_write("tester", move |record| {
                    record.refresh()?;
                    let _ = held_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                })
            })
        };
        held_rx.recv().expect("the holder took the record's lock");

        // `fab task comment` waits behind the hold and then writes (it does not die in its preparation).
        let caller = json!({"name": "tester", "seat_id": "tester", "project_id": "fleet", "principal_id": "tester"});
        let request = json!({"args": ["task/1", "a note that waits"]});
        let commented = {
            let tasks = Arc::clone(&tasks);
            let caller = caller.clone();
            std::thread::spawn(move || {
                tasks.call(&Call {
                    op: "task.comment",
                    request: request.as_object().unwrap(),
                    caller: Some(&caller),
                    roster: &AllKnown,
                    deadline: Instant::now() + Duration::from_secs(30),
                })
            })
        };

        // `fab task show` still answers UNKNOWN after its own short read wait (it does not wait the write's 15 s).
        let show_request = json!({"args": ["task/1"]});
        let shown = tasks
            .call(&Call {
                op: "task.show",
                request: show_request.as_object().unwrap(),
                caller: Some(&caller),
                roster: &AllKnown,
                deadline: Instant::now() + Duration::from_secs(30),
            });
        // A contended record answers UNKNOWN: `show` returns a refusal (Err), never a successful read.
        let shown_err = match &shown {
            Err(refusal) => format!("{} {}", refusal.reason, refusal.detail.clone().unwrap_or_default()),
            Ok(value) => value.to_string(),
        };
        assert!(
            shown.is_err() || shown_err.contains("UNKNOWN") || shown_err.contains("busy") || shown_err.contains("could not be read"),
            "show answers UNKNOWN behind the held record, got: {shown_err}"
        );

        release_tx.send(()).expect("the holder is told to let go");
        holder.join().expect("the holder's write answered").expect("the holder's write landed");

        // The comment lands once the hold ends: the event, not a clock.
        let reply = commented.join().expect("comment answered").expect("comment answers");
        assert_eq!(reply["exit"].as_i64(), Some(0), "the comment waits behind the hold and then writes: {reply}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
// This crate by its own name, so `src/custody_fixtures.rs` — read by this crate's unit tests below and by the
// suite's `tests/actuator.rs` through its own `#[path]` — names its types one way in both builds.
extern crate self as fleetd_tasks;

// The custody estate fixtures the wall handoff teeth and the actuator suite stand on, each thing once.
#[cfg(test)]
mod custody_fixtures;
