//! Shared-head batched hunt coordinator (V7.1): combines all open hunts' questions for the same head into one job,
//! picks shared bisection midpoints within each hunt's <= 1 extra step window, and uses `hunts_at_once` as the brake
//! on concurrent head-jobs rather than on open questions.

use super::{held, Board, Cause, Engine, Look, Now, Pace, Said, Seen};
use crate::joined::Confirm;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Danger, Entered, Fault, Landed, Oid, Place, Proof, TestId};
use crate::log::{Entry, Event, Log};
use crate::seams::{Ask, Cure, Enter, For, Lack, Red, Road, Run};
use crate::take_out::{BisectPick, BisectPoint, Made, StillRed, Trees};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::Scope;
use std::time::{Duration, Instant};

enum GateState {
    /// `red_again` is still running; speculative `Event::Answered` rows buffer here and never touch the real log.
    Waiting(Vec<(u64, Event)>),
    /// `red_again` confirmed (`Ok(true)`) and buffered rows have been flushed to the real log.
    Confirmed,
    /// `red_again` passed (`Ok(false)`) or faulted; speculative work must abort and write nothing.
    Cancelled,
}

/// Coordinates a speculative opening round beside `red_again`: nothing is logged or acted on before the second red
/// is in, and if the second box passes every speculative run is called off and discarded.
pub(super) struct SpecGate {
    state: Mutex<GateState>,
    wake: Condvar,
    req_gate: Mutex<(bool, Option<u64>)>,
    armed: AtomicBool,
}

impl SpecGate {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(GateState::Waiting(Vec::new())),
            wake: Condvar::new(),
            req_gate: Mutex::default(),
            armed: AtomicBool::new(true),
        }
    }

    pub(super) fn confirm(&self, log: &dyn Log) -> Result<(), Fault> {
        let mut st = held(&self.state);
        if let GateState::Waiting(buf) = &mut *st {
            let rows = std::mem::take(buf);
            for (at_ms, ev) in rows {
                log.append(at_ms, ev)?;
            }
            *st = GateState::Confirmed;
            self.wake.notify_all();
        }
        Ok(())
    }

    pub(super) fn cancel(&self, broker: &HuntBroker<'_>, test: &TestId) {
        {
            let mut st = held(&self.state);
            *st = GateState::Cancelled;
            self.wake.notify_all();
        }
        let req_id = {
            let mut g = held(&self.req_gate);
            g.0 = true;
            g.1.take()
        };
        if let Some(id) = req_id {
            broker.abort_concrete(id);
        }
        broker.call_off(test);
    }

    pub(super) fn wait_confirmed(&self) -> bool {
        let mut st = held(&self.state);
        while matches!(*st, GateState::Waiting(_)) {
            st = self.wake.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        matches!(*st, GateState::Confirmed)
    }

    pub(super) fn is_confirmed(&self) -> bool {
        matches!(*held(&self.state), GateState::Confirmed)
    }

    pub(super) fn is_cancelled(&self) -> bool {
        matches!(*held(&self.state), GateState::Cancelled)
    }
}

/// Buffers `Event::Answered` rows while `SpecGate` waits for `red_again`, and rejects every read/write once cancelled.
pub(super) struct SpeculativeLog<'a> {
    inner: &'a dyn Log,
    gate: &'a SpecGate,
}

impl<'a> SpeculativeLog<'a> {
    pub(super) fn new(inner: &'a dyn Log, gate: &'a SpecGate) -> Self {
        Self { inner, gate }
    }
}

impl Log for SpeculativeLog<'_> {
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
        {
            let mut st = held(&self.gate.state);
            match &mut *st {
                GateState::Waiting(buf) => {
                    if matches!(event, Event::Answered(_)) {
                        buf.push((at_ms, event));
                        return Ok(0);
                    }
                    return Err(Fault("second red is not in yet".into()));
                }
                GateState::Cancelled => return Err(Fault("second look passed".into())),
                GateState::Confirmed => {}
            }
        }
        self.inner.append(at_ms, event)
    }

    fn append_all(&self, at_ms: u64, events: Vec<Event>) -> Result<(), Fault> {
        {
            let mut st = held(&self.gate.state);
            match &mut *st {
                GateState::Waiting(buf) => {
                    if events.iter().all(|e| matches!(e, Event::Answered(_))) {
                        for e in events {
                            buf.push((at_ms, e));
                        }
                        return Ok(());
                    }
                    return Err(Fault("second red is not in yet".into()));
                }
                GateState::Cancelled => return Err(Fault("second look passed".into())),
                GateState::Confirmed => {}
            }
        }
        self.inner.append_all(at_ms, events)
    }

    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        if self.gate.is_cancelled() {
            return Err(Fault("second look passed".into()));
        }
        self.inner.after(seq, limit)
    }
}

/// Safety valve: if one hunt does unusually slow local work while others wait with a free job slot, dispatch anyway
/// after this long so the broker can never starve. Normal local work finishes in microseconds (`thinking == 0`).
const COALESCE_MAX: Duration = Duration::from_secs(5);

/// Priority of a concrete request:
/// - `MainFirst` runs first so cured reds drop out in one shared job.
/// - `RedAgain` runs next (solo) so all surviving reds clear the second-box check together.
/// - `SearchOpen` (non-solo opening search checks) runs before `Bisect` so all reds finish `head`/`last_green`
///   screening and enter bisection as one shared wave.
/// - `Normal` runs shared bisection and solo confirmation proofs.
///
/// It says who gets a free place, and holds no place back: a job of any kind runs beside those that go before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Priority {
    Normal = 0,
    SearchOpen = 1,
    RedAgain = 2,
    MainFirst = 3,
}

/// A head, and each landing that is away from it.
type Away = (Oid, Vec<(Oid, Oid)>);

/// Memoizes pure `Trees::without(head, out)` results that yield `Made::Place` across concurrent hunts so multiple
/// reds confirming the same culprit get the exact same `Place` commit OID and share one confirm job.
/// What is away is told by commit and parent: a landing with another parent takes back only a part of the change.
pub(super) struct SharedTrees<'a> {
    inner: &'a dyn Trees,
    cache: Mutex<BTreeMap<Away, Place>>,
    with_cache: Mutex<BTreeMap<(Oid, Oid, Oid), Place>>,
}

impl<'a> SharedTrees<'a> {
    pub(super) fn new(inner: &'a dyn Trees) -> Self {
        Self { inner, cache: Mutex::default(), with_cache: Mutex::default() }
    }
}

impl Trees for SharedTrees<'_> {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        self.inner.place(commit)
    }

    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        let key = (head.commit.clone(), out.iter().map(|l| (l.place.commit.clone(), l.place.parent.clone())).collect());
        if let Some(place) = held(&self.cache).get(&key).cloned() {
            return Ok(Made::Place(place));
        }
        let made = self.inner.without(head, out)?;
        if let Made::Place(ref place) = made {
            held(&self.cache).insert(key, place.clone());
        }
        Ok(made)
    }

    fn with(&self, older: &Place, one: &Landed) -> Result<Made, Fault> {
        let key = (older.commit.clone(), one.place.commit.clone(), one.place.parent.clone());
        if let Some(place) = held(&self.with_cache).get(&key).cloned() {
            return Ok(Made::Place(place));
        }
        let made = self.inner.with(older, one)?;
        if let Made::Place(ref place) = made {
            held(&self.with_cache).insert(key, place.clone());
        }
        Ok(made)
    }

    fn tests_alone(&self, one: &Landed, tests_at: &[String]) -> Result<Option<Place>, Fault> {
        self.inner.tests_alone(one, tests_at)
    }

    fn only_tests(&self, one: &Landed, tests_at: &[String]) -> Result<bool, Fault> {
        self.inner.only_tests(one, tests_at)
    }

    fn lines(&self, change: &Landed) -> Option<String> {
        self.inner.lines(change)
    }

    fn born(&self, came: &[Landed], test: &TestId) -> Option<usize> {
        self.inner.born(came, test)
    }
}

enum SlotState {
    Pending,
    /// A parent's last repeat waits for the first job's box, not for the trial.
    After(usize),
    Elsewhere(String),
    InFlight,
    Done,
}

impl SlotState {
    fn pending(&self) -> bool {
        matches!(self, Self::Pending | Self::Elsewhere(_))
    }
}

enum ConcreteMsg {
    Batch(Vec<(usize, Proof)>),
    Done,
    Aborted,
}

type BisectReady = (Sender<Vec<(usize, Proof)>>, Vec<(usize, Proof)>);

struct ConcreteSlot {
    ask: Ask,
    state: SlotState,
    /// Must run alone (only this single `Check` in the head-job, never coalesced with another test).
    solo: bool,
    /// Already retried solo once after a batched `NotAnswered` (prevents retry loops).
    retried_solo: bool,
}

struct ConcreteReq {
    priority: Priority,
    not_on: BTreeSet<String>,
    slots: Vec<ConcreteSlot>,
    stream: Sender<ConcreteMsg>,
}

struct BisectReq {
    test: TestId,
    wall_ms: u64,
    candidates: Vec<BisectPoint>,
    wake: Sender<Vec<(usize, Proof)>>,
}

struct BisectSoloRetry {
    req_id: u64,
    test: TestId,
    place: Place,
    wall_ms: u64,
    point_idx: usize,
    wake: Sender<Vec<(usize, Proof)>>,
}

enum Claim {
    Concrete { req_id: u64, slot_idx: usize },
    /// The ask of one that follows a hunt ([Group]), on a head that the hunt asks.
    Follower,
    Bisect {
        req_id: u64,
        test: TestId,
        place: Place,
        wall_ms: u64,
        point_idx: usize,
        wake: Sender<Vec<(usize, Proof)>>,
        retried_solo: bool,
    },
}

struct HeadJob {
    place: Place,
    not_on: BTreeSet<String>,
    asks: Vec<Ask>,
    claims: Vec<Claim>,
    /// A look at main is in it: it takes no search place.
    look: bool,
    /// Slots that ask what the look at main asks in this job, with the place of that ask: one run answers both. The runner
    /// would take two for two repeats, one after the other, and the look would wait for the round it goes beside.
    twins: Vec<(Claim, usize)>,
    off: Arc<AtomicBool>,
}

/// Reds that look like one cause, and the one hunt for them. The others are asked on every head that its search asks, in the
/// same job. One that answers otherwise there has another cause: it leaves at once, with those that answered as it did, as a
/// group with a hunt of its own.
pub(super) struct Group {
    pub cause: Cause,
    /// What its lead was red for, where each test says its own.
    pub said: Option<Said>,
    pub lead: TestId,
    /// The log number when its hunt began. None: it has yet to begin.
    pub since: Option<u64>,
    /// Heads where the search and those that follow it said the same.
    pub agreed: usize,
    /// Those that follow. True: they have answered on every head that the search asked.
    pub with: BTreeMap<TestId, bool>,
}

