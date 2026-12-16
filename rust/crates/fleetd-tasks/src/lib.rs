//! Duty 8: tasks, custody, lanes, owner asks. PLAN.md names the duty and its line budget (checks/budgets.json);
//! DECISIONS.md governs; docs/duty8-tasks.md is the map this crate is built from. Gen3's behaviour source is
//! fleetd/follow.py, fleetd/taskverbs.py and fleetd/ownerops.py (the task ops); gen3's Go client is the contract.
//!
//! Built so far: the task record (gen3's follow.jsonl, read in its real shape and appended to with unknown fields carried
//! through, sealed in gen3's FLCHAIN2 causal chain) and the task verbs show, list, history, add, comment, close, observed
//! and claim, served over the front's seam (fleetd_infra::duty::Duty); custody (`custody`: the lease book, by wall clock, on the state
//! root), the lease verbs `fab work claim|release` with room retirement (`work`, `retire`) and `fab work peek` (`peek`); the owner's queues, `fleet asks` and
//! `fleet decide`, and his posture, `fleet away|back|whoami`, on `owner.run` (`owner`); the timed record's own verbs,
//! `fleet step` and `fab goal`, on `owner.run` (`goals`); the placement door, `fab task place` (`places`); and on `cli.run`,
//! through the front's words router, `fleet note` (`notes`) and the `fleet q` books this duty owns (`books`), paused work among
//! them (`paused`); the routed task union (`union`), `fleet stale` over it (`stale`), and the fenced writes on a row it holds,
//! amended in the legacy ledger it lives in (`legacy`). A task or
//! work op answers gen3's `{stdout, stderr, exit}`; `owner.run` and `cli.run` gen3's `{lines, notes, rc}`.

#![deny(unsafe_code)]

pub mod actuator;
pub mod archive;
pub mod argv;
pub mod board;
pub mod books;
pub mod burndown;
// Keep the ledger verifier's existing import path for Duty 13.
pub use fleetd_infra::fs::chain;
pub mod clock;
pub mod commitproof;
pub mod custody;
pub mod custodyserve;
pub mod fence;
pub mod git;
pub mod gitfiles;
pub mod goalcriteria;
pub mod goalround;
pub mod goals;
pub mod handoff;
pub mod kept;
pub mod lane_census;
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
pub mod record;
pub mod report;
pub mod resident;
pub mod retire;
pub mod settings;
pub mod stale;
pub mod stash;
pub mod taskmirror;
pub mod text;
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
pub const VERBS: [&str; 20] = [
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
    "q lane-slots",
    "q idle-seat",
    "q paused-work",
    "q compat fleet run-next",
    "q compat fleet queue-pull",
    "q compat fleet park-handoff",
    "q compat fleet advisor",
];

/// Whether a `cli.run` call writes: `fleet lanes`' writes, `fleet note set|retire|restore|rm` and `fleet stale sweep` (gen3
/// fleetd/seats/ops.py WRITES); every book is a read.
fn words_write(request: &Map<String, Value>) -> bool {
    fleetd_infra::duty::words(request).is_some_and(|w| {
        notes::writes(&w)
            || lanes::writes(&w)
            || stale::writes(&w)
            || taskmirror::writes(&w)
            || custodyserve::writes(&w)
    })
}

/// `fleet plan` as duty 10 answers it, for the owner.run route gen3 also served it on: its args in, the answer out.
pub type PlanAnswer = std::sync::Arc<dyn Fn(&[String]) -> fleetd_infra::duty::CliAnswer + Send + Sync>;

/// Seat-domain claim-holder liveness reader (gen3 `Env::holder_liveness`, `holderlive.rs`):
/// answers `"live"`, `"stale"`, or `"unknown"`, or `None` to defer when unreadable.
pub type HolderLiveness = std::sync::Arc<dyn Fn(&str, Option<&str>) -> Option<&'static str> + Send + Sync>;

