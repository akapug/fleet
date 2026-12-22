//! Duty 8: tasks, custody, lanes, owner asks.

#![deny(unsafe_code)]

pub mod actuator;
pub mod archive;
pub mod argv;
pub mod automeld;
pub mod board;
mod boardgate;
pub mod books;
pub mod burndown;
// Keep the ledger verifier's existing import path for Duty 13.
pub use fleetd_infra::fs::chain;
pub mod clock;
pub mod commitproof;
pub mod custody;
pub mod custodyserve;
pub mod duetruth;
pub mod fence;
pub mod verdict_due;
pub mod git;
pub mod gitfiles;
pub mod goalcriteria;
pub mod goalround;
pub mod goals;
pub mod handoff;
pub mod kept;
pub mod lane_census;

/// Process-wide statics held by `fleetd-tasks` outside any duty instance.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    lane_census::census()
}
pub mod lane_ledger;
pub mod laneboard;
pub mod lane_spawn;
pub mod lanes;
pub mod landstamp;
pub use fleetd_infra::ledger;
pub mod legacy;
pub mod notes;
pub mod override_door;
pub mod owner;
pub mod pause;
pub mod paused;
pub mod peek;
pub mod placer;
pub mod places;
pub use places::{row_placement, RowPlacement};
pub mod record;
pub mod report;
pub mod resident;
pub mod retire;
pub mod settings;
pub mod stale;
pub mod stash;
pub mod taskmirror;
pub mod text;
pub mod trash_release;
pub mod union;
pub mod vcs;
pub mod update;
pub mod verbs;
pub mod wallhandoff;
pub mod warmup;
pub mod work;
pub mod workgc;
pub mod workgc_rotation;

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct RepeatCandidate {
    pub id: String,
    pub title: String,
    pub closed: bool,
    pub touched: f64,
    pub overall_hits: Vec<usize>,
    pub title_hits: Vec<usize>,
}

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "tasks, custody, lanes, owner asks";

/// The ops this crate answers. The front's route ledger marks exactly these `duty` (fleetd-front routes tests).
pub const SERVED_OPS: [&str; 23] = [
    "owner.run",
    "pause.cmd",
    "task.add",
    "task.claim",
    "task.close",
    "task.comment",
    "task.handoff",
    "task.history",
    "task.list",
    "task.observed",
    "task.place",
    "task.priorities",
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
pub const VERBS: [&str; 19] = [
    "lanes",
    "q lanes",
    "task mirror",
    "note",
    "stale",
    "stale sweep",
    "q places",
    "q helper-pool",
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

/// The task folds one state root holds: the native record and the routed union, each behind its own lock, the
/// union's always taken before the record's.
#[derive(Default)]
pub(crate) struct Folds {
    union: Mutex<union::Union>,
    record: Mutex<Option<record::Record>>,
    /// Last published `(view, rows)` snapshot for nonblocking hook readers while `union`/`record` is contended.
    last_union: Mutex<Option<TaskUnion>>,
    /// Guards the single cold-start background warmer spawned when a large ledger has not yet folded.
    warm_started: std::sync::atomic::AtomicBool,
}

impl Folds {
    pub(crate) fn with_record<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let wait_ms = settings.follow_read_lock_wait_ms;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        let mut held = loop {
            match self.record.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if wait_ms == 0 || std::time::Instant::now() >= deadline {
                        return Err(format!(
                            "UNKNOWN: task record fold lock busy past follow.read_lock_wait_ms ({wait_ms}ms)"
                        ));
                    }
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(std::time::Duration::from_millis(5).min(rem));
                }
            }
        };
        match held.as_mut() {
            Some(record) => record.reread(settings),
            None => *held = Some(record::Record::open(root, settings)?),
        }
        f(held.as_mut().expect("opened above"))
    }

    /// The routed union's rows, read on (`Union::read_kept`); `save` is whether this read may write the checkpoint.
    pub(crate) fn union_rows(&self, root: &Path, st: &settings::Settings, save: bool) -> Result<std::sync::Arc<union::Rows>, String> {
        let paths = union::Paths::of(st)?;
        self.union.lock().unwrap_or_else(|e| e.into_inner()).read_kept(root, st, &paths, save)
    }

    /// Single-lock read of both the merged task view and the routed union rows (one union lock, one record refresh,
    /// reusing `st` instead of re-reading settings.json), updating the lock-free snapshot kept for hook callers.
    pub(crate) fn task_union(&self, root: &Path, st: &settings::Settings, save: bool) -> Result<TaskUnion, String> {
        let paths = union::Paths::of(st)?;
        let mut reader = self.union.lock().unwrap_or_else(|e| e.into_inner());
        let rows = reader.read_kept(root, st, &paths, save)?;
        let view = self.with_record(root, st.clone(), |record| {
            record.refresh()?;
            Ok(reader.current_with_native(&rows, record))
        })?;
        *self.last_union.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::sync::Arc::clone(&view), std::sync::Arc::clone(&rows)));
        Ok((view, rows))
    }

    /// The folds' resident memory, each allocation once: the routed union (its member folds' rows, shared by its published
    /// union and merged view), the hook readers' last snapshot past what the union holds, and the native record. ONE per
    /// state root, so the custody actuator reads these and reports none of its own. A census never waits on their locks
    /// (`fleetd_infra::heap::peek`): a fold a read holds reads `skipped: busy`.
    pub(crate) fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{peek, Reading};
        let (union_at, last_at) = ("lib.rs:Folds::union", "lib.rs:Folds::last_union");
        let last = Reading::new("tasks.union.last", last_at, "one snapshot of the union");
        let mut out = match peek(&self.union) {
            Ok(union) => vec![
                union.census("tasks.union", union_at),
                last.read(&self.last_union, |r, held| match held {
                    Some((view, rows)) => r.entries(view.len()).bytes(union.census_beyond(view, rows)),
                    None => r.bytes(0),
                }),
            ],
            Err(why) => vec![Reading::new("tasks.union", union_at, union::CENSUS_BOUND).skipped(why), last.skipped(why)],
        };
        let (rec_at, hist_at) = ("lib.rs:Folds::record", "record.rs:Fold::history");
        match peek(&self.record) {
            Ok(held) => match held.as_ref() {
                Some(record) => out.extend(record.census("tasks.record", rec_at, "tasks.record.history", hist_at)),
                None => out.extend([
                    Reading::new("tasks.record", rec_at, union::CENSUS_BOUND).bytes(0),
                    Reading::new("tasks.record.history", hist_at, record::HISTORY_CENSUS_BOUND).bytes(0),
                ]),
            },
            Err(why) => out.extend([
                Reading::new("tasks.record", rec_at, union::CENSUS_BOUND).skipped(why),
                Reading::new("tasks.record.history", hist_at, record::HISTORY_CENSUS_BOUND).skipped(why),
            ]),
        }
        out
    }
}