impl Group {
    /// Whether this red, not hunted by itself, is one of these groups' or joins one. Reds first seen at one head that say
    /// the same are one red, and so are those of one [Cause] whatever they say: one front that does not start is told by its
    /// tests in dozens of ways. The hunt asks each of its group, and one that answers otherwise leaves it.
    pub(super) fn follows(groups: &mut [Group], test: &TestId, cause: &Cause, said: Option<&Said>, may_join: bool) -> bool {
        if let Some(g) = groups.iter().find(|g| g.lead == *test || g.with.contains_key(test)) {
            return g.lead != *test;
        }
        let like = groups.iter_mut().find(|g| may_join && (said.is_some() && g.said.as_ref() == said || g.cause == *cause));
        like.map(|g| g.with.insert(test.clone(), g.agreed == 0)).is_some()
    }
}

struct RunningJob {
    tests: BTreeSet<TestId>,
    reqs: BTreeSet<u64>,
    has_bisect: bool,
    look: bool,
    cancelling: bool,
    off: Arc<AtomicBool>,
}

fn mark_off(rj: &mut RunningJob, cancelling: &mut usize) {
    rj.off.store(true, Ordering::SeqCst);
    if !rj.look && !rj.cancelling {
        rj.cancelling = true;
        *cancelling += 1;
    }
}

#[derive(Default)]
struct State {
    groups: Vec<Group>,
    /// What tests said as followers. Their own hunts ask these heads no more.
    answers: BTreeMap<TestId, BTreeMap<Oid, Proof>>,
    next_id: u64,
    /// Active hunt participants currently executing local compute (not blocked on broker or external I/O).
    thinking: usize,
    /// Head-jobs currently running on `engine.shop`.
    in_flight: usize,
    /// Those of them with a look at main in them. They take no search place: `max_jobs` (`hunts_at_once`) bounds the others.
    looking: usize,
    /// Non-look jobs already called off and winding down: they do not hold search places back from the next round.
    cancelling: usize,
    in_flight_commits: BTreeMap<Oid, usize>,
    concrete: BTreeMap<u64, ConcreteReq>,
    bisect: BTreeMap<u64, BisectReq>,
    /// Individual bisection asks re-queued solo after a multi-test batched job returned `NotAnswered`.
    bisect_solo: VecDeque<BisectSoloRetry>,
    /// Tests quarantined to solo execution after producing `NotAnswered`; cleared once a solo run gives a real answer.
    solo_tests: BTreeSet<TestId>,
    /// Reds that a hunt is at, and that have closed since.
    closed: BTreeSet<TestId>,
    /// Reds whose look said, while a round of theirs was out, that the search is over ([HuntBroker::call_off]).
    off: BTreeSet<TestId>,
    /// The jobs that run: the tests and concrete requests waiting on each, and what calls it off.
    running: Vec<RunningJob>,
    stopped: bool,
}

impl State {
    /// The search of `lead` has this answer. Those that follow it and say otherwise there leave it, together. One that gives no
    /// answer even alone leads nobody.
    fn searched(&mut self, lead: &TestId, proof: &Proof, alone: bool) -> bool {
        let Some(group) = self.groups.iter_mut().find(|g| g.lead == *lead) else { return false };
        let mut leave = BTreeMap::new();
        if matches!(proof.answer, Answer::NotAnswered(_)) {
            if alone {
                leave = std::mem::take(&mut group.with);
            }
        } else {
            for (test, whole) in &mut group.with {
                match self.answers.get(test).and_then(|a| a.get(&proof.place.commit)) {
                    None => *whole = false,
                    Some(p) if p.answer != proof.answer => drop(leave.insert(test.clone(), *whole)),
                    Some(_) => {}
                }
            }
            group.with.retain(|t, _| !leave.contains_key(t));
            group.agreed += 1;
        }
        let Some((lead, _)) = leave.pop_first() else { return false };
        let (cause, agreed) = (group.cause.clone(), group.agreed);
        // What its new lead says is not known here.
        self.groups.push(Group { cause, said: None, lead, since: None, agreed, with: leave });
        true
    }

    /// Something waits that may start now. A look holds no search back, and no search holds it back; as many looks again as
    /// there are search places run at the most.
    fn can_start(&self, places: usize) -> bool {
        let pending = |look: bool| self.concrete.values().any(|r| (r.priority == Priority::MainFirst) == look && r.slots.iter().any(|s| s.state.pending()));
        let search = self.in_flight.saturating_sub(self.looking + self.cancelling) < places
            && (!self.bisect_solo.is_empty() || !self.bisect.is_empty() || pending(false));
        search || self.looking < places && pending(true)
    }
}

fn check_test(check: &Check) -> Option<&TestId> {
    match check {
        Check::Test(t) => Some(t),
        _ => None,
    }
}

fn is_solo_slot(slot: &ConcreteSlot, solo_tests: &BTreeSet<TestId>) -> bool {
    slot.solo || check_test(&slot.ask.check).is_some_and(|t| solo_tests.contains(t))
}

/// Shared-head hunt broker. Owned by `Engine::hunts` for the lifetime of its scoped worker pool.
pub(super) struct HuntBroker<'a> {
    engine: &'a Engine<'a>,
    board: &'a Board,
    max_jobs: usize,
    state: Mutex<State>,
    wake: Condvar,
}

/// RAII token tracking one active hunt participant in `State::thinking`. Dropping it (even on panic) decrements
/// `thinking` and wakes the dispatcher so no panic can ever stall other hunts.
pub(super) struct Participant<'a> {
    broker: &'a HuntBroker<'a>,
    thinking: bool,
}

impl<'a> Participant<'a> {
    /// Temporarily detaches from `thinking` while performing external I/O outside the broker (`types.run`,
    /// `shop.list`, `enter.undo_at`, `with_those_on_it`, `follow`) so other hunts never wait on it.
    pub(super) fn away<T>(&self, work: impl FnOnce() -> T) -> T {
        self.broker.leave_thinking();
        let _rejoin = Rejoin(self.broker);
        work()
    }
}

impl Drop for Participant<'_> {
    fn drop(&mut self) {
        if self.thinking {
            self.thinking = false;
            self.broker.leave_thinking();
        }
    }
}

struct Rejoin<'a>(&'a HuntBroker<'a>);
impl Drop for Rejoin<'_> {
    fn drop(&mut self) {
        self.0.enter_thinking();
    }
}