/// The task folds one state root holds: the native record and the routed union, each behind its own lock, the union's
/// always taken before the record's. ONE per state root, shared by the duty and its custody actuator: until 12-07 the
/// actuator kept a second union and a second record over the same ledgers, a whole second copy of the task estate.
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
    /// Run `f` over the record under `root`, opened at first use, under `settings` (`Tasks::with_record`).
    pub(crate) fn with_record<T>(
        &self,
        root: &Path,
        settings: settings::Settings,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut held = self.record.lock().unwrap_or_else(|e| e.into_inner());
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
            Ok(reader.current(&rows, record))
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

/// The stride a read waiting for the board's kept answers checks them again (`Tasks::board_within`).
const BOARD_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Duty 8 over one state root: its settings and its records, each behind its own lock.
pub struct Tasks {
    root: PathBuf,
    /// The record and the routed union, shared with the custody actuator (`Folds`).
    folds: std::sync::Arc<Folds>,
    owner: Mutex<Option<owner::Queues>>,
    dispatches: Mutex<Option<owner::dispatch::Book>>,
    owed: owner::dispatchread::OwedCache,
    /// The lane board's kept git answers (`board`), made at the first `fab work list`.
    board: Mutex<Option<board::Resident>>,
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
    /// The lane ledger's read (`fleet q lanes`), bound by the front's composition to duty 10's one census reader. Unbound
    /// is a named UNKNOWN on that verb, never a zero board. The reader carries BOTH halves of the census (the running
    /// rows and the session's shells), so one call reads one table: a second `shells` reader would be a second instrument
    /// over that table, free to disagree with the first.
    lanes_reader: Mutex<Option<laneboard::LanesReader>>,
    slot_budget_reader: Mutex<Option<SlotBudgetReader>>,
    plan_answer: Mutex<Option<PlanAnswer>>,
    /// The branch-first land grading (task/13507), bound by the front's composition to `lane_census::seat_rows`'s FULL
    /// read. Unbound leaves the board's land half UNKNOWN, which is what it says.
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
}

/// The numbered lane budget for a dispatch recipient, or why no number can be accepted.
pub type SlotBudgetReader = Arc<dyn Fn(&str) -> Result<u64, String> + Send + Sync>;

/// A seat's verdict (`fleet seat state`'s word), or None when it did not read.
pub type SeatState = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Batch seat verdicts over one census walk: seat -> verdict (or None when unread).
pub type SeatStates = std::sync::Arc<dyn Fn(&[String]) -> std::collections::BTreeMap<String, Option<String>> + Send + Sync>;

/// The configured pre-read calculation (gen3 `fleetd/preread.py`'s `run(ref, repo, subject, cfg) -> result`): the
/// readers/judge/citation engine duty 1's rewrite owns. A reader or judge failure inside it is recorded against the
/// file it happened on and never aborts the run; an `Err` here is gen3's `(None, why)` — the whole run's UNKNOWN.
pub type PrereadCompute =
    dyn Fn(&str, &Path, &str, &Value) -> Result<Value, String> + Send + Sync;

/// The mounted kernel's projection inventory (`fab projections`, gen3 `fleetd/planningverbs.py`).
pub type ProjectionsReader = std::sync::Arc<dyn Fn() -> Result<Value, String> + Send + Sync>;

/// Which records a reader across a duty seam wants copied out (`Tasks::rows_where` takes it as is): the helper pool's own
/// rows, the planner's held, owned or ranked rows. Only those are cloned; most of a live record is closed (079e7cf6 #3).
pub type Keep<'a> = dyn Fn(&Map<String, Value>) -> bool + 'a;
/// One selection from a held snapshot of the record (`Tasks::select`): the records `Keep` passes, copied out.
pub type Pick<'a> = dyn Fn(&Keep<'_>) -> Vec<Value> + 'a;
/// A reader across a duty seam that needs more than one selection from the same instant: every `Pick` it makes reads one
/// snapshot, so a row closed between them is never copied open by one and closed by the other (codex 6e32ae77).
pub type Select<'a> = dyn Fn(&Pick<'_>) -> Vec<Value> + 'a;

/// The merged task view paired with the routed union rows that back it.
pub type TaskUnion = (std::sync::Arc<union::View>, std::sync::Arc<union::Rows>);