/// Duty 8 over one state root: its settings and its records, each behind its own lock.
pub struct Tasks {
    root: PathBuf,
    /// The record and the routed union, shared with the custody actuator (`Folds`).
    folds: std::sync::Arc<Folds>,
    owner: Mutex<Option<owner::Queues>>,
    dispatches: Mutex<Option<owner::dispatch::Book>>,
    owed: owner::dispatchread::OwedCache,
    /// The lane board's resident (its kept git answers, made at the first reader), who holds it, and the boards its
    /// walks last answered (`boardgate`).
    board: Arc<boardgate::Gate>,
    /// Where the owner queue's DMs go: duty 9's chat, unbound until it lands.
    chat: Box<dyn owner::Chat>,
    /// Duty 14's owner phone notifier (`fleetd-actuators::notify_cli`), bound by the front's composition for
    /// `fleet decide file|revise` reachability and delivery. Unbound falls back to [`owner::NO_PUSH`].
    owner_notifier: Option<Arc<dyn owner::OwnerNotifier>>,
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
    /// The lane ledger's read (`fleet q lanes`), bound by the front's composition to duty 10's one census reader. Unbound
    /// is a named UNKNOWN on that verb, never a zero board. The reader carries BOTH halves of the census (the running
    /// rows and the session's shells), so one call reads one table: a second `shells` reader would be a second instrument
    /// over that table, free to disagree with the first.
    lanes_reader: Mutex<Option<laneboard::LanesReader>>,
    slot_budget_reader: Mutex<Option<SlotBudgetReader>>,
    plan_answer: Mutex<Option<PlanAnswer>>,
    lane_grader: Mutex<Option<laneboard::LaneGrader>>,
    /// The mounted `asks` projection's query reader (`fleet q asks`), bound by the front's composition.
    asks_reader: Mutex<Option<resident::asks::AsksReader>>,
    pool_reader: Mutex<Option<resident::helperpool::PoolReader>>,
    /// The mounted bones kernel's projection inventory (`fab projections`), bound by the front's composition.
    projections_reader: Mutex<Option<ProjectionsReader>>,
    /// The goal rounds running now, and those held back after a round that did not record (crate::goalround).
    rounds: Mutex<goalround::Rounds>,
    /// The pre-read engine is fixed at construction, so dispatch and computation always see the same binding.
    preread_compute: Option<Arc<PrereadCompute>>,
    /// Optional mountinfo path override for `fab work gc` (None reads `FLEET_GC_MOUNTINFO` or `/proc/self/mountinfo`).
    pub gc_mountinfo: Option<PathBuf>,
}