/// RAII guard ensuring `HuntBroker::stop()` runs on any exit from `Engine::hunts` so scoped threads never hang.
pub(super) struct StopOnDrop<'a>(pub(super) &'a HuntBroker<'a>);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl<'a> HuntBroker<'a> {
    pub(super) fn new(engine: &'a Engine<'a>, board: &'a Board, max_jobs: usize) -> Self {
        Self { engine, board, max_jobs: max_jobs.max(1), state: Mutex::default(), wake: Condvar::new() }
    }

    /// Registers `count` participants BEFORE spawning their threads so the broker waits for the whole batch to
    /// submit their first requests instead of racing ahead with the first thread alone.
    pub(super) fn register(&self, count: usize) -> Vec<Participant<'_>> {
        if count == 0 {
            return Vec::new();
        }
        held(&self.state).thinking += count;
        (0..count).map(|_| Participant { broker: self, thinking: true }).collect()
    }

    fn enter_thinking(&self) {
        held(&self.state).thinking += 1;
    }

    fn leave_thinking(&self) {
        let mut st = held(&self.state);
        st.thinking = st.thinking.saturating_sub(1);
        if st.thinking == 0 {
            self.wake.notify_all();
        }
    }

    pub(super) fn is_stopped(&self) -> bool {
        held(&self.state).stopped
    }

    pub(super) fn stop(&self) {
        self.stop_with("the engine is ending");
    }

    fn stop_with(&self, why: &str) {
        let mut st = held(&self.state);
        st.stopped = true;
        let concrete = std::mem::take(&mut st.concrete);
        let bisect = std::mem::take(&mut st.bisect);
        let bisect_solo = std::mem::take(&mut st.bisect_solo);
        let woken = concrete.len() + bisect.len() + bisect_solo.len();
        st.thinking += woken;
        let _ = why;
        // Return empty proof slices when the broker stops so callers abort with a fault rather than recording a
        // synthetic `Ending::NoAnswer` into the log on engine shutdown.
        for (_, req) in concrete {
            let _ = req.stream.send(ConcreteMsg::Aborted);
        }
        drop(st);
        for (_, req) in bisect {
            let _ = req.wake.send(Vec::new());
        }
        for retry in bisect_solo {
            let _ = retry.wake.send(Vec::new());
        }
        self.wake.notify_all();
    }

    /// The hunts for these reds end: their reds have closed. Nothing more is begun for them, and what waits for a job is
    /// given back unanswered. A job that runs is heard out, and its answers are logged.
    ///
    /// The last point where such a hunt stops is its last ask before `Blame::take_out`. A proof is followed by the look at the
    /// newest head, which is `MainFirst` and is never refused, and by the take-out, which asks nothing: no change is left
    /// half way out.
    pub(super) fn close(&self, closed: BTreeSet<TestId>) {
        let mut st = held(&self.state);
        st.closed = closed;
        Self::give_back(&mut st);
    }

    /// Closes this red immediately and calls off any in-flight non-look hunt jobs that serve only closed/off reds.
    pub(super) fn close_and_call_off(&self, test: &TestId) {
        let mut st = held(&self.state);
        st.closed.insert(test.clone());
        Self::give_back(&mut st);
        let State { running, closed, off, cancelling, .. } = &mut *st;
        for rj in running.iter_mut() {
            if !rj.look && !rj.tests.is_empty() && rj.tests.iter().all(|t| closed.contains(t) || off.contains(t)) {
                mark_off(rj, cancelling);
            }
        }
        self.wake.notify_all();
    }

    /// The look beside a round of this red's says that its search is over: what of it waits for a job is given back, a job
    /// that no other hunt waits for is called off ([Run::run_until]), and until [Self::call_on] nothing more is begun.
    pub(super) fn call_off(&self, test: &TestId) {
        let mut st = held(&self.state);
        st.off.insert(test.clone());
        Self::give_back(&mut st);
        let State { running, off, cancelling, .. } = &mut *st;
        for rj in running.iter_mut() {
            if !rj.look && rj.tests.iter().all(|t| off.contains(t)) {
                mark_off(rj, cancelling);
            }
        }
        self.wake.notify_all();
    }

    pub(super) fn call_on(&self, test: &TestId) {
        held(&self.state).off.remove(test);
    }

    /// Clears a test's closed mark once its active hunt has ended, so post-hunt confirmation work is not aborted by a stale close.
    pub(super) fn reopen(&self, test: &TestId) {
        held(&self.state).closed.remove(test);
    }

    /// The caller decided early or a concurrent look called it off. Stop jobs serving no other request or probe.
    pub(super) fn abort_concrete(&self, req_id: u64) {
        let mut st = held(&self.state);
        if let Some(req) = st.concrete.remove(&req_id) {
            st.thinking += 1;
            let _ = req.stream.send(ConcreteMsg::Aborted);
        }
        let State { running, cancelling, .. } = &mut *st;
        for rj in running.iter_mut() {
            if rj.reqs.remove(&req_id) && rj.reqs.is_empty() && !rj.has_bisect {
                mark_off(rj, cancelling);
            }
        }
        self.wake.notify_all();
    }

    /// What waits for a job and is of a red that needs none any more goes back unanswered.
    fn give_back(st: &mut State) {
        let State { concrete, bisect, bisect_solo, closed, off, thinking, .. } = st;
        let done = |t: &TestId| closed.contains(t) || off.contains(t);
        let waits = |s: &ConcreteSlot| (s.state.pending() || matches!(s.state, SlotState::After(_))) && check_test(&s.ask.check).is_some_and(done);
        let ids: Vec<u64> = concrete.iter().filter(|(_, r)| r.priority != Priority::MainFirst && r.slots.iter().all(waits)).map(|(&id, _)| id).collect();
        for req in ids.iter().filter_map(|id| concrete.remove(id)) {
            *thinking += 1;
            let _ = req.stream.send(ConcreteMsg::Aborted);
        }
        let ids: Vec<u64> = bisect.iter().filter(|(_, r)| done(&r.test)).map(|(&id, _)| id).collect();
        for req in ids.iter().filter_map(|id| bisect.remove(id)) {
            *thinking += 1;
            let _ = req.wake.send(Vec::new());
        }
        let (gone, stay): (VecDeque<_>, VecDeque<_>) = std::mem::take(bisect_solo).into_iter().partition(|r| done(&r.test));
        *bisect_solo = stay;
        for retry in gone {
            *thinking += 1;
            let _ = retry.wake.send(Vec::new());
        }
    }

    /// The groups of reds, for the engine that begins and ends their hunts.
    pub(super) fn groups<T>(&self, work: impl FnOnce(&mut Vec<Group>) -> T) -> T {
        work(&mut held(&self.state).groups)
    }

    /// What was said as a follower counts for the hunt that comes after it, and no longer than the red is open.
    pub(super) fn forget(&self, but: impl Fn(&TestId) -> bool) {
        held(&self.state).answers.retain(|t, _| but(t));
    }

    /// What it said as a follower. Those that follow it now are held against that too.
    fn answer(&self, test: &TestId, commit: &Oid) -> Option<Proof> {
        let mut st = held(&self.state);
        let proof = st.answers.get(test)?.get(commit)?.clone();
        if st.searched(test, &proof, false) {
            self.board.hunts_nudge.store(true, Ordering::SeqCst);
        }
        Some(proof)
    }

    /// What a follower said on this commit, if anything.
    pub(super) fn answered(&self, test: &TestId, commit: &Oid) -> Option<Answer> {
        held(&self.state).answers.get(test)?.get(commit).map(|p| p.answer.clone())
    }

    pub(super) fn is_closed(&self, test: &TestId) -> bool {
        held(&self.state).closed.contains(test)
    }

    /// Submits a concrete batch of test asks (with optional `not_on` box exclusion) and blocks until all asks have
    /// been answered. When `solo` is true, each ask runs alone (never coalesced with another test in the same job).
    /// Returns an empty vector if the broker stopped (engine shutdown/dispatcher exit) so no synthetic `NoAnswer`
    /// is recorded, and for the asks of a closed red, but for a look at the newest head.
    pub(super) fn run_concrete(&self, asks: &[Ask], not_on: &BTreeSet<String>, priority: Priority, solo: bool) -> Vec<Proof> {
        self.run_concrete_gated(asks, not_on, priority, solo, None)
    }

    /// Two runs of the same looks, each alone in a job of its own, asked side by side: the second counts only after a pass of
    /// the first, so it is called off where the first has none.
    pub(super) fn run_both(&self, asks: &[Ask]) -> (Vec<Proof>, Vec<Proof>) {
        let gate: Mutex<(bool, Option<u64>)> = Mutex::default();
        let run = |gate: Option<&Mutex<(bool, Option<u64>)>>| self.run_concrete_gated(asks, &BTreeSet::new(), Priority::MainFirst, true, gate);
        // Its own place among those that think, taken before either is sent.
        let place = self.register(1);
        std::thread::scope(|s| {
            let second = s.spawn(|| {
                let _place = place;
                run(Some(&gate))
            });
            let first = run(None);
            if !first.iter().any(|p| p.answer == Answer::Passed) {
                let id = {
                    let mut g = held(&gate);
                    g.0 = true;
                    g.1.take()
                };
                if let Some(id) = id {
                    self.abort_concrete(id);
                }
            }
            (first, second.join().unwrap_or_default())
        })
    }

    pub(super) fn run_concrete_gated(
        &self,
        asks: &[Ask],
        not_on: &BTreeSet<String>,
        priority: Priority,
        solo: bool,
        gate: Option<&Mutex<(bool, Option<u64>)>>,
    ) -> Vec<Proof> {
        if asks.is_empty() {
            return Vec::new();
        }
        let collected: Mutex<Vec<Option<Proof>>> = Mutex::new(vec![None; asks.len()]);
        let ok = self.run_concrete_each(asks, not_on, priority, solo, gate, &BTreeMap::new(), &|batch| {
            let mut out = held(&collected);
            for (idx, proof) in batch {
                if let Some(slot) = out.get_mut(idx) {
                    *slot = Some(proof);
                }
            }
            true
        });
        if !ok {
            return Vec::new();
        }
        let now = self.engine.time.now_ms();
        collected
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .zip(asks)
            .map(|(p, ask)| p.unwrap_or_else(|| no_answer(ask, "missing proof after completion", now)))
            .collect()
    }

    /// Streams each finished head-job's `(slot_idx, Proof)` answers to `said` as soon as that job ends rather than
    /// waiting for all commits in `asks` to finish. If `said` returns `false`, remaining pending and in-flight jobs
    /// belonging only to this request are called off immediately and this returns `true`. Returns `false` if the
    /// broker stopped, the red closed, or an external `call_off`/gate aborted the request.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_concrete_each(
        &self,
        asks: &[Ask],
        not_on: &BTreeSet<String>,
        priority: Priority,
        solo: bool,
        gate: Option<&Mutex<(bool, Option<u64>)>>,
        split: &BTreeMap<usize, usize>,
        said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync),
    ) -> bool {
        if asks.is_empty() {
            return true;
        }
        let (tx, rx) = channel();
        let id = {
            let mut gate_guard = gate.map(held);
            if gate_guard.as_ref().is_some_and(|g| g.0) {
                return false;
            }
            let mut st = held(&self.state);
            let closed = |a: &Ask| check_test(&a.check).is_some_and(|t| st.closed.contains(t) || st.off.contains(t));
            if st.stopped || priority != Priority::MainFirst && asks.iter().all(closed) {
                return false;
            }
            st.next_id += 1;
            let id = st.next_id;
            let slots = asks
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, ask)| {
                    let state = match split.get(&i) {
                        Some(&first) if solo && first < i && asks[first] == ask => SlotState::After(first),
                        _ => SlotState::Pending,
                    };
                    ConcreteSlot { ask, state, solo, retried_solo: false }
                })
                .collect();
            st.concrete.insert(id, ConcreteReq { priority, not_on: not_on.clone(), slots, stream: tx });
            st.thinking = st.thinking.saturating_sub(1);
            if let Some(g) = gate_guard.as_mut() {
                g.1 = Some(id);
            }
            self.wake.notify_all();
            id
        };
        let mut ok = true;
        while let Ok(msg) = rx.recv() {
            match msg {
                ConcreteMsg::Batch(batch) => {
                    if !said(batch) {
                        self.abort_concrete(id);
                        return true;
                    }
                }
                ConcreteMsg::Done => return true,
                ConcreteMsg::Aborted => {
                    ok = false;
                    break;
                }
            }
        }
        // Unexpected channel drop (or abort): ensure `thinking` stays balanced if the request was not removed.
        let mut st = held(&self.state);
        if st.concrete.remove(&id).is_some() {
            st.thinking += 1;
        }
        ok
    }

    /// Submits a flexible bisection probe window and blocks until one shared head from `candidates` is answered.
    /// Returns `Err(Fault)` when the broker stops so engine shutdown never writes an open `NoAnswer` hunt row.
    pub(super) fn run_bisect(&self, test: &TestId, wall_ms: u64, candidates: Vec<BisectPoint>) -> Result<Vec<(usize, Proof)>, Fault> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let (tx, rx) = channel();
        {
            let mut st = held(&self.state);
            if st.stopped {
                return Err(Fault("the engine is ending".into()));
            }
            if st.closed.contains(test) || st.off.contains(test) {
                return Err(Fault("its red has closed".into()));
            }
            st.next_id += 1;
            let id = st.next_id;
            st.bisect.insert(id, BisectReq { test: test.clone(), wall_ms, candidates, wake: tx });
            st.thinking = st.thinking.saturating_sub(1);
            self.wake.notify_all();
        }
        match rx.recv() {
            Ok(res) if res.is_empty() => Err(Fault("the engine is ending, or its red has closed".into())),
            Ok(res) => Ok(res),
            Err(_) => {
                self.enter_thinking();
                Err(Fault("the hunt broker ended".into()))
            }
        }
    }

    /// Dispatcher loop: waits until a job slot is free and all active participants have submitted (`thinking == 0`),
    /// then picks the highest-leverage shared head-job(s) up to `max_jobs` (`hunts_at_once`).
    /// Protected by `catch_unwind` + RAII cleanup so an unexpected panic wakes all waiting hunts instead of deadlocking.
    pub(super) fn dispatch_loop<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        struct DispatchGuard<'a>(&'a HuntBroker<'a>);
        impl Drop for DispatchGuard<'_> {
            fn drop(&mut self) {
                self.0.stop_with("the hunt dispatcher ended");
            }
        }
        let _guard = DispatchGuard(self);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| self.dispatch_inner(scope))) {
            let msg = panic_message(&*payload);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                (self.engine.say)(&format!("the hunt dispatcher ended in a panic: {msg}"));
            }));
        }
    }

    fn dispatch_inner<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        let mut waiting_since: Option<Instant> = None;
        loop {
            let mut jobs = Vec::new();
            {
                let mut st = held(&self.state);
                loop {
                    if st.stopped {
                        return;
                    }
                    let can_start = st.can_start(self.max_jobs);
                    if can_start && st.thinking == 0 {
                        waiting_since = None;
                        break;
                    }
                    if can_start && st.thinking > 0 {
                        let since = *waiting_since.get_or_insert_with(Instant::now);
                        let left = COALESCE_MAX.saturating_sub(since.elapsed());
                        if left.is_zero() {
                            waiting_since = None;
                            break;
                        }
                        st = self.wake.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
                    } else {
                        waiting_since = None;
                        st = self.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                }
                while st.can_start(self.max_jobs) {
                    let looks_only = st.in_flight.saturating_sub(st.looking + st.cancelling) >= self.max_jobs;
                    let looks_full = st.looking >= self.max_jobs;
                    let Some(job) = pick_next_job(&mut st, looks_only, looks_full) else { break };
                    let waiting = job.claims.iter().zip(&job.asks).filter(|(c, _)| !matches!(c, Claim::Follower));
                    let tests: BTreeSet<TestId> = waiting.filter_map(|(_, a)| check_test(&a.check).cloned()).collect();
                    let mut reqs = BTreeSet::new();
                    let mut has_bisect = false;
                    for claim in job.claims.iter().chain(job.twins.iter().map(|(c, _)| c)) {
                        match claim {
                            Claim::Concrete { req_id, .. } => {
                                reqs.insert(*req_id);
                            }
                            Claim::Bisect { .. } => has_bisect = true,
                            Claim::Follower => {}
                        }
                    }
                    let already_off = !job.look && !tests.is_empty() && tests.iter().all(|t| st.off.contains(t));
                    job.off.store(already_off, Ordering::SeqCst);
                    let cancelling = already_off && !job.look;
                    if cancelling {
                        st.cancelling += 1;
                    }
                    st.running.push(RunningJob { tests, reqs, has_bisect, look: job.look, cancelling, off: job.off.clone() });
                    jobs.push(job);
                }
            }
            for job in jobs {
                scope.spawn(move || self.execute_job(job));
            }
        }
    }

    fn execute_job(&self, job: HeadJob) {
        struct JobGuard<'a> {
            broker: &'a HuntBroker<'a>,
            job: Option<HeadJob>,
        }
        impl Drop for JobGuard<'_> {
            fn drop(&mut self) {
                if let Some(job) = self.job.take() {
                    let now = catch_unwind(AssertUnwindSafe(|| self.broker.engine.time.now_ms())).unwrap_or(0);
                    self.broker.finish_job(job, Vec::new(), now);
                }
            }
        }

        let mut guard = JobGuard { broker: self, job: Some(job) };
        let (raw, now) = match catch_unwind(AssertUnwindSafe(|| {
            let job = guard.job.as_ref().expect("job present before finish");
            let seen = Seen { engine: self.engine, waits: &self.board.waits };
            let raw = seen.run_until(&job.asks, &job.not_on, &job.off);
            let now = self.engine.time.now_ms();
            (raw, now)
        })) {
            Ok(res) => res,
            Err(payload) => {
                let commit = guard.job.as_ref().map(|j| j.place.commit.to_string()).unwrap_or_default();
                let msg = panic_message(&*payload);
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    (self.engine.say)(&format!("the hunt job at {commit} ended in a panic: {msg}"));
                }));
                let now = catch_unwind(AssertUnwindSafe(|| self.engine.time.now_ms())).unwrap_or(0);
                (Vec::new(), now)
            }
        };
        if let Some(job) = guard.job.take() {
            self.finish_job(job, raw, now);
        }
    }

    fn finish_job(&self, job: HeadJob, raw: Vec<Proof>, now: u64) {
        self.finish_job_then(job, raw, now, || {});
    }

    fn finish_job_then(&self, mut job: HeadJob, raw: Vec<Proof>, now: u64, after_unlock: impl FnOnce()) {
        let mut matched = match_proofs(&job.asks, raw, now);
        for (claim, i) in std::mem::take(&mut job.twins) {
            job.asks.push(job.asks[i].clone());
            matched.push(matched[i].clone());
            job.claims.push(claim);
        }
        let multi_test = job.asks.iter().filter_map(|a| check_test(&a.check)).collect::<BTreeSet<_>>().len() > 1;

        let mut bisect_ready: Vec<BisectReady> = Vec::new();
        {
            let mut st = held(&self.state);
            let mut was_cancelling = false;
            if let Some(pos) = st.running.iter().position(|rj| Arc::ptr_eq(&rj.off, &job.off)) {
                was_cancelling = st.running.swap_remove(pos).cancelling;
            }
            st.in_flight = st.in_flight.saturating_sub(1);
            st.looking -= usize::from(job.look);
            if was_cancelling {
                st.cancelling = st.cancelling.saturating_sub(1);
            }
            let off = job.off.load(Ordering::SeqCst);
            if let Some(n) = st.in_flight_commits.get_mut(&job.place.commit) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    st.in_flight_commits.remove(&job.place.commit);
                }
            }
            // A job called off counts as no answer and no red: never store follower answers, quarantine, or log it.
            if !st.stopped && !off {
                // Before the search reads its own answer, so that who leaves is told by all of this job.
                for ((claim, ask), proof) in job.claims.iter().zip(&job.asks).zip(&matched) {
                    if let (Claim::Follower, Some(t), Answer::Passed | Answer::Failed) = (claim, check_test(&ask.check), &proof.answer) {
                        st.answers.entry(t.clone()).or_default().insert(ask.place.commit.clone(), proof.clone());
                    }
                }
            }
            let mut concrete_batches: BTreeMap<u64, Vec<(usize, Proof)>> = BTreeMap::new();
            let mut woken = 0usize;
            for ((claim, ask), proof) in job.claims.into_iter().zip(job.asks).zip(matched) {
                if st.stopped || off {
                    // Engine is stopping, or the job was called off: wake still-waiting callers with Aborted so no synthetic
                    // `NoAnswer` or red lands in the log.
                    match claim {
                        Claim::Concrete { req_id, .. } => {
                            if let Some(req) = st.concrete.remove(&req_id) {
                                woken += 1;
                                let _ = req.stream.send(ConcreteMsg::Aborted);
                            }
                        }
                        Claim::Bisect { wake, .. } => {
                            woken += 1;
                            bisect_ready.push((wake, Vec::new()));
                        }
                        Claim::Follower => {}
                    }
                    continue;
                }
                // Skip claims for concrete requests that already decided early and cancelled.
                if let Claim::Concrete { req_id, .. } = &claim {
                    if !st.concrete.contains_key(req_id) {
                        continue;
                    }
                }
                let not_answered = matches!(proof.answer, Answer::NotAnswered(_));
                if not_answered {
                    if let Some(t) = check_test(&ask.check) {
                        st.solo_tests.insert(t.clone());
                    }
                } else if !multi_test {
                    // A real answer (`Passed` or `Failed`) while running alone un-quarantines a healthy test.
                    if let Some(t) = check_test(&ask.check) {
                        st.solo_tests.remove(t);
                    }
                }
                // Of a search, and no look at main or proof of one red alone.
                let search = match claim {
                    Claim::Concrete { req_id, slot_idx } => st.concrete.get(&req_id).is_some_and(|r| r.priority == Priority::Normal && r.slots.get(slot_idx).is_some_and(|s| !s.solo || s.retried_solo)),
                    Claim::Bisect { .. } => true,
                    Claim::Follower => false,
                };
                if let Some(t) = check_test(&ask.check).filter(|_| search) {
                    if st.searched(t, &proof, !multi_test) {
                        self.board.hunts_nudge.store(true, Ordering::SeqCst);
                    }
                }
                match claim {
                    Claim::Follower => {}
                    Claim::Concrete { req_id, slot_idx } => {
                        if let Some(req) = st.concrete.get_mut(&req_id) {
                            if let Some(slot) = req.slots.get_mut(slot_idx) {
                                if not_answered && multi_test && !slot.retried_solo {
                                    slot.solo = true;
                                    slot.retried_solo = true;
                                    slot.state = SlotState::Pending;
                                } else {
                                    slot.state = SlotState::Done;
                                    concrete_batches.entry(req_id).or_default().push((slot_idx, proof));
                                }
                            }
                        }
                    }
                    Claim::Bisect { req_id, test, place, wall_ms, point_idx, wake, retried_solo } => {
                        if not_answered && multi_test && !retried_solo {
                            st.bisect_solo.push_back(BisectSoloRetry { req_id, test, place, wall_ms, point_idx, wake });
                        } else {
                            woken += 1;
                            bisect_ready.push((wake, vec![(point_idx, proof)]));
                        }
                    }
                }
            }
            // Publish under the same lock as SlotState::Done: the last worker must not send Done ahead of
            // another worker's batch. The channel is unbounded; only its receiver runs the caller's callback.
            for (req_id, batch) in concrete_batches {
                let Some(req) = st.concrete.get_mut(&req_id) else { continue };
                for slot in &mut req.slots {
                    if let SlotState::After(first) = slot.state {
                        if let Some((_, p)) = batch.iter().find(|(i, _)| *i == first) {
                            slot.state = match crate::take_out::box_of(&p.runner) {
                                Some(on) => SlotState::Elsewhere(on.to_owned()),
                                None => SlotState::Pending,
                            };
                        }
                    }
                }
                let _ = req.stream.send(ConcreteMsg::Batch(batch));
                if req.slots.iter().all(|s| matches!(s.state, SlotState::Done)) {
                    let _ = req.stream.send(ConcreteMsg::Done);
                    st.concrete.remove(&req_id);
                    woken += 1;
                }
            }
            // Account for every woken hunt before the dispatcher can reacquire the lock.
            st.thinking += woken;
            self.wake.notify_all();
        }
        after_unlock();
        for (wake, res) in bisect_ready {
            let _ = wake.send(res);
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return s;
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.as_str();
    }
    "unknown panic payload"
}