impl Tasks {
    /// The board's kept answers (`board`), had within `wait`, or None while another read holds them past it: a read
    /// never queues behind a board walk past its caller's budget (gen3 boardgate.rs:5; 12-09 16:40:54Z live, every
    /// `fab work list` after the first waited on this mutex behind a read that walked every room, 16.8 s at p50).
    pub(crate) fn board_within(&self, wait: std::time::Duration) -> Option<std::sync::MutexGuard<'_, Option<board::Resident>>> {
        let until = std::time::Instant::now() + wait;
        loop {
            match self.board.try_lock() {
                Ok(held) => return Some(held),
                Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::sleep(BOARD_POLL.min(left));
            if std::time::Instant::now() >= until {
                return None;
            }
        }
    }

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
            board: Mutex::new(None),
            chat: Box::new(owner::NoChat),
            owner_notifier: None,
            custody_domain: Mutex::new(None),
            custody: Mutex::new(None),
            holder_liveness: None,
            seat_state: None,
            seat_states: None,
            lanes_reader: Mutex::new(None),
            slot_budget_reader: Mutex::new(None),
            plan_answer: Mutex::new(None),
            lane_grader: Mutex::new(None),
            asks_reader: Mutex::new(None),
            pool_reader: Mutex::new(None),
            projections_reader: Mutex::new(None),
            rounds: Mutex::default(),
            preread_compute,
        }
    }

    pub(crate) fn preread_compute(&self) -> Option<&PrereadCompute> {
        self.preread_compute.as_deref()
    }

    /// gen3 fleetd/compose.py:1524-1535: the union warms at start, from its one checkpoint (`Union::read_kept`), on its own
    /// thread, so a start says at once whether it resumed (5775741eaab3) and no first call pays the fold. The cold-start
    /// warmer of [`Tasks::task_union_nonblocking`] is the same thread: whichever comes first starts it, once.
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

    /// Bind Duty 2's seat-domain holder liveness reader for `fab work release <lane> --stale` (gen3 `2bf11eb9244c`).
    pub fn with_holder_liveness(mut self, reader: HolderLiveness) -> Tasks { self.holder_liveness = Some(reader); self }

    /// Bind Duty 2's seat verdict reader for the handoff door (gen3 c03dd95755 `Follow.seat_state`).
    pub fn with_seat_state(mut self, reader: SeatState) -> Tasks { self.seat_state = Some(reader); self }

    /// Bind Duty 2's batch seat verdict reader (`SeatsDuty::verdicts`) so sweeps share ONE process census walk.
    pub fn with_seat_states(mut self, reader: SeatStates) -> Tasks { self.seat_states = Some(reader); self }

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

    /// One pass of the custody-outbox tick (gen3 `queue_pull.py` `recover`), wired into duty 5's clock.
    pub fn custody_outbox_tick(&self) -> Result<Value, String> {
        self.with_custody(|c| c.outbox_tick(clock::now()))
    }

    /// gen3 `queue_pull.pull(limit=n)`, `digest_read` and `projectstate.lead_of`: what duty 10's hourly lead row reads.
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

    /// Bind the seat domain the custody verbs (`q compat fleet run-next|queue-pull|park-handoff|advisor`) read:
    /// the state root's `seats/` records and the chat dir their wake/notice effects post into (gen3
    /// `custody_live.build`'s `seat_domain`). The front's composition calls this; without it every custody verb
    /// answers UNKNOWN naming the missing domain.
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

    /// Bind `fleet plan`'s owner.run answer (gen3 ownerops.py:467): duty 10's `Planner::plan_answer`, bound late by the
    /// front's composition because duty 8 may not depend on duty 10.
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

    /// Bind the lane board's branch-first grading (task/13507, on the read task/13528 built): the ONE extra read `fleet q
    /// lanes` takes, which grades each finished lane's land outcome from its BRANCH. This is a GIT read, not a second
    /// instrument over the `/proc`+transcript table [`Tasks::lanes_reader` owns, so it joins rather than replaces it.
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

    /// Every task record, caught up to the ledger (gen3 the resident's task fold the capacity board reads): duty 10's board
    /// counts each seat's held rows, the project's open ledger and its priorities from it. UNKNOWN when it does not read.
    pub fn rows(&self) -> Result<Vec<Value>, String> {
        self.rows_where(|_| true)
    }

    /// The open records (neither done nor abandoned), in `rows`' order: what the console's Work page and the family-lanes
    /// top holder read. Only these are copied out; most of a live record is closed (079e7cf6 #3: 24,213 rows, ~98% closed,
    /// were cloned whole on every read).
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

    /// Run `f` over the task record, opening it on first use, under the settings that read at this call: a settings.json
    /// edit (`tasks.fab_home` among them) reaches the next operation, as gen3's Follow reads each setting at its use. Settings
    /// that do not read answer UNKNOWN, the record opened or not.
    pub(crate) fn with_record<T>(
        &self,
        f: impl FnOnce(&mut record::Record) -> Result<T, String>,
    ) -> Result<T, String> {
        let settings = settings::Settings::load(&self.root)?;
        self.folds.with_record(&self.root, settings, f)
    }

    /// The task rows gen3's `queue_pull.read_tasks` answers: the routed union over the files `st` names, with the native
    /// record's rows laid over the rows they continue. Err is UNKNOWN, naming why; never an empty population.
    /// The routed union's own rows (gen3 `follow.task_rows` as fleetd/ownerops.py binds it), read on from where the last
    /// read stopped. Err is UNKNOWN, naming why. Its lock is taken before the record's, never inside it (`task_rows`).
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
        // gen3 _archive_legacy_if_needed: the amended row's oldest comments move to a proven archive before its append
        // would pass `tasks.archive_trigger_pct`; an archive that does not prove fails the write.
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
        let view = reader.current(&rows, record);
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