/// The numbered lane budget for a dispatch recipient, or why no number can be accepted.
pub type SlotBudgetReader = Arc<dyn Fn(&str) -> Result<u64, String> + Send + Sync>;

/// A seat's verdict (`fleet seat state`'s word), or None when it did not read.
pub type SeatState = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Batch seat verdicts over one census walk: seat -> verdict (or None when unread).
pub type SeatStates = std::sync::Arc<dyn Fn(&[String]) -> std::collections::BTreeMap<String, Option<String>> + Send + Sync>;

pub type LandBenchReader = Arc<dyn Fn(&str, &str, &std::collections::BTreeSet<String>)
    -> Result<fleetd_chat::meld::review::LandBench, String> + Send + Sync>;

pub type PrereadCompute =
    dyn Fn(&str, &Path, &str, &Value) -> Result<Value, String> + Send + Sync;

pub type ProjectionsReader = std::sync::Arc<dyn Fn() -> Result<Value, String> + Send + Sync>;

/// Which records a reader across a duty seam wants copied out (`Tasks::rows_where` takes it as is): the helper pool's own rows, the planner's held, owned or ranked rows.
pub type Keep<'a> = dyn Fn(&Map<String, Value>) -> bool + 'a;
/// One selection from a held snapshot of the record (`Tasks::select`): the records `Keep` passes, copied out.
pub type Pick<'a> = dyn Fn(&Keep<'_>) -> Vec<Value> + 'a;
pub type Select<'a> = dyn Fn(&Pick<'_>) -> Vec<Value> + 'a;

/// The merged task view paired with the routed union rows that back it.
pub type TaskUnion = (std::sync::Arc<union::View>, std::sync::Arc<union::Rows>);

impl Tasks {
    /// The duty over `root`. Nothing is read until the first call: a duty never holds the front's start (docs/duty1-front.md
    /// "Duty contract").
    pub fn open(root: &Path) -> Tasks {
        Self::open_with_preread(root, None)
    }

    /// Open one resident with its own optional pre-read calculation. No other resident inherits it.
    pub fn open_with_preread(root: &Path, preread_compute: Option<Arc<PrereadCompute>>) -> Tasks {
        Tasks {
            root: root.to_path_buf(),
            folds: std::sync::Arc::new(Folds::default()),
            owner: Mutex::new(None),
            dispatches: Mutex::new(None),
            owed: Default::default(),
            board: Arc::default(),
            chat: Box::new(owner::NoChat),
            owner_notifier: None,
            custody_domain: Mutex::new(None),
            custody: Mutex::new(None),
            holder_liveness: None,
            seat_state: None,
            seat_states: None,
            land_bench: None,
            lanes_reader: Mutex::new(None),
            slot_budget_reader: Mutex::new(None),
            plan_answer: Mutex::new(None),
            lane_grader: Mutex::new(None),
            asks_reader: Mutex::new(None),
            pool_reader: Mutex::new(None),
            projections_reader: Mutex::new(None),
            rounds: Mutex::default(),
            preread_compute,
            gc_mountinfo: None,
        }
    }

    pub(crate) fn preread_compute(&self) -> Option<&PrereadCompute> {
        self.preread_compute.as_deref()
    }

    pub fn warm_start(self: &std::sync::Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.folds.warm_started.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        let tasks = std::sync::Arc::clone(self);
        let _ = std::thread::Builder::new().name("fleetd-tasks-warm".into()).spawn(move || match settings::Settings::load(&tasks.root) {
            Ok(st) => {
                let _ = tasks.task_union(&st);
            }
            Err(why) => eprintln!("fleetd: task fold: not folded ({why})"),
        });
    }
    /// Bind Duty 9's chat DM port for `fleet decide` (`comment`, `answer`, `deliver`), replacing `NoChat`.
    pub fn with_chat(mut self, chat: Box<dyn owner::Chat>) -> Tasks { self.chat = chat; self }

    /// Bind Duty 14's owner phone notifier for `fleet decide` (`file`, `revise`).
    pub fn with_owner_notifier(mut self, notifier: Arc<dyn owner::OwnerNotifier>) -> Tasks {
        self.owner_notifier = Some(notifier);
        self
    }

    pub fn with_holder_liveness(mut self, reader: HolderLiveness) -> Tasks { self.holder_liveness = Some(reader); self }

    pub fn with_seat_state(mut self, reader: SeatState) -> Tasks { self.seat_state = Some(reader); self }

    /// Bind Duty 2's batch seat verdict reader (`SeatsDuty::verdicts`) so sweeps share ONE process census walk.
    pub fn with_seat_states(mut self, reader: SeatStates) -> Tasks { self.seat_states = Some(reader); self }

    /// One seat register and availability pass per preflight, outside the dispatch lock.
    pub fn with_land_bench(mut self, reader: LandBenchReader) -> Tasks { self.land_bench = Some(reader); self }