/// Defensively matches returned proofs to asked items by `(place, check)` in FIFO order.
/// Any ask omitted by the runner (or whose proof does not match) becomes `Answer::NotAnswered` — never green or red.
pub(super) fn match_proofs(asks: &[Ask], returned: Vec<Proof>, now_ms: u64) -> Vec<Proof> {
    let mut by_key: BTreeMap<(Oid, Check), VecDeque<Proof>> = BTreeMap::new();
    for p in returned {
        by_key.entry((p.place.commit.clone(), p.check.clone())).or_default().push_back(p);
    }
    asks.iter()
        .map(|ask| {
            by_key
                .get_mut(&(ask.place.commit.clone(), ask.check.clone()))
                .and_then(VecDeque::pop_front)
                .filter(|p| p.place == ask.place)
                .unwrap_or_else(|| no_answer(ask, "the runner gave no answer for this test", now_ms))
        })
        .collect()
}

fn no_answer(ask: &Ask, why: &str, now_ms: u64) -> Proof {
    Proof {
        check: ask.check.clone(),
        place: ask.place.clone(),
        answer: Answer::NotAnswered(why.into()),
        inputs: None,
        runner: String::new(),
        job: String::new(),
        started_ms: now_ms,
        ended_ms: now_ms,
        core_ms: 0,
        tests_ms: 0,
    }
}