/// The proved caller, as the front's identities name it. No field of a request can name one (gen3 fleetd/ownerops.py).
pub struct Caller<'a> {
    pub principal_id: &'a str,
    /// The seat name the key is enrolled under; None when the key names none (a write then refuses: author UNKNOWN).
    pub name: Option<&'a str>,
    /// The project the key is enrolled in (gen3's native identity scope).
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
        // gen3 compat_verbs._match: `q compat` and the `fleet` product word strip before the verb names.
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

    /// `fab work peek --drop` asks the pane host in effect, which its caller's environment may name or turn off, as gen3 read
    /// it in the caller's own process.
    fn caller_env(&self, request: &serde_json::Map<String, Value>) -> &'static [&'static str] {
        if request.get("op").and_then(Value::as_str) == Some("work.peek") { &[fleetd_seats::host::METAHARNESS_ENV] } else { &[] }
    }

    /// The union's last save at stop, so a restart folds only what the ledgers gained (gen3 `server.on_close(warmup.stop)`).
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
            // gen3 fleetd/workreadops.py: a lease verb reads string args and an absolute cwd, or nothing runs.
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
                // Apply the same half-budget rule to the time actually left before the front's deadline,
                // including any per-op override, so a lock waiter leaves time to reply.
                let left = call.left();
                let wait = st.board.warm_wait.min(left / 2);
                let held = (!left.is_zero()).then(|| self.board_within(wait)).flatten();
                let Some(mut held) = held else {
                    return Ok(answer(verbs::Say::default().fail(1, &board::warming(wait))));
                };
                let resident = held.get_or_insert_with(|| board::Resident::new(&st));
                return Ok(answer(board::list(self, resident, &st, &args, cwd, caller)));
            }
            let state_root = self.custody_domain().map_or_else(|| self.root.clone(), |domain| domain.state_root);
            // A peek's panes are asked under its caller's environment, a release's and a gc's under this front's own, where gen3
            // ran each: no caller turns the census of another seat's room off.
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
        // The commit-citation door asks the caller's own checkout first when it belongs to the row's project (gen3
        // taskverbs.commit_proof `cwd`), so the working directory the client sent rides along.
        let cwd = fields.get("cwd").and_then(Value::as_str);
        match verbs::task_call(self, verb, &args, caller, call.caller, roster, cwd) {
            Ok(say) => Ok(answer(say)),
            Err(verbs::TaskError::Refused(refusal)) => Err(refusal),
            // Gen3 fleetd/ownerops.py: a record that did not read is UNKNOWN, never absent, and the reason rides along.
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
        let held = tasks.board.lock().unwrap();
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