    pub(crate) fn seat_state(&self, seat: &str) -> Option<String> {
        self.seat_state.as_ref().and_then(|f| f(seat))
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

    pub fn project_lead(&self, project: &str) -> Result<String, String> {
        let st = settings::Settings::load(&self.root)?;
        lanes::lead_of(&self.root, project, &lanes::projects(&self.root)?, &st.lanes)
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
        let domain = match self.custody_domain() {
            Some(domain) => domain,
            None => custodyserve::Domain { state_root: self.root.clone(), chat_dir: self.root.join(&settings::Settings::load(&self.root)?.chat_dir) },
        };
        domain.seats(&self.root).who_is_now(name).map_err(|e| e.to_string())
    }

    /// The bound custody seat domain (`state_root`, `chat_dir`), when composed by the front.
    pub(crate) fn custody_domain(&self) -> Option<custodyserve::Domain> {
        self.custody_domain.lock().unwrap_or_else(|e| e.into_inner()).clone()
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

    /// The CLI and the kernel read the same helper claims and readiness marks.
    pub fn with_pool_reader(&self, reader: resident::helperpool::PoolReader) {
        *self.pool_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    pub(crate) fn pool_reader(&self) -> Option<resident::helperpool::PoolReader> {
        self.pool_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Bind the mounted `asks` projection's query reader (`fleet q asks`).
    pub fn with_asks_reader(&self, reader: resident::asks::AsksReader) {
        *self.asks_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// The bound mounted `asks` query reader, or None when unmounted.
    pub fn asks_reader(&self) -> Option<resident::asks::AsksReader> {
        self.asks_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Bind the mounted bones kernel's projection inventory reader (`fab projections`).
    pub fn with_projections_reader(&self, reader: ProjectionsReader) {
        *self.projections_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    }

    /// The bound mounted kernel's projection inventory reader, or None when unmounted.
    pub(crate) fn projections_reader(&self) -> Option<ProjectionsReader> {
        self.projections_reader.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn rows(&self) -> Result<Vec<Value>, String> {
        self.rows_where(|_| true)
    }

    /// The open records (neither done nor abandoned), in `rows`' order: what the console's Work page and the family-lanes top holder read.
    pub fn open_rows(&self) -> Result<Vec<Value>, String> {
        self.rows_where(|row| !record::closed(row))
    }

    /// The records `keep` passes, in `rows`' order, caught up to the ledger: only those are copied out from under the
    /// record's lock. UNKNOWN when the record does not read. A reader bound across a duty seam hands its filter as a [Keep].
    pub fn rows_where(&self, keep: impl Fn(&Map<String, Value>) -> bool) -> Result<Vec<Value>, String> {
        self.select(|pick| pick(&keep))
    }

    /// `f` over one snapshot of the record, caught up to the ledger once and held under its lock: each [Pick] it makes
    /// copies out the records its [Keep] passes, in `rows`' order, all from that same instant. UNKNOWN when the record does
    /// not read.
    pub fn select<T>(&self, f: impl FnOnce(&Pick<'_>) -> T) -> Result<T, String> {
        self.with_record(|r| {
            r.refresh()?;
            let r: &record::Record = r;
            Ok(f(&|keep: &Keep<'_>| r.items_where(keep).into_iter().map(|row| Value::Object(row.clone())).collect()))
        })
    }

    /// One record's state word, caught up to the ledger, copying nothing else: None when no record has that id.
    pub fn state_of(&self, id: &str) -> Result<Option<String>, String> {
        self.with_record(|r| {
            r.refresh()?;
            Ok(r.get(id).and_then(|row| row.get("state")).and_then(Value::as_str).map(str::to_owned))
        })
    }

    /// One record's owner word, caught up to the ledger, copying nothing else: None when no record has that id.
    pub fn owner_of(&self, id: &str) -> Result<Option<String>, String> {
        self.with_record(|r| {
            r.refresh()?;
            Ok(r.get(id).map(|row| record::owner_of(row).to_owned()))
        })
    }

    /// Counts whole-word document frequency (`df[i]`) across every ledger row for each lowercased
    /// candidate word `words[i]` (across `title`, `next`, `note`, and `comments[*].text`), and returns
    /// compact [`RepeatCandidate`] summaries only for rows whose `origin` is in `origins` (lowercased)
    /// and that match at least one candidate word.
    pub fn scan_repeat_candidates(
        &self,
        origins: &[String],
        words: &[String],
    ) -> Result<(Vec<usize>, Vec<RepeatCandidate>), String> {
        if words.is_empty() || origins.is_empty() {
            return Ok((vec![0; words.len()], Vec::new()));
        }
        let word_idx: std::collections::HashMap<&str, usize> = words
            .iter()
            .enumerate()
            .map(|(i, w)| (w.as_str(), i))
            .collect();
        self.with_record(|r| {
            r.refresh()?;
            let mut df = vec![0usize; words.len()];
            let mut seen = vec![0u64; words.len()];
            let mut seen_title = vec![0u64; words.len()];
            let mut gen = 0u64;
            let mut buf = String::with_capacity(64);
            let mut candidates = Vec::new();
            let scan_field = |text: &str,
                              in_title: bool,
                              gen: u64,
                              buf: &mut String,
                              df: &mut [usize],
                              seen: &mut [u64],
                              seen_title: &mut [u64],
                              any_hit: &mut bool| {
                let mut flush = |buf: &mut String| {
                    if buf.is_empty() {
                        return;
                    }
                    if let Some(&idx) = word_idx.get(buf.as_str()) {
                        *any_hit = true;
                        if seen[idx] != gen {
                            seen[idx] = gen;
                            df[idx] += 1;
                        }
                        if in_title {
                            seen_title[idx] = gen;
                        }
                    }
                    buf.clear();
                };
                for c in text.chars() {
                    if c.is_alphanumeric() {
                        for lc in c.to_lowercase() {
                            buf.push(lc);
                        }
                    } else {
                        flush(buf);
                    }
                }
                flush(buf);
            };
            for row in r.records() {
                gen += 1;
                let mut any_hit = false;
                let title = record::s(row, "title");
                scan_field(title, true, gen, &mut buf, &mut df, &mut seen, &mut seen_title, &mut any_hit);
                scan_field(record::s(row, "next"), false, gen, &mut buf, &mut df, &mut seen, &mut seen_title, &mut any_hit);
                scan_field(record::s(row, "note"), false, gen, &mut buf, &mut df, &mut seen, &mut seen_title, &mut any_hit);
                if let Some(comments) = row.get("comments").and_then(Value::as_array) {
                    for comment in comments {
                        if let Some(text) = comment.get("text").and_then(Value::as_str) {
                            scan_field(text, false, gen, &mut buf, &mut df, &mut seen, &mut seen_title, &mut any_hit);
                        }
                    }
                }
                if !any_hit {
                    continue;
                }
                let origin = record::s(row, "origin");
                if !origins.iter().any(|o| o.eq_ignore_ascii_case(origin) || o.as_str() == origin.to_lowercase()) {
                    continue;
                }
                let id = record::s(row, "id");
                if id.is_empty() {
                    continue;
                }
                let overall_hits: Vec<usize> = seen
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &g)| (g == gen).then_some(i))
                    .collect();
                let title_hits: Vec<usize> = seen_title
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &g)| (g == gen).then_some(i))
                    .collect();
                let touched = record::f(row, "touched")
                    .or_else(|| record::f(row, "at"))
                    .or_else(|| record::f(row, "created"))
                    .unwrap_or(0.0);
                candidates.push(RepeatCandidate {
                    id: id.to_owned(),
                    title: title.to_owned(),
                    closed: record::closed(row),
                    touched,
                    overall_hits,
                    title_hits,
                });
            }
            Ok((df, candidates))
        })
    }

    pub fn reask_owner_repeat(&self, id: &str, by: &str, note: &str) -> Result<Option<String>, String> {
        let reask_note = {
            let trimmed = note.trim();
            if trimmed.is_empty() { "owner asked again" } else { trimmed }
        };
        let (paged, title, reopened) = self.with_record(|record| {
            record.locked(|r| {
                let current = r.get(id).cloned().ok_or_else(|| format!("{id}: no such record"))?;
                let now = clock::now();
                let reasks = current
                    .get("reasks")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or("task reask count cannot be advanced")?;
                let rev = current
                    .get("rev")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or("task revision cannot be advanced")?;
                let reopened = record::closed(&current);
                let mut row = current.clone();
                row.insert("reasks".into(), Value::from(reasks));
                if let Some(day) = fleetd_infra::time::UtcTimestamp::from_unix_parts(now.floor() as i64, 0)
                    .map(|t| t.format_utc_date())
                {
                    let mut days = current
                        .get("reask_days")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let n = days.get(day.as_str()).and_then(Value::as_u64).unwrap_or(0).saturating_add(1);
                    days.insert(day, Value::from(n));
                    row.insert("reask_days".into(), Value::Object(days));
                }
                if reopened {
                    row.insert("state".into(), Value::from("open"));
                }
                row.insert("rev".into(), Value::from(rev));
                row.insert("touched".into(), Value::from(now));
                verbs::stamp(&mut row, "reask", by, Value::from(reask_note), now);
                r.publish(row, record::Expect::Row(&current))?;
                Ok((
                    record::owner_of(&current).to_owned(),
                    record::s(&current, "title").to_owned(),
                    reopened,
                ))
            })
        })?;
        if paged.is_empty() {
            return Ok(None);
        }
        let clean_title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let verb = if reopened { "reopened and re-asked" } else { "re-asked" };
        let text = if clean_title.is_empty() {
            format!("{id} {verb} by the owner")
        } else {
            format!("{id} {verb} by the owner: {clean_title}")
        };
        self.chat_port().dm(&paged, &text, by).map_err(|e| format!("{id}: driver page: {e}"))?;
        Ok(Some(paged))
    }

    pub fn repeat_line(
        &self,
        prompt: &str,
        by: &str,
        note: Option<&str>,
        knob: &dyn Fn(&str) -> Option<Value>,
    ) -> Option<String> {
        // The ask gate: a `?` or a whole word of `repeat.ask_words` (a greeting or a thank-you carries neither).
        let ask_words: Vec<String> = knob("repeat.ask_words")
            .and_then(|v| v.as_array().cloned())
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_lowercase).collect())
            .unwrap_or_default();
        let lower = prompt.to_lowercase();
        let mut prompt_tokens: std::collections::BTreeSet<String> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
        // Also recognize apostrophe-collapsed contractions ("don't" -> "dont", "let's" -> "lets").
        for raw in lower.split(|c: char| !c.is_alphanumeric() && c != '\'') {
            if raw.contains('\'') {
                let collapsed: String = raw.chars().filter(|&c| c != '\'').collect();
                if !collapsed.is_empty() {
                    prompt_tokens.insert(collapsed);
                }
            }
        }
        let folded_prompt = lower.split_whitespace().collect::<Vec<_>>().join(" ");
        let is_ask = prompt.contains('?')
            || ask_words.iter().any(|w| {
                let w = w.trim();
                if w.is_empty() {
                    false
                } else if w.contains(char::is_whitespace) {
                    let phrase = w.split_whitespace().collect::<Vec<_>>().join(" ");
                    folded_prompt.split(&phrase).count() > 1
                } else {
                    prompt_tokens.contains(w)
                }
            });
        if !is_ask {
            return None;
        }
        let origins = knob("repeat.origins")
            .and_then(|v| v.as_array().cloned())
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_lowercase).collect::<Vec<_>>())
            .unwrap_or_else(|| vec!["owner".to_string()]);
        let min_terms = knob("repeat.min_terms").and_then(|v| v.as_u64()).unwrap_or(2).clamp(1, 8) as usize;
        let min_title_terms = knob("repeat.min_title_terms").and_then(|v| v.as_u64()).unwrap_or(1).clamp(0, 5) as usize;
        let max_terms = knob("repeat.max_terms").and_then(|v| v.as_u64()).unwrap_or(3).clamp(1, 8) as usize;
        let max_rows = knob("repeat.max_rows").and_then(|v| v.as_u64()).unwrap_or(2).clamp(1, 5) as usize;
        let max_df = knob("repeat.max_df").and_then(|v| v.as_u64()).unwrap_or(1000).clamp(1, 1_000_000) as usize;
        let quote_chars = knob("repeat.quote_chars").and_then(|v| v.as_u64()).unwrap_or(70).clamp(20, 300) as usize;
        // The prompt's topic words: lowercased, punctuation split, stopwords out.
        let stop = [
            "the", "a", "an", "is", "are", "was", "were", "be", "been", "being", "do", "does", "did",
            "have", "has", "had", "will", "would", "could", "should", "can", "may", "might", "must",
            "shall", "of", "in", "on", "at", "to", "for", "with", "by", "from", "as", "into", "onto",
            "and", "or", "not", "no", "nor", "but", "so", "yet", "both", "either", "each", "all",
            "some", "any", "every", "this", "that", "these", "those", "it", "its", "we", "our", "us",
            "you", "your", "i", "me", "my", "he", "she", "they", "them", "his", "her", "there",
            "here", "when", "where", "why", "how", "what", "which", "who", "whom", "whose", "still",
            "please", "pls", "let", "lets", "get", "got", "make", "made", "need", "needs", "want",
            "wants", "try", "keep", "show", "tell", "give", "use", "look", "let's",
        ];
        let words: Vec<String> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() > 1 && !stop.contains(w))
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if words.is_empty() {
            return None;
        }
        // Single-pass, zero-row-clone scan across the task ledger for df and origin-allowed candidates.
        let (dfs, candidates) = self.scan_repeat_candidates(&origins, &words).ok()?;
        let mut attested: Vec<(usize, usize)> = dfs
            .into_iter()
            .enumerate()
            .filter(|&(_, df)| df >= 1 && df <= max_df)
            .map(|(i, df)| (df, i))
            .collect();
        attested.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| words[a.1].cmp(&words[b.1])));
        let topic: std::collections::BTreeSet<usize> = attested
            .into_iter()
            .take(max_terms)
            .map(|(_, i)| i)
            .collect();
        if topic.len() < min_terms {
            return None;
        }
        // Score origin-allowed candidates on overlap with the prompt's attested topic words.
        let mut scored: Vec<(usize, usize, f64, String, bool, String)> = Vec::new();
        for cand in candidates {
            let overall = cand.overall_hits.iter().filter(|i| topic.contains(i)).count();
            let in_title = cand.title_hits.iter().filter(|i| topic.contains(i)).count();
            if overall < min_terms || in_title < min_title_terms {
                continue;
            }
            scored.push((overall, in_title, cand.touched, cand.id, cand.closed, cand.title));
        }
        if scored.is_empty() {
            return None;
        }
        // Best first: most topic words overall, then most in the title, then most recently touched, then id.
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
        });
        let mut named: Vec<_> = scored.into_iter().take(max_rows).collect();
        // The reask: the best OPEN match (an open row asked again is the live repeat); failing that, the
        // best closed match is reopened (closed but he asked again = it was not done). Name it first.
        if let Some(open_pos) = named.iter().position(|(_, _, _, _, closed, _)| !*closed) {
            if open_pos > 0 {
                let open_row = named.remove(open_pos);
                named.insert(0, open_row);
            }
        }
        let quote = |raw: &str| -> String {
            let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.chars().count() <= quote_chars {
                collapsed
            } else {
                let cut: String = collapsed.chars().take(quote_chars.saturating_sub(1)).collect();
                format!("{cut}…")
            }
        };
        let prompt_note = note.map_or_else(|| quote(prompt), str::to_owned);
        let reask_result = self.reask_owner_repeat(&named[0].3, by, &prompt_note);
        let mut line = String::from("You've been here before: ");
        let mut parts = Vec::new();
        for (rank, (_, _, _, id, closed, title)) in named.iter().enumerate() {
            let tail = if rank == 0 {
                match &reask_result {
                    Ok(Some(_)) => {
                        if *closed { " (reopened, driver paged)" } else { " (re-asked, driver paged)" }
                    }
                    Ok(None) => {
                        if *closed { " (reopened)" } else { " (re-asked)" }
                    }
                    Err(_) => {
                        if *closed { " (done)" } else { "" }
                    }
                }
            } else if *closed {
                " (done)"
            } else {
                ""
            };
            let q = quote(title);
            if q.is_empty() {
                parts.push(format!("{id}{tail}"));
            } else {
                parts.push(format!("{id}: {q}{tail}"));
            }
        }
        line.push_str(&parts.join("; "));
        Some(line)
    }

    /// Records `keep` passes when the ledger has zero unreadable lines (`unread() == 0`), caught up once under lock.
    /// Returns `Ok(None)` if any ledger line failed to decode (fail-closed, matching `refocus_goal::ledger_goal`).
    pub fn clean_rows_where(
        &self,
        keep: impl Fn(&Map<String, Value>) -> bool,
    ) -> Result<Option<Vec<Map<String, Value>>>, String> {
        self.with_record(|r| {
            r.refresh()?;
            if r.unread() != 0 {
                return Ok(None);
            }
            Ok(Some(r.items_where(&keep).into_iter().cloned().collect()))
        })
    }

    pub(crate) fn with_record<T>(
        &self,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let settings = settings::Settings::load(&self.root)?;
        self.folds.with_record(&self.root, settings, f)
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
    pub fn task_union_nonblocking(
        self: &std::sync::Arc<Self>,
        st: &settings::Settings,
    ) -> Result<Option<TaskUnion>, String> {
        use std::sync::atomic::Ordering;
        use std::sync::TryLockError;
        const COLD_WARM_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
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
                if self.folds.warm_started.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    let tasks = std::sync::Arc::clone(self);
                    let warm_st = st.clone();
                    let _ = std::thread::Builder::new()
                        .name("fleetd-tasks-warm".into())
                        .spawn(move || {
                            let _ = tasks.task_union(&warm_st);
                        });
                }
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
                whole: Value::Object((**row).clone()),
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
    /// The tasks duty's resident memory: its task folds ([`Folds::census`], shared with the custody actuator),
    /// the dispatch book, and the compact owed projection snapshot.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        let mut out = self.folds.census();
        out.push(owner::dispatch::Book::census(&self.dispatches));
        out.push(self.owed.census());
        out.extend(gitfiles::census());
        out
    }

    fn number(&self) -> u8 {
        8
    }

    /// The console's Work page reads this duty's own record (fleetd-front server.rs `console_tasks`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn ops(&self) -> &[&'static str] {
        &SERVED_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    /// `cli.run` writes by its words (`words_write`); every other op's writes are the route table's `mutating`, none
    /// being marked `writes_by_request`.
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }

    fn caller_env(&self, request: &serde_json::Map<String, Value>) -> &'static [&'static str] {
        if request.get("op").and_then(Value::as_str) == Some("work.peek") { &[fleetd_seats::host::METAHARNESS_ENV] } else { &[] }
    }

    fn stop(&self) {
        let Ok(st) = settings::Settings::load(&self.root) else { return };
        let Ok(paths) = union::Paths::of(&st) else { return };
        self.folds.union.lock().unwrap_or_else(|e| e.into_inner()).save_at_stop(&self.root, &st, &paths);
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
            return work::work(self, verb, &args, cwd, caller, &panes)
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
        match verbs::task_call(self, verb, &args, caller, call.caller, roster, cwd) {
            Ok(say) => Ok(answer(say)),
            Err(verbs::TaskError::Refused(refusal)) => Err(refusal),
            Err(verbs::TaskError::Unavailable(why)) => Err(Refusal::with(
                "task_unavailable",
                format!(
                    "the native task record could not be read safely ({})",
                    text::cut(&why, 300)
                ),
            )),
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
        let tasks = Tasks::open(&dir);
        let held = tasks.board.hold("a test holding the board");
        let request = json!({"cwd": dir});
        let deadline = Instant::now() + Duration::from_millis(400);
        let answer = tasks.call(&Call {
            op: "work.list", request: request.as_object().unwrap(), caller: None, roster: &Nobody, deadline,
        }).unwrap();
        assert!(Instant::now() < deadline, "the duty missed its reply deadline: {answer}");
        assert_eq!(answer["exit"], 1);
        assert!(answer["stderr"].as_str().unwrap().contains("UNKNOWN, not absent"));
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A holder that never lets the board's resident go: a read behind it is answered inside its budget the last board walked for its question, marked STALE with its age and naming the holder and since when; a `--json` read only while the custody book is unchanged since that board, so a claim is never hidden from a machine reader; and once the holder lets go the next read walks and is fresh.
    #[test]
    fn a_holder_that_never_lets_go_is_named_and_the_last_good_board_is_served_stale_with_its_age() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let dir = tmp_root("board-holder-never-lets-go");
        let (root, repo) = (dir.join("state"), dir.join("proj"));
        std::fs::create_dir_all(root.join("chat")).unwrap();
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

        // The custody book moved: a machine reader is never served a board that may hide a claim; a person still is.
        let st = settings::Settings::load(&root).unwrap();
        let book = root.join(&st.claims_file);
        let before = std::fs::read(&book).ok();
        std::fs::write(&book, b"{}\n").unwrap();
        let moved_json = list(json_args, Duration::from_millis(400));
        assert_eq!(moved_json["exit"], 1, "{moved_json}");
        assert!(moved_json["stdout"].as_str().unwrap().is_empty(), "{moved_json}");
        assert!(moved_json["stderr"].as_str().unwrap().contains("a walk that never ends, since "), "{moved_json}");
        assert!(list(text, Duration::from_millis(400))["stderr"].as_str().unwrap().contains("lane board STALE"));
        match before {
            Some(bytes) => std::fs::write(&book, bytes).unwrap(),
            None => std::fs::remove_file(&book).unwrap(),
        }

        drop(held);
        let fresh = list(text, Duration::from_secs(60));
        assert_eq!(fresh["exit"], 0, "{fresh}");
        assert!(!fresh["stderr"].as_str().unwrap().contains("STALE"), "the holder let go, so the read walks: {fresh}");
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
        let holder = std::thread::spawn(move || {
            let _guard = t_bg.folds.union.lock().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });
        rx.recv().unwrap();

        let t0 = Instant::now();
        let got = tasks.task_union_nonblocking(&st).unwrap();
        let waited = t0.elapsed();
        assert!(got.is_some(), "warm contended nonblocking read must return cached snapshot");
        assert!(
            waited < Duration::from_millis(50),
            "contended task_union_nonblocking stalled for {waited:?} (expected < 50ms)"
        );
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
        let t1 = Instant::now();
        let cold = tasks_big.task_union_nonblocking(&st_big).unwrap();
        let cold_dt = t1.elapsed();
        assert!(cold.is_none(), "cold >=4MiB ledger must return Ok(None) while warming in background");
        assert!(
            cold_dt < Duration::from_millis(100),
            "cold >=4MiB task_union_nonblocking stalled for {cold_dt:?} (expected < 100ms)"
        );
        // Wait for background warm to finish cleanly before deleting temp dir.
        let deadline = Instant::now() + Duration::from_secs(10);
        while tasks_big.folds.last_union.lock().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(tasks_big.folds.last_union.lock().unwrap().is_some(), "background warmer should populate last_union");
        let _ = std::fs::remove_dir_all(&dir_big);
    }
}