/// Selects the highest-leverage `(Place, not_on)` head-job from all pending concrete and bisection requests,
/// claims every matching ask/bisect request for that head, and marks them in flight.
/// Solo proof slots and quarantined `solo_tests` are always dispatched as exclusive single-test jobs so no neighbor
/// can interfere with confirmation proofs or get poisoned by a hanging test.
fn pick_next_job(st: &mut State, looks_only: bool, looks_full: bool) -> Option<HeadJob> {
    enum Candidate {
        Batched { commit: Oid, not_on: BTreeSet<String> },
        SoloConcrete { req_id: u64, commit: Oid, check: Check },
        SoloBisectRetry { idx: usize },
        SoloBisect { req_id: u64 },
    }
    type Score = (Priority, bool, usize, bool, Reverse<usize>, u32, usize, Reverse<u64>);

    // Candidate batched groups: `(commit, not_on)` -> Place (non-solo slots & non-quarantined bisects only).
    let mut places: BTreeMap<Oid, Place> = BTreeMap::new();
    let mut groups: BTreeSet<(Oid, BTreeSet<String>)> = BTreeSet::new();
    let mut main_first_commits: BTreeSet<Oid> = BTreeSet::new();
    let mut single_not_on: BTreeMap<Oid, BTreeSet<String>> = BTreeMap::new();
    let mut solo_concrete_keys: BTreeSet<(u64, Oid, Check)> = BTreeSet::new();

    // With no place for another look, a look is not there to be picked.
    let waits = |r: &ConcreteReq| !(looks_full && r.priority == Priority::MainFirst);
    for (&req_id, req) in st.concrete.iter().filter(|(_, r)| waits(r)) {
        for slot in &req.slots {
            if !slot.state.pending() {
                continue;
            }
            let c = slot.ask.place.commit.clone();
            places.entry(c.clone()).or_insert_with(|| slot.ask.place.clone());
            if is_solo_slot(slot, &st.solo_tests) {
                solo_concrete_keys.insert((req_id, c, slot.ask.check.clone()));
                continue;
            }
            if req.priority == Priority::MainFirst {
                main_first_commits.insert(c.clone());
                groups.insert((c, req.not_on.clone()));
            } else {
                if req.not_on.len() == 1 {
                    single_not_on.entry(c.clone()).or_insert_with(|| req.not_on.clone());
                }
                groups.insert((c, req.not_on.clone()));
            }
        }
    }
    for req in st.bisect.values() {
        if st.solo_tests.contains(&req.test) {
            continue;
        }
        for cand in &req.candidates {
            let c = cand.place.commit.clone();
            places.entry(c.clone()).or_insert_with(|| cand.place.clone());
            let target_not_on = if main_first_commits.contains(&c) {
                BTreeSet::new()
            } else {
                single_not_on.get(&c).cloned().unwrap_or_default()
            };
            groups.insert((c, target_not_on));
        }
    }

    let can_join = |commit: &Oid, group_not_on: &BTreeSet<String>, req_not_on: &BTreeSet<String>, is_main_first: bool| -> bool {
        if is_main_first {
            return req_not_on == group_not_on;
        }
        if req_not_on == group_not_on {
            return true;
        }
        req_not_on.is_empty() && group_not_on.len() == 1 && !main_first_commits.contains(commit)
    };

    let mut best: Option<(Score, Candidate)> = None;
    let mut consider = |score: Score, cand: Candidate| {
        if looks_only && score.0 != Priority::MainFirst {
            return;
        }
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, cand));
        }
    };

    // Score each batched `(commit, not_on)` group.
    for (commit, not_on) in groups {
        let mut is_main_first = false;
        let mut concrete_reqs = BTreeSet::new();
        let mut first_id = u64::MAX;
        for (&req_id, req) in &st.concrete {
            let mf = req.priority == Priority::MainFirst;
            if !waits(req) || !can_join(&commit, &not_on, &req.not_on, mf) {
                continue;
            }
            if req.slots.iter().any(|s| s.state.pending() && !is_solo_slot(s, &st.solo_tests) && s.ask.place.commit == commit) {
                if mf {
                    is_main_first = true;
                }
                concrete_reqs.insert(req_id);
                first_id = first_id.min(req_id);
            }
        }
        let mut bisect_count = 0usize;
        let mut is_built = false;
        let mut sum_dist = 0usize;
        let mut max_tz = 0u32;
        if not_on.is_empty() || (not_on.len() == 1 && !main_first_commits.contains(&commit)) {
            for (&req_id, req) in &st.bisect {
                if st.solo_tests.contains(&req.test) {
                    continue;
                }
                if let Some(cand) = req.candidates.iter().find(|c| c.place.commit == commit) {
                    bisect_count += 1;
                    is_built = is_built || cand.liked.0;
                    sum_dist += cand.dist_from_mid;
                    max_tz = max_tz.max(cand.liked.1);
                    first_id = first_id.min(req_id);
                }
            }
        }
        let total_hunts = concrete_reqs.len() + bisect_count;
        if total_hunts == 0 {
            continue;
        }
        let not_in_flight = !st.in_flight_commits.contains_key(&commit);
        let priority = if is_main_first {
            Priority::MainFirst
        } else if !concrete_reqs.is_empty() {
            Priority::SearchOpen
        } else {
            Priority::Normal
        };
        let score = (priority, not_in_flight, total_hunts, is_built, Reverse(sum_dist), max_tz, concrete_reqs.len(), Reverse(first_id));
        consider(score, Candidate::Batched { commit, not_on });
    }

    // Score each solo concrete candidate `(req_id, commit, check)`.
    for (req_id, commit, check) in solo_concrete_keys {
        let Some(req) = st.concrete.get(&req_id) else { continue };
        let not_in_flight = !st.in_flight_commits.contains_key(&commit);
        let score = (req.priority, not_in_flight, 1usize, false, Reverse(0usize), 0u32, 1usize, Reverse(req_id));
        consider(score, Candidate::SoloConcrete { req_id, commit, check });
    }

    // Score each solo bisect retry from a multi-test `NotAnswered`.
    for (idx, retry) in st.bisect_solo.iter().enumerate() {
        let not_in_flight = !st.in_flight_commits.contains_key(&retry.place.commit);
        let score = (Priority::Normal, not_in_flight, 1usize, false, Reverse(0usize), 0u32, 0usize, Reverse(retry.req_id));
        consider(score, Candidate::SoloBisectRetry { idx });
    }

    // Score each quarantined `BisectReq` whose test is in `solo_tests`.
    for (&req_id, req) in &st.bisect {
        if !st.solo_tests.contains(&req.test) {
            continue;
        }
        let Some(cand) = req.candidates.iter().max_by_key(|c| (c.liked.0, Reverse(c.dist_from_mid), c.liked.1)) else {
            continue;
        };
        let not_in_flight = !st.in_flight_commits.contains_key(&cand.place.commit);
        let score = (Priority::Normal, not_in_flight, 1usize, cand.liked.0, Reverse(cand.dist_from_mid), cand.liked.1, 0usize, Reverse(req_id));
        consider(score, Candidate::SoloBisect { req_id });
    }

    let (_, winner) = best?;
    match winner {
        Candidate::Batched { commit, not_on } => {
            let place = places.remove(&commit)?;
            let mut asks: Vec<Ask> = Vec::new();
            let mut claims = Vec::new();
            let mut twins: Vec<(Claim, usize)> = Vec::new();
            let mut looks = 0;
            let State { concrete, bisect, solo_tests, in_flight, looking, in_flight_commits, groups, answers, .. } = st;

            // Claim `MainFirst` concrete slots first (preserving exact order for callers/tests), then normal concrete slots.
            for priority in [Priority::MainFirst, Priority::Normal] {
                for (&req_id, req) in concrete.iter_mut() {
                    if req.priority != priority || looks_full && priority == Priority::MainFirst {
                        continue;
                    }
                    if !can_join(&commit, &not_on, &req.not_on, priority == Priority::MainFirst) {
                        continue;
                    }
                    for (slot_idx, slot) in req.slots.iter_mut().enumerate() {
                        if slot.state.pending() && !is_solo_slot(slot, solo_tests) && slot.ask.place.commit == commit {
                            slot.state = SlotState::InFlight;
                            let claim = Claim::Concrete { req_id, slot_idx };
                            let twin = (0..looks).find(|&i| priority == Priority::Normal && asks[i].check == slot.ask.check && asks[i].place == slot.ask.place && !twins.iter().any(|(_, at)| *at == i));
                            match twin {
                                Some(i) => twins.push((claim, i)),
                                None => {
                                    asks.push(slot.ask.clone());
                                    claims.push(claim);
                                }
                            }
                        }
                    }
                }
                if priority == Priority::MainFirst {
                    looks = asks.len();
                }
            }

            // Claim all matching non-quarantined pending bisection requests whose candidate window contains `commit`.
            if not_on.is_empty() || (not_on.len() == 1 && !main_first_commits.contains(&commit)) {
                let matching_bisect: Vec<u64> = bisect
                    .iter()
                    .filter(|(_, req)| !solo_tests.contains(&req.test) && req.candidates.iter().any(|c| c.place.commit == commit))
                    .map(|(&id, _)| id)
                    .collect();
                for req_id in matching_bisect {
                    if let Some(req) = bisect.remove(&req_id) {
                        if let Some(cand) = req.candidates.into_iter().find(|c| c.place.commit == commit) {
                            asks.push(Ask {
                                check: Check::Test(req.test.clone()),
                                place: cand.place.clone(),
                                why: For::Blame,
                                change: None,
                                wall_ms: req.wall_ms,
                            });
                            claims.push(Claim::Bisect {
                                req_id,
                                test: req.test,
                                place: cand.place,
                                wall_ms: req.wall_ms,
                                point_idx: cand.index,
                                wake: req.wake,
                                retried_solo: false,
                            });
                        }
                    }
                }
            }

            let of_search = |c: &Claim| match c {
                Claim::Concrete { req_id, .. } => concrete.get(req_id).is_some_and(|r| r.priority == Priority::Normal),
                _ => true,
            };
            let searched: BTreeMap<TestId, u64> = claims.iter().zip(&asks).chain(twins.iter().map(|(c, i)| (c, &asks[*i]))).filter(|(c, _)| of_search(c)).filter_map(|(_, a)| Some((check_test(&a.check)?.clone(), a.wall_ms))).collect();
            let mut already: BTreeSet<TestId> = asks.iter().filter_map(|a| check_test(&a.check).cloned()).collect();
            for group in groups.iter() {
                let Some(&wall_ms) = searched.get(&group.lead) else { continue };
                let not_yet = |t: &&TestId| !solo_tests.contains(*t) && answers.get(*t).is_none_or(|a| !a.contains_key(&commit));
                for test in group.with.keys().filter(not_yet) {
                    if !already.insert(test.clone()) {
                        continue;
                    }
                    asks.push(Ask { check: Check::Test(test.clone()), place: place.clone(), why: For::Blame, change: None, wall_ms });
                    claims.push(Claim::Follower);
                }
            }

            if asks.is_empty() {
                return None;
            }
            *in_flight += 1;
            *looking += usize::from(looks > 0);
            *in_flight_commits.entry(commit).or_default() += 1;
            Some(HeadJob { place, not_on, asks, claims, look: looks > 0, twins, off: Arc::default() })
        }
        Candidate::SoloConcrete { req_id, commit, check } => {
            let place = places.remove(&commit)?;
            let State { concrete, solo_tests, in_flight, looking, in_flight_commits, .. } = st;
            let req = concrete.get_mut(&req_id)?;
            let look = req.priority == Priority::MainFirst;
            let mut not_on = req.not_on.clone();
            let mut asks = Vec::new();
            let mut claims = Vec::new();
            for (slot_idx, slot) in req.slots.iter_mut().enumerate() {
                if slot.state.pending()
                    && is_solo_slot(slot, solo_tests)
                    && slot.ask.place.commit == commit
                    && slot.ask.check == check
                {
                    if let SlotState::Elsewhere(on) = &slot.state {
                        not_on.insert(on.clone());
                    }
                    slot.state = SlotState::InFlight;
                    asks.push(slot.ask.clone());
                    claims.push(Claim::Concrete { req_id, slot_idx });
                }
            }
            if asks.is_empty() {
                return None;
            }
            *in_flight += 1;
            *looking += usize::from(look);
            *in_flight_commits.entry(commit).or_default() += 1;
            Some(HeadJob { place, not_on, asks, claims, look, twins: Vec::new(), off: Arc::default() })
        }
        Candidate::SoloBisectRetry { idx } => {
            let retry = st.bisect_solo.remove(idx)?;
            let commit = retry.place.commit.clone();
            let ask = Ask {
                check: Check::Test(retry.test.clone()),
                place: retry.place.clone(),
                why: For::Blame,
                change: None,
                wall_ms: retry.wall_ms,
            };
            let claim = Claim::Bisect {
                req_id: retry.req_id,
                test: retry.test,
                place: retry.place.clone(),
                wall_ms: retry.wall_ms,
                point_idx: retry.point_idx,
                wake: retry.wake,
                retried_solo: true,
            };
            st.in_flight += 1;
            *st.in_flight_commits.entry(commit).or_default() += 1;
            Some(HeadJob { place: retry.place, not_on: BTreeSet::new(), asks: vec![ask], claims: vec![claim], look: false, twins: Vec::new(), off: Arc::default() })
        }
        Candidate::SoloBisect { req_id } => {
            let req = st.bisect.remove(&req_id)?;
            let cand = req.candidates.into_iter().max_by_key(|c| (c.liked.0, Reverse(c.dist_from_mid), c.liked.1))?;
            let commit = cand.place.commit.clone();
            let ask = Ask {
                check: Check::Test(req.test.clone()),
                place: cand.place.clone(),
                why: For::Blame,
                change: None,
                wall_ms: req.wall_ms,
            };
            let claim = Claim::Bisect {
                req_id,
                test: req.test,
                place: cand.place.clone(),
                wall_ms: req.wall_ms,
                point_idx: cand.index,
                wake: req.wake,
                retried_solo: false,
            };
            st.in_flight += 1;
            *st.in_flight_commits.entry(commit).or_default() += 1;
            Some(HeadJob { place: cand.place, not_on: BTreeSet::new(), asks: vec![ask], claims: vec![claim], look: false, twins: Vec::new(), off: Arc::default() })
        }
    }
}

/// `Run` + `BisectPick` adapter for one active hunt participant: routes test checks through `HuntBroker` so
/// concurrent hunts share head-jobs, and detaches from `thinking` when running `Check::Types` on `engine.types`.
pub(super) struct BatchedRun<'a> {
    engine: &'a Engine<'a>,
    board: &'a Board,
    broker: &'a HuntBroker<'a>,
    participant: &'a Participant<'a>,
    spec: Option<&'a SpecGate>,
}

impl<'a> BatchedRun<'a> {
    pub(super) fn new(engine: &'a Engine<'a>, board: &'a Board, broker: &'a HuntBroker<'a>, participant: &'a Participant<'a>) -> Self {
        Self::new_with_spec(engine, board, broker, participant, None)
    }

    pub(super) fn new_with_spec(
        engine: &'a Engine<'a>,
        board: &'a Board,
        broker: &'a HuntBroker<'a>,
        participant: &'a Participant<'a>,
        spec: Option<&'a SpecGate>,
    ) -> Self {
        Self { engine, board, broker, participant, spec }
    }

    /// Whether main has this red still, asked at this pace.
    fn looked(&self, red: &Red, pace: Pace) -> Result<StillRed, Fault> {
        self.looked_cancelable(red, pace, None)
    }

    fn looked_cancelable(&self, red: &Red, pace: Pace, gate: Option<&Mutex<(bool, Option<u64>)>>) -> Result<StillRed, Fault> {
        match self.engine.look_cancelable(self.board, self.broker, self.participant, std::slice::from_ref(red), pace, gate)? {
            Look::TimedOut(why) => Ok(StillRed::TimedOut(why)),
            Look::Checked(mut map) => {
                let spared = map.remove(&red.test);
                if let Some(Now::Gone { on, news: true }) = &spared {
                    (self.engine.say)(&format!("{}: no such test ran on {on}: deleted, renamed, or it skips itself there. Its search ends", red.test));
                }
                Ok(match spared {
                    None => StillRed::Red(self.seen_red(&red.test).map(|p| p.place.commit)),
                    // Before a round nothing was found yet, so it is written down as a red that was not searched.
                    Some(now) if pace != Pace::BeforeOut => StillRed::Spared(now.why()),
                    Some(Now::Green(head, _)) => StillRed::Cured(Some(head)),
                    Some(now @ Now::Gone { .. }) => StillRed::Spared(now.why()),
                })
            }
        }
    }

    fn run_mode(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool) -> Vec<Proof> {
        if self.spec.is_some_and(SpecGate::is_cancelled) {
            return Vec::new();
        }
        if matches!(asks.first(), Some(Ask { check: Check::Types(_), .. })) {
            return self.participant.away(|| {
                let seen = Seen { engine: self.engine, waits: &self.board.waits };
                if not_on.is_empty() { seen.run(asks) } else { seen.run_but(asks, not_on) }
            });
        }
        let mut used = BTreeSet::new();
        let known: Vec<Option<Proof>> = asks
            .iter()
            .map(|a| {
                check_test(&a.check)
                    .filter(|t| !solo && not_on.is_empty() && used.insert(((*t).clone(), a.place.commit.clone())))
                    .and_then(|t| self.broker.answer(t, &a.place.commit))
            })
            .collect();
        let left: Vec<Ask> = asks.iter().zip(&known).filter(|(_, k)| k.is_none()).map(|(a, _)| a.clone()).collect();
        let said = self.broker.run_concrete(&left, not_on, Priority::Normal, solo);
        if said.len() != left.len() {
            return said;
        }
        let mut said = said.into_iter();
        known.into_iter().filter_map(|k| k.or_else(|| said.next())).collect()
    }
}

impl Run for BatchedRun<'_> {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_mode(asks, &BTreeSet::new(), false)
    }

    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run_mode(asks, not_on, false)
    }

    fn run_solo(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run_mode(asks, not_on, true)
    }

    fn one_place(&self) -> bool {
        self.engine.shop.one_place()
    }

    fn words(&self, proof: &Proof) -> Option<String> {
        self.engine.shop.words(proof)
    }

    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        self.stream(asks, not_on, solo, &BTreeMap::new(), said);
    }

    fn run_parents(&self, asks: &[Ask], split: &BTreeMap<usize, usize>, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        self.stream(asks, &BTreeSet::new(), true, split, said);
    }
}

impl BatchedRun<'_> {
    fn stream(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool, split: &BTreeMap<usize, usize>, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        if self.spec.is_some_and(SpecGate::is_cancelled) {
            return;
        }
        if matches!(asks.first(), Some(Ask { check: Check::Types(_), .. })) {
            self.participant.away(|| {
                let seen = Seen { engine: self.engine, waits: &self.board.waits };
                seen.run_each(asks, not_on, solo, said);
            });
            return;
        }
        let spec_round = self.spec.filter(|s| s.armed.swap(false, Ordering::SeqCst));
        let mut used = BTreeSet::new();
        let mut known_batch = Vec::new();
        let mut left = Vec::new();
        let mut left_idx = Vec::new();
        for (i, a) in asks.iter().enumerate() {
            let known = check_test(&a.check)
                .filter(|t| !solo && not_on.is_empty() && used.insert(((*t).clone(), a.place.commit.clone())))
                .and_then(|t| self.broker.answer(t, &a.place.commit));
            match known {
                Some(proof) => known_batch.push((i, proof)),
                None => {
                    left.push(a.clone());
                    left_idx.push(i);
                }
            }
        }
        if !known_batch.is_empty() && !said(known_batch) {
            if let Some(spec) = spec_round {
                let _ = self.participant.away(|| spec.wait_confirmed());
            }
            return;
        }
        if !left.is_empty() {
            let gate = spec_round.map(|s| &s.req_gate);
            let _ = self.broker.run_concrete_each(&left, not_on, Priority::Normal, solo, gate, split, &|batch| {
                let mapped: Vec<(usize, Proof)> = batch.into_iter().map(|(k, p)| (left_idx[k], p)).collect();
                said(mapped)
            });
        }
        if let Some(spec) = spec_round {
            let _ = self.participant.away(|| spec.wait_confirmed());
        }
    }
}

impl BisectPick for BatchedRun<'_> {
    fn room(&self) -> usize {
        let st = held(&self.broker.state);
        self.broker.max_jobs.saturating_sub(st.in_flight.saturating_sub(st.looking + st.cancelling))
    }

    fn known(&self, test: &TestId, commit: &Oid) -> Option<Proof> {
        self.broker.answer(test, commit)
    }

    fn pick(&self, test: &TestId, wall_ms: u64, candidates: Vec<BisectPoint>) -> Result<Vec<(usize, Proof)>, Fault> {
        self.broker.run_bisect(test, wall_ms, candidates)
    }

    fn still_red(&self, red: &Red, paced: bool) -> Result<StillRed, Fault> {
        // A clash can get here before run_each. The look follows main and writes directly to its log.
        if self.spec.is_some_and(|gate| !self.participant.away(|| gate.wait_confirmed())) {
            return Err(Fault("second look not confirmed".into()));
        }
        self.looked(red, if paced { Pace::Search } else { Pace::BeforeOut })
    }

    fn beside(&self, red: &Red, proves: bool, round: &mut dyn FnMut()) -> Result<StillRed, Fault> {
        let spec_gate = self.spec.filter(|s| s.armed.load(Ordering::SeqCst));
        // Its own place among those that think, taken before the round is sent, so that both reach the broker.
        let (looks, pace) = (self.broker.register(1), if proves { Pace::Proof } else { Pace::Search });
        let look_gate: Arc<Mutex<(bool, Option<u64>)>> = Arc::default();
        let look_gate_bg = Arc::clone(&look_gate);
        std::thread::scope(|s| {
            let look = s.spawn(move || {
                let Some(part) = looks.first() else {
                    return Err(Fault("no place for the look".into()));
                };
                if let Some(spec) = spec_gate {
                    if !part.away(|| spec.wait_confirmed()) {
                        return Ok(StillRed::Red(None));
                    }
                }
                let runner = BatchedRun::new(self.engine, self.board, self.broker, part);
                let said = runner.looked_cancelable(red, pace, Some(&look_gate_bg));
                if !held(&look_gate_bg).0 && !matches!(said, Ok(StillRed::Red(_))) {
                    self.broker.call_off(&red.test);
                }
                said
            });
            round();
            let req_id = {
                let mut g = held(&look_gate);
                g.0 = true;
                g.1.take()
            };
            if let Some(id) = req_id {
                self.broker.abort_concrete(id);
            }
            let said = self.participant.away(|| look.join());
            self.broker.call_on(&red.test);
            said.unwrap_or_else(|_| Err(Fault("the look ended in a panic".into())))
        })
    }

    fn seen_red(&self, test: &TestId) -> Option<Proof> {
        held(&self.board.looked).get(test).and_then(|l| l.red.clone())
    }

    fn wait_confirm_head(&self) -> Result<Option<Confirm>, Fault> {
        self.engine.wait_latest_confirm_head(self.board, self.participant)
    }

    fn built_since(&self, since: &Oid) -> Result<Option<Confirm>, Fault> {
        self.engine.sync_builds(self.board)?;
        let state = held(&self.board.builds);
        Ok(state.builds.pos(since).and_then(|n| match state.builds.confirm_head(n) {
            crate::joined::ConfirmHead::Good(at, l) => Some(Confirm::Head { at, landed: Box::new(l.clone()), fallback: false }),
            _ => None,
        }))
    }
}

/// `Enter` adapter that detaches from `thinking` during `undo`/`undo_at` so a slow git/door lock never stalls the
/// broker for other hunts.
pub(super) struct BatchedEnter<'a> {
    seen: Seen<'a>,
    participant: &'a Participant<'a>,
    spec: Option<&'a SpecGate>,
}

impl<'a> BatchedEnter<'a> {
    pub(super) fn new_with_spec(engine: &'a Engine<'a>, board: &'a Board, participant: &'a Participant<'a>, spec: Option<&'a SpecGate>) -> Self {
        Self { seen: Seen { engine, waits: &board.waits }, participant, spec }
    }

    fn require_confirmed(&self) -> Result<(), Fault> {
        if self.spec.is_some_and(|s| !s.is_confirmed()) {
            return Err(Fault("second look not confirmed".into()));
        }
        Ok(())
    }
}

impl Enter for BatchedEnter<'_> {
    fn enter(&self, change: &Change) -> Result<Entered, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.enter(change))
    }
    fn worded(&self, change: &Change) -> Result<Change, Fault> {
        self.seen.worded(change)
    }
    fn still_unread(&self, change: &Change) -> Result<Option<BTreeSet<Danger>>, Fault> {
        self.seen.still_unread(change)
    }
    fn standing_no(&self, change: &Change) -> Result<Option<crate::words::No>, Fault> {
        self.seen.standing_no(change)
    }
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.undo(change, because))
    }
    fn undo_read_first(&self, change: &ChangeId, because: &Because, read_first: bool) -> Result<Entered, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.undo_read_first(change, because, read_first))
    }
    fn undo_at(&self, change: &ChangeId, commit: &Oid, because: &Because) -> Result<Option<Entered>, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.undo_at(change, commit, because))
    }
    fn undo_at_read_first(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool) -> Result<Option<Entered>, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.undo_at_read_first(change, commit, because, read_first))
    }
    fn undo_unless(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool, cure: &Cure) -> Result<Option<Entered>, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.undo_unless(change, commit, because, read_first, cure))
    }
    fn reenter(&self, change: &ChangeId, commit: &Oid) -> Result<Option<Entered>, Fault> {
        self.require_confirmed()?;
        self.participant.away(|| self.seen.reenter(change, commit))
    }
    fn brought(&self, tip: &Oid) -> Result<Option<Landed>, Fault> {
        self.seen.brought(tip)
    }
    fn under_tip(&self, older: &Oid, tip: &Oid) -> Result<Option<Option<bool>>, Fault> {
        self.seen.under_tip(older, tip)
    }
    fn lacks(&self, branch: &str, tip: &Oid) -> Result<Vec<Lack>, Fault> {
        self.seen.lacks(branch, tip)
    }
    fn road(&self) -> Option<Road> {
        self.seen.road()
    }
    fn waiting(&self) -> usize {
        self.seen.waiting()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: usize) -> Oid {
        Oid::try_from(format!("{:040x}", n + 1)).unwrap()
    }
    fn place(n: usize) -> Place {
        Place { commit: oid(n), tree: oid(n), parent: oid(n.saturating_sub(1)) }
    }
    fn test(name: &str) -> TestId {
        TestId::try_from(["pkg", "suite", name].map(String::from)).unwrap()
    }

    #[test]
    fn a_change_taken_back_in_part_is_not_the_change_taken_back() {
        /// Without a landing: the place its parent names.
        struct ByParent;
        impl Trees for ByParent {
            fn place(&self, _: &Oid) -> Result<Place, Fault> {
                unreachable!()
            }
            fn without(&self, _: &Place, out: &[&Landed]) -> Result<Made, Fault> {
                Ok(Made::Place(place(usize::from_str_radix(out[0].place.parent.as_str(), 16).unwrap())))
            }
            fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
                unreachable!()
            }
        }
        let whole = Landed { change: ChangeId("bad".into()), author: "ann".into(), place: place(5), touched: Default::default(), chosen: vec![], asked_at_ms: 1, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None };
        let mut part = whole.clone();
        part.place.parent = oid(8);
        let trees = SharedTrees::new(&ByParent);
        let without = |l: &Landed| match trees.without(&place(9), &[l]).unwrap() {
            Made::Place(p) => p,
            Made::Clash(paths) => panic!("{paths:?}"),
        };
        assert_ne!(without(&part), without(&whole));
    }

    /// danger: revert: a clash can ask main before the first streamed run, even after the second box passed.
    #[test]
    fn cancelled_speculation_cannot_look_at_main_on_a_clash() {
        use super::super::tests::{test_conf, Idle};
        let log = crate::log::Rows::default();
        let engine = Engine {
            conf: test_conf(), enter: &Idle, follow: &|| panic!("cancelled look followed main"), shop: &Idle, types: &Idle, types_wall_ms: 60_000,
            lints: false, trees: &Idle, reach: &Idle, log: &log, time: &Idle, over: &|| false, say: &|_| {},
        };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, 2);
        let part = broker.register(1).pop().unwrap();
        let spec = SpecGate::new();
        let run = BatchedRun::new_with_spec(&engine, &board, &broker, &part, Some(&spec));
        let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: 1 };
        let red = Red { test: test("red"), old_words: None, last_green: Some(mark(0)), first_red: mark(1), between: vec![] };
        spec.cancel(&broker, &red.test);
        assert!(run.still_red(&red, true).is_err());
        assert_eq!(held(&broker.state).thinking, 1);
    }

    /// danger: revert: Done overtakes a completed head's batch, hiding evidence from the hunt.
    #[test]
    fn last_head_cannot_send_done_ahead_of_an_earlier_batch() {
        use super::super::tests::{test_conf, Idle};
        let log = crate::log::Rows::default();
        let engine = Engine {
            conf: test_conf(), enter: &Idle, follow: &|| Ok(()), shop: &Idle, types: &Idle, types_wall_ms: 60_000,
            lints: false, trees: &Idle, reach: &Idle, log: &log, time: &Idle, over: &|| false, say: &|_| {},
        };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, 2);
        let (stream, rx) = channel();
        let slots = (1..=2).map(|n| ConcreteSlot {
            ask: Ask { check: Check::Test(test("red")), place: place(n), why: For::Blame, change: None, wall_ms: 1000 },
            state: SlotState::Pending, solo: false, retried_solo: false,
        }).collect();
        let mut st = held(&broker.state);
        st.concrete.insert(1, ConcreteReq { priority: Priority::Normal, not_on: BTreeSet::new(), slots, stream });
        let first = pick_next_job(&mut st, false, false).unwrap();
        let last = pick_next_job(&mut st, false, false).unwrap();
        drop(st);
        let proof = |job: &HeadJob, answer| {
            let ask = &job.asks[0];
            vec![Proof { check: ask.check.clone(), place: ask.place.clone(), answer, inputs: None, runner: "box".into(), job: "job".into(), started_ms: 1, ended_ms: 2, core_ms: 1 , tests_ms: 0 }]
        };
        let pass = proof(&first, Answer::Passed);
        let fail = proof(&last, Answer::Failed);
        // Deschedule the first worker exactly at unlock until the last worker has sent Done.
        broker.finish_job_then(first, pass, 2, || {
            std::thread::scope(|s| {
                s.spawn(|| broker.finish_job(last, fail, 2));
            });
        });
        assert!(matches!(rx.try_recv(), Ok(ConcreteMsg::Batch(b)) if b[0].1.answer == Answer::Passed));
        assert!(matches!(rx.try_recv(), Ok(ConcreteMsg::Batch(b)) if b[0].1.answer == Answer::Failed));
        assert!(matches!(rx.try_recv(), Ok(ConcreteMsg::Done)));
    }

    #[test]
    fn pick_next_job_chooses_shared_midpoint_across_overlapping_bisect_windows() {
        let mut st = State::default();
        // Hunt 1 window: commits 20..=40 (mid 30); Hunt 2 window: commits 35..=55 (mid 45).
        // Overlap is 35..=40; every commit in 35..=40 serves BOTH hunts, and all have identical sum_dist = 15.
        let mk = |from: usize, to: usize, mid: usize| {
            (from..=to)
                .map(|p| BisectPoint { index: p, place: place(p), liked: (false, 0), dist_from_mid: p.abs_diff(mid) })
                .collect::<Vec<_>>()
        };
        let (tx1, _rx1) = channel();
        let (tx2, _rx2) = channel();
        st.bisect.insert(1, BisectReq { test: test("t1"), wall_ms: 1000, candidates: mk(20, 40, 30), wake: tx1 });
        st.bisect.insert(2, BisectReq { test: test("t2"), wall_ms: 1000, candidates: mk(35, 55, 45), wake: tx2 });

        let job = pick_next_job(&mut st, false, false).expect("should pick shared job");
        assert_eq!(job.asks.len(), 2, "both overlapping hunts must share one head job");
        let chosen = usize::from_str_radix(job.place.commit.as_str(), 16).unwrap() - 1;
        assert!((35..=40).contains(&chosen), "chosen head {chosen} must lie inside overlap 35..=40");
        assert!(st.bisect.is_empty(), "both hunts claimed by the single shared job");
    }

    #[test]
    fn match_proofs_turns_omitted_or_mismatched_answers_into_not_answered() {
        let p = place(5);
        let a1 = Ask { check: Check::Test(test("a")), place: p.clone(), why: For::Blame, change: None, wall_ms: 1000 };
        let a2 = Ask { check: Check::Test(test("b")), place: p.clone(), why: For::Blame, change: None, wall_ms: 1000 };
        let a3 = Ask { check: Check::Test(test("c")), place: p.clone(), why: For::Blame, change: None, wall_ms: 1000 };
        // Runner returns a1 Passed, omits a2, and returns wrong place for a3.
        let returned = vec![
            Proof { check: a1.check.clone(), place: p.clone(), answer: Answer::Passed, inputs: None, runner: "b1".into(), job: "j1".into(), started_ms: 1, ended_ms: 2, core_ms: 1 , tests_ms: 0 },
            Proof { check: a3.check.clone(), place: place(99), answer: Answer::Passed, inputs: None, runner: "b1".into(), job: "j1".into(), started_ms: 1, ended_ms: 2, core_ms: 1 , tests_ms: 0 },
        ];
        let matched = match_proofs(&[a1, a2, a3], returned, 10);
        assert_eq!(matched[0].answer, Answer::Passed);
        assert!(matches!(matched[1].answer, Answer::NotAnswered(_)), "omitted test must be NotAnswered: {:?}", matched[1]);
        assert!(matches!(matched[2].answer, Answer::NotAnswered(_)), "mismatched place must be NotAnswered: {:?}", matched[2]);
    }

    #[test]
    fn pick_next_job_never_coalesces_solo_proof_or_quarantined_test_with_neighbours() {
        let mut st = State::default();
        let p = place(10);
        let mk_ask = |name: &str| Ask { check: Check::Test(test(name)), place: p.clone(), why: For::Blame, change: None, wall_ms: 1000 };
        let (tx1, _rx1) = channel();
        let (tx2, _rx2) = channel();
        let (tx3, _rx3) = channel();
        // Req 1: solo proof ask for `proof_t` (2 repeats on commit 10).
        st.concrete.insert(
            1,
            ConcreteReq {
                priority: Priority::Normal,
                not_on: BTreeSet::new(),
                slots: vec![
                    ConcreteSlot { ask: mk_ask("proof_t"), state: SlotState::Pending, solo: true, retried_solo: false },
                    ConcreteSlot { ask: mk_ask("proof_t"), state: SlotState::Pending, solo: true, retried_solo: false },
                ],
                stream: tx1,
            },
        );
        // Req 2: shared `MainFirst` with a quarantined `hangs_t` and healthy `ok_t` on the same commit 10.
        st.solo_tests.insert(test("hangs_t"));
        st.concrete.insert(
            2,
            ConcreteReq {
                priority: Priority::MainFirst,
                not_on: BTreeSet::new(),
                slots: vec![
                    ConcreteSlot { ask: mk_ask("hangs_t"), state: SlotState::Pending, solo: false, retried_solo: false },
                    ConcreteSlot { ask: mk_ask("ok_t"), state: SlotState::Pending, solo: false, retried_solo: false },
                ],
                stream: tx2,
            },
        );
        // Req 3: healthy bisect candidate on the same commit 10.
        st.bisect.insert(
            3,
            BisectReq {
                test: test("bisect_t"),
                wall_ms: 1000,
                candidates: vec![BisectPoint { index: 10, place: p.clone(), liked: (false, 0), dist_from_mid: 0 }],
                wake: tx3,
            },
        );

        let mut jobs = Vec::new();
        while let Some(job) = pick_next_job(&mut st, false, false) {
            let names: BTreeSet<Check> = job.asks.iter().map(|a| a.check.clone()).collect();
            jobs.push((names, job.asks.len()));
        }
        assert_eq!(jobs.len(), 3, "must dispatch 3 jobs: (ok_t + bisect_t), (hangs_t solo), (proof_t x2 solo): {jobs:?}");
        // Batched job holds ONLY healthy `ok_t` + `bisect_t` — never `proof_t` or quarantined `hangs_t`.
        assert!(jobs.iter().any(|(names, len)| *len == 2 && names.contains(&Check::Test(test("ok_t"))) && names.contains(&Check::Test(test("bisect_t")))));
        // `hangs_t` runs alone.
        assert!(jobs.iter().any(|(names, len)| *len == 1 && names.len() == 1 && names.contains(&Check::Test(test("hangs_t")))));
        // `proof_t` runs alone (its 2 repeats together, zero other tests).
        assert!(jobs.iter().any(|(names, len)| *len == 2 && names.len() == 1 && names.contains(&Check::Test(test("proof_t")))));
    }

    /// danger: reached-people: a follower already asked in a head-job is asked a second time, gets NotAnswered, and is quarantined.
    #[test]
    fn pick_next_job_does_not_duplicate_follower_already_in_job() {
        let mut st = State::default();
        let p = place(10);
        let mk_ask = |name: &str| Ask { check: Check::Test(test(name)), place: p.clone(), why: For::Blame, change: None, wall_ms: 1000 };
        let (tx1, _rx1) = channel();
        let (tx2, _rx2) = channel();
        st.groups.push(Group {
            cause: (vec!["pkg".into(), "suite".into()], Some(oid(0)), vec![oid(10)]),
            said: None,
            lead: test("lead_t"),
            since: Some(1),
            agreed: 0,
            with: BTreeMap::from([(test("follow_t"), true)]),
        });
        st.concrete.insert(
            1,
            ConcreteReq {
                priority: Priority::MainFirst,
                not_on: BTreeSet::new(),
                slots: vec![ConcreteSlot { ask: mk_ask("follow_t"), state: SlotState::Pending, solo: false, retried_solo: false }],
                stream: tx1,
            },
        );
        st.concrete.insert(
            2,
            ConcreteReq {
                priority: Priority::Normal,
                not_on: BTreeSet::new(),
                slots: vec![ConcreteSlot { ask: mk_ask("lead_t"), state: SlotState::Pending, solo: false, retried_solo: false }],
                stream: tx2,
            },
        );
        let job = pick_next_job(&mut st, false, false).expect("should pick batched job");
        let follower_asks = job.asks.iter().filter(|a| a.check == Check::Test(test("follow_t"))).count();
        assert_eq!(follower_asks, 1, "follower must not be asked twice in one head-job: {:?}", job.asks);
    }

    /// danger: reached-people: a box that failed one job had each of its reds asked in a job of its own, more than half of the lab
    #[test]
    fn no_more_looks_go_out_than_there_are_places() {
        let mut st = State::default();
        let (stream, _rx) = channel();
        let slots = ["a", "b", "c", "d", "e"].map(|name| ConcreteSlot {
            ask: Ask { check: Check::Test(test(name)), place: place(1), why: For::Blame, change: None, wall_ms: 1000 },
            state: SlotState::Pending, solo: true, retried_solo: false,
        });
        st.concrete.insert(1, ConcreteReq { priority: Priority::MainFirst, not_on: BTreeSet::new(), slots: slots.into(), stream });
        let mut sent = 0;
        while st.can_start(3) {
            let full = st.looking >= 3;
            assert!(pick_next_job(&mut st, false, full).is_some());
            sent += 1;
        }
        assert_eq!(sent, 3);
    }

    /// danger: reached-people: one cause turns hundreds of tests red, and each of them waits for a hunt of its own
    #[test]
    fn reds_of_one_head_that_say_the_same_are_one_hunt_and_another_red_is_its_own() {
        let log = |said: &str, name: &str| format!("thread '{name}' panicked at tests/front.rs:9:5:\n{said}\n\ntest result: FAILED.\n");
        let red = |name: &str, said: &str| {
            let id = test(name);
            (id.clone(), Said::of(&oid(7), &log(said, name), &id))
        };
        // Other programs and other suspects, so that the older rule would give each a hunt of its own.
        let cause = |n: usize| (vec!["pkg".to_owned(), format!("suite{n}")], Some(oid(n)), vec![oid(7)]);
        let reds = [red("a", "the front did not start after 12 ms"), red("b", "the front did not start after 907 ms"), red("c", "the page is blank")];
        let mut groups = Vec::new();
        for (n, (id, said)) in reds.iter().enumerate() {
            let cause = cause(n);
            if !Group::follows(&mut groups, id, &cause, said.as_ref(), true) {
                groups.push(Group { cause, said: said.clone(), lead: id.clone(), since: None, agreed: 0, with: BTreeMap::new() });
            }
        }
        assert_eq!(groups.len(), 2, "two hunts, not three");
        assert_eq!(groups[0].with.keys().collect::<Vec<_>>(), [&reds[1].0]);
        // One cause is one hunt whatever its reds say; without words and with another cause it is its own.
        assert!(Group::follows(&mut groups, &test("d"), &cause(0), Some(&Said { head: oid(7), words: BTreeSet::from(["odd".to_owned()]) }), true));
        assert!(!Group::follows(&mut groups, &test("e"), &cause(5), None, true));
        // A job's whole output is no test's own words.
        assert_eq!(Said::of(&oid(7), "the front did not start\n", &test("d")), None);
    }
}
