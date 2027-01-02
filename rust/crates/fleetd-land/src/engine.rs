//! The one loop: changes come in side by side, one standing runner goes round behind them, and a red sends its change out.
//!
//! Nothing here waits for anything else. A change is on main after its merge, its secret scan and its type check; the runner
//! and the hunts read the same log and never stand in front. Each part stands alone: one that fails or panics says so, waits
//! a little and starts again from the log.

mod batch;
#[cfg(test)]
mod beside;
#[cfg(test)]
mod cured_first;
#[cfg(test)]
mod looked;
#[cfg(test)]
mod stream_round;
#[cfg(test)]
mod together;
pub mod many;
mod mend;

use batch::{BatchedEnter, BatchedRun, Group, HuntBroker, Participant, Priority, SharedTrees, SpecGate, SpeculativeLog, StopOnDrop};

use crate::bad::Bad;
use crate::behind::{self, Standing};
use crate::clocks::LastRed;
use crate::joined::{Builds, Confirm, ConfirmHead, HeadStatus};
use crate::kinds::{held, Answer, Because, Change, ChangeId, Check, Danger, Entered, Fault, Landed, Oid, Place, Proof, Refusal, TestId, SECRETS};
use crate::lints::Lints;
use crate::log::{Ending, Entry, Event, LandedRef, Log};
use crate::project::{NO_SUCH_TEST, RAN_NOTHING};
use crate::reds::Reds;
use crate::scans::Scans;
use crate::seams::{Ask, Cure, Enter, For, Red, Run, Shop, Since, Time};
use crate::watch::{Busy, AWAITED, BEGINS, LINTS, NOT_IN, NOT_READ, OFF, SCANS, STILL, TAKE_OUT};
use crate::take_out::{self, by_word_read_first, AtPush, BisectPick, Blame, End, Going, Hold, Lists, Made, Reach, StillRed, Stop, Trees};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::mem;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::Scope;
use std::time::Duration;

/// The engine's numbers. There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
pub struct Conf {
    /// The project says its tests are its own (`Project::tests_behind`): no runner goes round behind main.
    #[serde(skip)]
    pub own_tests: bool,
    /// The project has a look for secrets (`Project::secrets`): what came past the door is asked it behind main.
    #[serde(skip)]
    pub scans: bool,
    pub behind: behind::Conf,
    pub out: take_out::Settings,
    /// How long a part waits when it has nothing to do, or after it failed.
    pub look_ms: u64,
    /// A red whose hunt named nobody is hunted again after this long.
    pub again_ms: u64,
    pub hunts_at_once: usize,
    /// The most changes that go out with a guilty one because they stand on it.
    pub fall_with: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    Enter(Box<Change>),
    /// Somebody names a change that must go, though no test says so.
    Out {
        change: ChangeId,
        by: Named,
        why: String,
        #[serde(default)]
        read_first: bool,
    },
    /// Somebody asks for the next full round behind main to begin now without waiting out `apart_ms`.
    Round,
}

/// What the loop is made of. Main is followed by `follow`: it writes down what others pushed.
pub struct Engine<'a> {
    pub conf: Conf,
    pub enter: &'a dyn Enter,
    pub follow: &'a (dyn Fn() -> Result<(), Fault> + Sync),
    pub shop: &'a dyn Shop,
    /// Where main's newest head is type-checked when others landed beside a change while it was checked.
    pub types: &'a dyn Run,
    /// Over this one type check is stopped and has no answer, and so are the lints.
    pub types_wall_ms: u64,
    /// The project has lints: they are asked behind main.
    pub lints: bool,
    pub trees: &'a dyn Trees,
    pub reach: &'a dyn Reach,
    pub log: &'a dyn Log,
    pub time: &'a dyn Time,
    /// True: the engine ends.
    pub over: &'a (dyn Fn() -> bool + Sync),
    /// What went wrong in a part, for whoever watches it.
    pub say: &'a (dyn Fn(&str) + Sync),
}

/// The parts that must go round for as long as the engine stands. Each says so in the log (`Event::Beat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    /// Changes come in.
    Enter,
    /// The standing runner; it writes its own beats, also in the middle of a long build.
    Behind,
    /// The reds were looked through for those that need a hunt.
    TakeOut,
    /// The check behind main; only where the project has lints.
    Lints,
    /// The look at what came past the door; only where the project has a look for secrets.
    Scans,
}

impl Part {
    const ALL: [Self; 3] = [Self::Enter, Self::Behind, Self::TakeOut];
    /// Parts that stand only where the project has them: one that never began here owes no beat, one that is off owes none.
    const OPTIONAL: [Self; 2] = [Self::Lints, Self::Scans];
    fn name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Behind => behind::PART,
            Self::TakeOut => TAKE_OUT,
            Self::Lints => LINTS,
            Self::Scans => SCANS,
        }
    }
}

/// A beat is written at most this often.
const BEAT_MS: u64 = 60_000;
/// A part without a beat for this long stands still.
const STILL_MS: u64 = crate::watch::SILENT_MS;
/// A way to main that nobody has tried for this long is not named again.
const TRIED_MS: u64 = 3_600_000;

/// The commit this program was built from: what its builder named in FLEET_BUILD_SHA, else the release it runs from. Where
/// neither is a whole commit it is unknown, never guessed.
pub fn built_from() -> String {
    let named = option_env!("FLEET_BUILD_SHA").map(str::to_owned).or_else(fleetd_infra::proc::own_release);
    named.and_then(|sha| Oid::try_from(sha).ok()).map_or_else(|| "unknown".into(), |sha| sha.to_string())
}

/// Incremental state for [`still`]: folds [`Entry`] rows one by one without retaining the log.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Still {
    last: HashMap<String, (u64, String)>,
    not_in: Option<(u64, u64, usize, String)>,
}

impl Still {
    pub fn take(&mut self, e: &Entry) {
        match &e.event {
            Event::Landed(l) if !l.by_hand() => self.not_in = None,
            Event::Beat { did, .. } if did.starts_with(NOT_IN) || did.starts_with(NOT_READ) => {
                // A main that stays unread is written down again within minutes; after a longer gap it was read in between.
                let gap = if did.starts_with(NOT_READ) { STILL_MS } else { TRIED_MS };
                let kept = self.not_in.as_ref().filter(|b| e.at_ms.saturating_sub(b.1) < gap);
                let since = kept.map_or(e.at_ms, |b| b.0);
                let count = kept.map_or(1, |b| b.2 + 1);
                self.not_in = Some((since, e.at_ms, count, did.clone()));
            }
            Event::Beat { part, did, .. } => {
                // A round behind main begins by reading it: a round that ends has read it.
                if part == behind::PART && did.starts_with("head ") {
                    self.not_in.take_if(|b| b.3.starts_with(NOT_READ));
                }
                let goes_on = did.starts_with(BEGINS) && self.last.get(part.as_str()).is_some_and(|(_, before)| before.starts_with(BEGINS));
                if !goes_on {
                    self.last.insert(part.clone(), (e.at_ms, did.clone()));
                }
            }
            _ => {}
        }
    }

    /// What becomes of a red check behind main: the newer head that is asked now, or when the next one is asked. From the words
    /// of [`Engine::lints`]; none while it says neither.
    pub fn lints_next(&self) -> Option<String> {
        let (_, did) = self.last.get(LINTS)?;
        let now = did.strip_prefix(STILL).and_then(|d| d.strip_prefix(LINTS_ASKING)).map(|at| format!("asked again now at {at}"));
        now.or_else(|| did.split_once(LINTS_REST).map(|(_, at)| format!("asked again at {at}")))
    }

    pub fn lines(&self, now_ms: u64) -> Vec<String> {
        if self.last.is_empty() {
            return vec!["RED: no engine has ever stood over this log".into()];
        }
        let of = |part: Part| match self.last.get(part.name()) {
            None if Part::OPTIONAL.contains(&part) => None,
            None => Some(format!("RED: the part {} has never gone round", part.name())),
            Some((_, did)) if Part::OPTIONAL.contains(&part) && did.starts_with(OFF) => None,
            Some((at, did)) => {
                let age = now_ms.saturating_sub(*at);
                (age >= STILL_MS).then(|| format!("RED: the part {} stands still for {} min; its last word: {did}", part.name(), age / 60_000))
            }
        };
        // One refusal can be that change's own; its author has it. Where nobody has tried for a while there is nothing new to say.
        // An unread main is written down for as long as it stays so; a change is tried only when somebody brings one.
        let fresh_ms = |did: &str| if did.starts_with(NOT_READ) { STILL_MS } else { TRIED_MS };
        let shut = self.not_in.as_ref().filter(|(since, late, n, did)| *n > 1 && now_ms.saturating_sub(*since) >= STILL_MS && now_ms.saturating_sub(*late) < fresh_ms(did));
        let shut = shut.map(|(since, _, n, did)| format!("RED: main takes nothing from us since {} min, {n} times: {did}", now_ms.saturating_sub(*since) / 60_000));
        Part::ALL.into_iter().chain(Part::OPTIONAL).filter_map(of).chain(shut).collect()
    }
}

/// A line for each part that stands still by this log, a part that never went round among them, and one where main takes nothing
/// from us though the parts go round. An engine that begins again and again has no new time by that: each part's clock runs
/// from the first of its beginnings.
pub fn still(rows: &[Entry], now_ms: u64) -> Vec<String> {
    let mut state = Still::default();
    for e in rows {
        state.take(e);
    }
    state.lines(now_ms)
}

/// What the parts tell each other while they run. All of it can be lost: the log brings it back.
#[derive(Default)]
struct Board {
    /// Rounds begun.
    rounds: AtomicU64,
    /// Generation bumped each time `Order::Round` asks to end an `apart_ms` pause now.
    round_ask: AtomicU64,
    hunts: Mutex<HashMap<TestId, Hunted>>,
    going: Going,
    lists: Lists,
    /// One worker per outstanding name: how often it was asked again and whether any ask requires read-first.
    named: Mutex<HashMap<ChangeId, (u32, bool)>>,
    /// Found guilty for this test, and not gone because the hour had no room.
    kept: Mutex<HashMap<TestId, Found>>,
    /// The tests the rounds' clocks still call red after the last round that ran, or none before the first.
    /// A hunt in search or a kept finding hurries a round only while its own test is among them.
    red_now: Mutex<Option<HashSet<TestId>>>,
    /// What the hunts wait for, each since when.
    waits: Waits,
    /// Reds that are not of this landing, though another red of their part is.
    apart: Mutex<BTreeSet<(TestId, Oid)>>,
    /// When each part last said that it goes round.
    beats: Mutex<BTreeMap<Part, u64>>,
    /// Commonest failure lines already reported when a round behind main ends with many new reds.
    many_said: Mutex<HashSet<String>>,
    /// Set when `main_first` finishes so `Engine::hunts` starts `StillRed` hunts without waiting a full `look_ms`.
    hunts_nudge: AtomicBool,
    /// When each red was last asked whether it is red at all ([Engine::look]).
    looked: Mutex<HashMap<TestId, Looked>>,
    /// Incremental log fold shared by [`Engine::look`] and confirmation-head waits.
    builds: Mutex<LookBuilds>,
    /// Generation bumped whenever `Engine::behind` (including its background reruns) writes a real test answer.
    answered_seq: Mutex<u64>,
    answered_wake: Condvar,
    /// Reds with looks at main out ([Engine::main_first]), and how many. One each, never called off: the next one is asked when
    /// it ends. A second goes beside it only where what may be the cure has landed behind its head.
    looking: Mutex<HashMap<TestId, usize>>,
    /// Which looks were said to have been held back, by red and rule: each is said once.
    held_said: Mutex<BTreeSet<(TestId, Oid, &'static str)>>,
    /// The earliest moment the remote may be asked again ([Engine::follow]): the one place that decides how often the engine
    /// asks of main. At rest, with no change at the door, in a take-out or in a hunt, the remote is asked at most once in
    /// `REST_LOOK_MS`; a commit that came past the door is seen at the latest after that long. What our own push told us of
    /// main counts as an answer: a push sets this to `now + REST_LOOK_MS`, so the next rest does not ask again at once.
    /// Defaults to 0 (never asked), so the first beat asks whatever the clock reads.
    asked: Asked,
}

impl Board {
    /// The line for a look that `rule` held back since `since_ms`, the first time that is said of this red and rule.
    fn held_line(&self, test: &TestId, first_red: &Oid, rule: &'static str, since_ms: u64, now_ms: u64) -> Option<String> {
        held(&self.held_said).insert((test.clone(), first_red.clone(), rule)).then(|| format!("look on {test} was held {} s by: {rule}", now_ms.saturating_sub(since_ms) / 1000))
    }
}

/// Forwards `Log` calls while waking `Board::answered_wake` whenever `behind` writes a real test answer.
struct NotifyLog<'a> {
    inner: &'a dyn Log,
    board: &'a Board,
}

impl NotifyLog<'_> {
    fn note(&self, has_answer: bool) {
        if has_answer {
            *held(&self.board.answered_seq) += 1;
            self.board.answered_wake.notify_all();
        }
    }
}

impl Log for NotifyLog<'_> {
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
        let has_answer = matches!(&event, Event::Answered(p) if matches!(p.check, Check::Test(_)) && matches!(p.answer, Answer::Passed | Answer::Failed))
            || matches!(&event, Event::PassedBatch(_));
        let seq = self.inner.append(at_ms, event)?;
        self.note(has_answer);
        Ok(seq)
    }

    fn append_all(&self, at_ms: u64, events: Vec<Event>) -> Result<(), Fault> {
        let has_answer = events.iter().any(|e| {
            matches!(e, Event::Answered(p) if matches!(p.check, Check::Test(_)) && matches!(p.answer, Answer::Passed | Answer::Failed))
                || matches!(e, Event::PassedBatch(_))
        });
        self.inner.append_all(at_ms, events)?;
        self.note(has_answer);
        Ok(())
    }

    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        self.inner.after(seq, limit)
    }
}

/// Incremental log fold shared by [`Engine::look`] and confirmation-head waits so repeated hunt checks
/// read only delta rows since `seen` instead of replaying from seq 0.
#[derive(Default)]
struct LookBuilds {
    builds: Builds,
    /// Highest log `seq` at which each test failed on each commit (`Event::Answered` with `Answer::Failed`).
    failed: HashMap<TestId, HashMap<Oid, u64>>,
    /// Highest log `seq` folded into `builds` and `failed`.
    seen: u64,
}

impl LookBuilds {
    fn advance(&mut self, entries: &[Entry]) {
        self.builds.read(entries);
        for e in entries {
            if e.seq <= self.seen {
                continue;
            }
            self.seen = e.seq;
            if let Event::Answered(p) = &e.event {
                if p.answer == Answer::Failed {
                    if let Check::Test(t) = &p.check {
                        let slot = self.failed.entry(t.clone()).or_default().entry(p.place.commit.clone()).or_insert(0);
                        *slot = (*slot).max(e.seq);
                    }
                }
            }
        }
    }

    fn newest_good_place(&self) -> Option<Place> {
        (0..self.builds.line.len())
            .rev()
            .find(|&i| self.builds.status_at(i) == HeadStatus::Good)
            .map(|i| self.builds.line[i].place.clone())
    }

    fn still_gone(&self, t: &TestId, gone_head: &Oid, since: u64) -> bool {
        let gone_at = self.builds.pos(gone_head);
        !self.failed.get(t).is_some_and(|by_commit| {
            by_commit.iter().any(|(commit, &max_seq)| max_seq > since && self.builds.pos(commit) >= gone_at)
        })
    }

    fn fail_floor(&self, t: &TestId, first_red: &Oid) -> Option<usize> {
        self.failed
            .get(t)
            .into_iter()
            .flat_map(|by_commit| by_commit.keys())
            .filter_map(|commit| self.builds.pos(commit))
            .chain(self.builds.pos(first_red))
            .max()
    }
}

struct Looked {
    head: Oid,
    at_ms: u64,
    /// The last red where it ran alone, not beside other tests in a shared job, and was red each time; none once it is seen
    /// green. A look at a newer head that has not said so yet leaves it.
    red: Option<Proof>,
    /// The newest head where it was seen green.
    green: Option<Oid>,
    /// The test was not there; the log number then.
    gone: Option<u64>,
}

impl Looked {
    fn is_red(&self) -> bool {
        self.red.as_ref().is_some_and(|p| p.place.commit == self.head)
    }

    /// A red answer counts up to its own head, also where a newer look has set out meanwhile and has not said anything yet: else
    /// main is asked again for what it has answered. Not where that head or a newer one is green, a newer one is red, or the test is gone.
    /// `at`: the place of a head on main's line.
    fn heard_red(&mut self, red: &Proof, at: impl Fn(&Oid) -> Option<usize>) {
        let on = at(&red.place.commit);
        if self.gone.is_none() && on > self.green.as_ref().and_then(&at) && on >= self.red.as_ref().and_then(|p| at(&p.place.commit)) {
            self.red = Some(red.clone());
        }
    }

    /// A green one ends every red up to its head, and no newer one.
    fn heard_green(&mut self, on: &Oid, at: impl Fn(&Oid) -> Option<usize>) {
        if at(on) >= self.red.as_ref().and_then(|p| at(&p.place.commit)) {
            self.red = None;
        }
        if at(on) >= self.green.as_ref().and_then(&at) {
            self.green = Some(on.clone());
        }
    }

    /// The head it was looked at on gave no answer: that head is not asked yet, and what older ones said stays. None: nothing was said.
    fn not_asked(self, at: impl Fn(&Oid) -> Option<usize>) -> Option<Self> {
        let red = self.red.filter(|p| p.place.commit != self.head);
        let head = red.iter().map(|p| &p.place.commit).chain(&self.green).max_by_key(|c| at(c))?.clone();
        Some(Self { head, at_ms: 0, red, green: self.green, gone: None })
    }
}

/// How [Engine::look] paces and isolates its question on the newest built head.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pace {
    /// Before hunts begin (`main_first`): ask the newest built head unless the log already says this red failed there or after.
    Now,
    /// After a hunt that others waited for: ask them together, on a head that holds what the hunt changed.
    After,
    /// [Pace::After] of one red, where what may be its cure landed since it was last red: the two runs that close it are asked
    /// side by side.
    Cure,
    /// Right before a take-out, where what landed may be the cure by name or another change went out: ask solo if a newer built
    /// head has landed (or was only checked in a shared job), ignoring [LOOK_AGAIN_MS], so a cure always stops the take-out.
    BeforeOut,
    /// Beside a round that may prove a take-out: ask solo on the newest head that has built by now. Red there, only what lands
    /// later and may be the cure is a reason for [Pace::BeforeOut] ([AtPush]).
    Proof,
    /// Before a search or before each of its rounds: at most once a head and once every [LOOK_AGAIN_MS].
    Search,
}

impl Pace {
    fn after(self) -> bool {
        matches!(self, Pace::After | Pace::Cure)
    }
}

/// Why a red needs no search now.
#[derive(Clone)]
enum Now {
    /// It passed on this head. True: twice, and the log has both, so its red is closed.
    Green(Oid, bool),
    /// No such test ran there. `news`: it was not said yet.
    Gone { on: Oid, news: bool },
}

/// How the reason begins of a red closed because no such test ran on a head (`Now::Gone`).
pub(crate) const GONE_ON: &str = "no such test ran on ";

impl Now {
    /// What is written down of a red that is not searched.
    fn why(&self) -> String {
        match self {
            Self::Green(head, false) => format!("{}{head}, so it was not hunted. It stays open", take_out::GREEN_ON),
            Self::Green(head, true) => format!("{}{head}, and again when asked at once: it is closed, and no cause was found", take_out::GREEN_ON),
            Self::Gone { on, .. } => format!("{GONE_ON}{on}: deleted, renamed, or it skips itself there. So it was not hunted"),
        }
    }
}

/// Result of [Engine::look]: either checked against a confirmation head, or timed out waiting for an unanswered head's type check.
enum Look {
    Checked(HashMap<TestId, Now>),
    TimedOut(String),
}

/// The part of the beat each look writes ([Engine::say_look]).
const LOOK: &str = "look";

/// A search asks no more often than this whether its red is red at all, however fast main moves.
const LOOK_AGAIN_MS: u64 = 300_000;

/// By number: since when, and what.
type Waiting = BTreeMap<u64, (u64, String)>;

/// What the hunts wait for now, and the last number given.
#[derive(Default)]
struct Waits(Mutex<(u64, Waiting)>);

impl Waits {
    fn during<T>(&self, now_ms: u64, what: String, work: impl FnOnce() -> T) -> T {
        let n = {
            let mut all = held(&self.0);
            all.0 += 1;
            let n = all.0;
            all.1.insert(n, (now_ms, what));
            n
        };
        let _over = Over(self, n);
        work()
    }

    /// How many there are, and the longest.
    fn longest(&self) -> Option<(usize, u64, String)> {
        let all = held(&self.0);
        all.1.values().min().map(|(since, what)| (all.1.len(), *since, what.clone()))
    }
}

struct Over<'a>(&'a Waits, u64);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        held(&self.0 .0).1.remove(&self.1);
    }
}

/// The runs and the way out as a hunt uses them: whoever waits here can be named.
struct Seen<'a> {
    engine: &'a Engine<'a>,
    waits: &'a Waits,
}

impl Seen<'_> {
    /// A round asks tests, or whether a tree builds, and that is asked where main's own heads are.
    fn of(&self, asks: &[Ask]) -> &dyn Run {
        if matches!(asks.first(), Some(Ask { check: Check::Types(_), .. })) { self.engine.types } else { self.engine.shop }
    }
    fn asks<T>(&self, asks: &[Ask], work: impl FnOnce() -> T) -> T {
        let places: BTreeSet<&str> = asks.iter().map(|a| a.place.commit.as_str()).collect();
        let what = asks.first().map_or_else(String::new, |a| format!("{} runs of {:?} on {} commits", asks.len(), a.check, places.len()));
        self.waits.during(self.engine.time.now_ms(), what, work)
    }
}

impl Run for Seen<'_> {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.asks(asks, || self.of(asks).run(asks))
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.asks(asks, || self.of(asks).run_but(asks, not_on))
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        self.asks(asks, || self.of(asks).run_until(asks, not_on, off))
    }
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        self.asks(asks, || self.of(asks).run_each(asks, not_on, solo, said));
    }
    fn one_place(&self) -> bool {
        self.engine.shop.one_place()
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        self.engine.shop.words(proof)
    }
}

impl Enter for Seen<'_> {
    fn enter(&self, change: &Change) -> Result<Entered, Fault> {
        self.engine.enter.enter(change)
    }
    fn worded(&self, change: &Change) -> Result<Change, Fault> {
        self.engine.enter.worded(change)
    }
    fn still_unread(&self, change: &Change) -> Result<Option<BTreeSet<Danger>>, Fault> {
        self.engine.enter.still_unread(change)
    }
    fn standing_no(&self, change: &Change) -> Result<Option<crate::words::No>, Fault> {
        self.engine.enter.standing_no(change)
    }
    fn batch_reds(&self, change: &Change) -> Vec<crate::kinds::Proof> {
        self.engine.enter.batch_reds(change)
    }
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo(change, because))
    }
    fn undo_read_first(&self, change: &ChangeId, because: &Because, read_first: bool) -> Result<Entered, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo_read_first(change, because, read_first))
    }
    fn undo_at(&self, change: &ChangeId, commit: &Oid, because: &Because) -> Result<Option<Entered>, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo_at(change, commit, because))
    }
    fn undo_at_read_first(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool) -> Result<Option<Entered>, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo_at_read_first(change, commit, because, read_first))
    }
    fn undo_unless(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool, cure: &Cure) -> Result<Option<Entered>, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo_unless(change, commit, because, read_first, cure))
    }
    fn reenter(&self, change: &ChangeId, commit: &Oid) -> Result<Option<Entered>, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("putting {} back", change.0), || self.engine.enter.reenter(change, commit))
    }
}

/// What a hunt has found and did not take out yet, while that landing is still a suspect of the red.
#[derive(Clone)]
struct Found {
    change: ChangeId,
    landed: Option<Oid>,
}

/// So long rests the hunt whose take-out waits for the push check to read who can see the remote: until it does, and no clock ends it.
const TILL_SIGHT: u64 = u64::MAX;

enum Hunted {
    /// Actively participating in the shared-head hunt pool. What a look knew of its red when it closed it and cut the hunt:
    /// the hunt's end writes that down, if the hunt wrote nothing of the red itself.
    Now(Option<(Now, Option<TestId>)>),
    /// It came to nothing (waiting for a round after `round` and `until_ms`), or found its change and waits only for `until_ms` (`round: None`).
    Rest { round: Option<u64>, until_ms: u64 },
    /// Asked on main's newest head since then, together with all that were seen with it. No hunt before the answer.
    Asked { since_ms: u64 },
    /// Red on main's newest head too, or nobody could say, at this time: it is hunted.
    StillRed { at_ms: u64 },
}

/// Reds of one program with the same suspects, first red and last green head: most likely one change made them all. (Their
/// program, and the suspects from the oldest to the first red head.)
type Cause = (Vec<String>, Option<Oid>, Vec<Oid>);

/// What one red says for itself: the head it was first seen at, and its words. Numbers, whole paths and ids are none.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Said {
    head: Oid,
    words: BTreeSet<String>,
}

impl Said {
    /// None where the job's output has no part of this test's own: what a whole job printed is the same for every red in it.
    fn of(head: &Oid, log: &str, test: &TestId) -> Option<Self> {
        let own = crate::said::scoped(log).then(|| crate::said::common(crate::said::reasons(log, &crate::said::Green::default(), test)))??;
        Some(Said { head: head.clone(), words: own.words })
    }
}

/// Whether this landing may be the cure of an open red, by the rule a push is stopped by ([take_out::may_be_the_cure]): held
/// against the change that was found guilty of it, or every suspect while none is. The files it names count as its own.
fn may_cure(red: &Red, guilty: Option<&ChangeId>, said: Option<&Said>, l: &Landed) -> bool {
    let named = |p: &String| Some(crate::choose::stem(p)).filter(|s| !["mod", "lib", "main"].contains(s)).is_some_and(|s| said.is_some_and(|said| said.words.contains(s)));
    let own = |paths: &BTreeSet<String>| crate::heads::own_file(&red.test, paths).is_some() || paths.iter().any(named);
    let since = [Since { change: Some(l.change.clone()), commit: l.place.commit.clone(), paths: l.touched.paths.clone(), author: Some(l.author.clone()) }];
    let mut suspects = red.between.iter().filter(|s| guilty.is_none_or(|g| *g == s.change));
    suspects.any(|of| l.undoes.as_ref() == Some(&of.change) || take_out::may_be_the_cure(&since, &own, of).is_some())
}

fn cause_of(red: &Red) -> Cause {
    (red.test.program().to_vec(), red.last_green.as_ref().map(|g| g.commit.clone()), red.between.iter().map(|l| l.place.commit.clone()).collect())
}

/// Shared handles passed into every active hunt worker.
struct HuntCtx<'a> {
    board: &'a Board,
    broker: &'a HuntBroker<'a>,
    trees: &'a SharedTrees<'a>,
}

/// Upper bound on concurrent active red hunt threads joining the shared-head pool; `hunts_at_once` bounds head-jobs.
const MAX_ACTIVE_HUNTS: usize = 64;

/// What became of a guilty change and of those that stand on it.
enum Fell {
    Out,
    /// Its proof is whole, and the way out waits for a person.
    Named(String),
    Stays,
    /// Main has cured the red, on this head if it is known (or spared with a reason, e.g. gone), or nobody could say whether it has: nothing more goes now.
    NotNow(End, Option<Oid>, Option<String>),
}

/// The word where the record does not take a row that must stand before the act.
const NO_BOOK: &str = "cannot write my book";

/// So many commits past the door are looked at in one go.
const SCANS_AT_ONCE: usize = 8;
/// So often one without an answer is asked again soon, then after `again_ms` each time.
const SCANS_SOON: u32 = 12;
/// Lints without an answer, and looks at what came past the door, are asked again after this long. So long, too, rests a red of
/// the lints that a second answer bore out: then the next head that has built is asked, and there is none until something lands.
const LINTS_AGAIN_MS: u64 = 300_000;
const LINTS_ASKING: &str = "asking the check of main at ";
const LINTS_REST: &str = " and is asked again at ";
pub const BUILD_WORD: &str = "the type check of main";
pub const FALL_WORD: &str = "the landing system";
const STANDS_ON: &str = "it stands on ";
const SAME_LANE: &str = "it is a later landing of the same lane as ";
const WHICH_GOES_OUT: &str = ", which goes out: ";

/// The guilty change that a later landing of the same lane went out with, by that take-out's `because`.
pub fn went_with_its_lane(because: &Because) -> Option<&str> {
    match because {
        Because::Word { by, why } if by == FALL_WORD => why.strip_prefix(SAME_LANE)?.split_once(WHICH_GOES_OUT).map(|(guilty, _)| guilty),
        _ => None,
    }
}

/// The guilty change named in an innocent take-out's `because` ("it stands on X, which goes out: ...").
pub fn stood_on(because: &Because) -> Option<&str> {
    match because {
        Because::Word { by, why } if by == FALL_WORD => why.strip_prefix(STANDS_ON)?.split_once(WHICH_GOES_OUT).map(|(guilty, _)| guilty),
        _ => None,
    }
}
/// Who names a change when no person does.
pub const OWN_WORDS: [&str; 2] = [BUILD_WORD, FALL_WORD];

/// Whether `name` is one of the machine's own names (never a person's word).
pub(crate) fn is_own_word(name: &str) -> bool {
    let plain = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    OWN_WORDS.contains(&plain.as_str())
}

/// Whether no person took it out: a red test, main that did not build, or what it stood on went.
pub fn is_own_out(because: &Because) -> bool {
    match because {
        Because::Test(_) => true,
        Because::Word { by, .. } => is_own_word(by),
    }
}

/// Who names a change by word. Only this crate can make one of the machine's own names, so no order carries one: what the
/// machine names goes past the first look of a person, and nobody else may.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Named(String);

impl Named {
    fn own(word: &str) -> Self {
        Self(word.to_owned())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Named {
    type Error = String;
    fn try_from(name: String) -> Result<Self, String> {
        let plain = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if plain.is_empty() {
            return Err("a take-out by word needs who says it".into());
        }
        if is_own_word(&plain) {
            return Err(format!("{name} is the machine's own name, and no order may carry it. Next: name it as yourself"));
        }
        Ok(Self(name))
    }
}

/// How long a thread sleeps between two looks at the clock.
const NAP: Duration = Duration::from_millis(5);

/// So long after each refusal with the same answer a named take-out is asked again, the last one from then on.
const AGAIN_AFTER_MIN: [u64; 4] = [1, 5, 15, 60];

/// While nothing is at the door, in a take-out or in a hunt, the remote is asked at most this often: the engine's own pace,
/// not a setting of the project's files. An engine at rest asks `ls-remote` once a minute and no more.
const REST_LOOK_MS: u64 = 60_000;

/// The earliest moment the remote may be asked again ([Engine::follow]): while `now` is below it the engine is at rest and
/// does not ask. Defaults to 0 (never asked), so the first beat asks whatever the clock reads. A push sets it to
/// `now + REST_LOOK_MS`: our own push counts as an answer, so the next rest does not ask again at once.
struct Asked(Mutex<u64>);

impl Default for Asked {
    fn default() -> Self {
        Self(Mutex::new(0))
    }
}

/// What of a refusal stays when it is asked again: not the commits, jobs, boxes and times in it.
fn same_answer(not: &str) -> String {
    let (before, check) = not.split_once("Proof {").map_or((not, ""), |(before, proof)| (before, proof.split(',').next().unwrap_or_default()));
    format!("{before}{check}").split_whitespace().filter(|w| !w.bytes().any(|b| b.is_ascii_digit())).collect::<Vec<_>>().join(" ")
}

/// However a look ends: its reds may be asked again, and the hunts are looked over at once.
struct LookOver<'a>(&'a Board, &'a [Red]);

impl Drop for LookOver<'_> {
    fn drop(&mut self) {
        let mut looking = held(&self.0.looking);
        for red in self.1 {
            if let Some(out) = looking.get_mut(&red.test) {
                *out = out.saturating_sub(1);
            }
        }
        looking.retain(|_, out| *out > 0);
        self.0.hunts_nudge.store(true, Ordering::SeqCst);
    }
}

impl Engine<'_> {
    /// Runs until `over`. The orders may end earlier; the runner and the hunts go on.
    pub fn run(&self, orders: &Receiver<Order>) {
        let board = Board::default();
        let board = &board;
        // An engine that begins: every part has all of its time from now.
        Part::ALL.iter().for_each(|p| self.beat(board, *p, &format!("{BEGINS}, built from {}", built_from())));
        // The parts of a project that has them are watched as the others; one that is not there says so, or a watch that remembers
        // the engine before it would go on asking for its beat.
        for (part, on, no) in [(Part::Lints, self.lints, "the project has no lints"), (Part::Scans, self.conf.scans, "the project has no look for secrets")] {
            self.beat(board, part, &if on { format!("{BEGINS}, built from {}", built_from()) } else { format!("{OFF}: {no}") });
        }
        std::thread::scope(|s| {
            s.spawn(move || self.stand("the standing runner", || self.behind(board)));
            s.spawn(move || self.stand("the type check of main", || self.builds(board)));
            if self.lints {
                s.spawn(move || self.stand("the check behind main", || self.lints(board)));
            }
            if self.conf.scans {
                s.spawn(move || self.stand("the look at what came past the door", || self.scans(board)));
            }
            s.spawn(move || self.stand("the hunts", || self.hunts(board)));
            // Named before this engine began, and still on main: it goes on with them.
            let mut bad = Bad::default();
            if let Err(Fault(why)) = bad.follow(self.log) {
                (self.say)(&format!("who was named before is not read: {why}"));
            }
            // Not one that only a cure on top of main repairs.
            for (change, (by, since_ms, why)) in bad.named().iter().filter(|(_, (by, ..))| by != FALL_WORD) {
                match Named::try_from(by.clone()) {
                    Ok(by) => {
                        // Refused before: who asked has so long to withdraw it, else a cure of what refused it takes it out
                        // the moment the new process begins.
                        let rows = self.log.after(0, usize::MAX).unwrap_or_default(); // fail-open-allow: not read is not refused before
                        let said: Vec<&String> = rows.iter().filter_map(|e| match &e.event {
                            Event::Stays { change: c, since_ms: at, why, .. } if c == change && at == since_ms => Some(why),
                            _ => None,
                        }).collect();
                        // That it waited for the push check was no refusal, and is not why it goes out.
                        let blind = why.starts_with(crate::words::BLIND);
                        let refused = !blind && said.len() > 1;
                        let why = said.first().filter(|_| blind).map_or(why, |first| *first);
                        self.goes_out(s, board, change.clone(), by, why.clone(), bad.is_read_first(change), Some((*since_ms, if refused { AGAIN_AFTER_MIN[2] * 60_000 } else { 0 })));
                    }
                    Err(why) => (self.say)(&format!("{} was named by {by}: {why}", change.0)),
                }
            }
            let mut has = None;
            while !(self.over)() {
                let road = self.enter.road();
                let who = road.as_ref().map(|r| (r.who.clone(), r.over));
                // Said at once when another has it, or nobody has it any more.
                if who != has {
                    held(&board.beats).remove(&Part::Enter);
                    if let Some(over) = road.as_ref().filter(|r| r.over) {
                        (self.say)(&format!("!!!! {over}"));
                    }
                    has = who;
                }
                let open = || match self.enter.waiting() {
                    0 => "changes can come in".into(),
                    n => format!("changes can come in, and {n} wait for the next check"),
                };
                self.beat(board, Part::Enter, &road.map_or_else(open, |r| r.to_string()));
                match orders.recv_timeout(NAP) {
                    Ok(Order::Enter(c)) => {
                        s.spawn(move || {
                            self.stand("the way in", || {
                                if matches!(self.enter.enter(&c)?, Entered::Landed(_)) {
                                    board.hunts_nudge.store(true, Ordering::SeqCst);
                                    // Our own push told us of main: counts as an answer, so the next rest does not ask again at once.
                                    self.pushed(board);
                                }
                                Ok(())
                            })
                        });
                    }
                    Ok(Order::Out { change, by, why, read_first }) => {
                        self.goes_out(s, board, change, by, why, read_first, None);
                    }
                    Ok(Order::Round) => {
                        board.round_ask.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => std::thread::sleep(NAP),
                }
            }
        });
    }

    /// Takes a named change out, and tries until it is out or the undo is withdrawn ([crate::desk::withdraw]). First the
    /// record, then the act: until the row of a new name is `written` nothing goes out, for a process that begins anew would
    /// know nothing of it.
    /// `named`: the row of its name stands already, since when, and so long to wait before the first try.
    #[allow(clippy::too_many_arguments)]
    fn goes_out<'s>(&'s self, s: &'s Scope<'s, '_>, board: &'s Board, change: ChangeId, by: Named, why: String, read_first: bool, named: Option<(u64, u64)>) {
        // Wake the same worker. A stricter ask binds its next try, never a second worker beside it.
        let mut pending = held(&board.named);
        if let Some((asks, strict)) = pending.get_mut(&change) {
            *asks += 1;
            *strict |= read_first;
            return;
        }
        pending.insert(change.clone(), (0, read_first));
        drop(pending);
        let mut out = move || self.way_out(board, &change, &by, &why, named);
        s.spawn(move || self.stand("the way out by name", &mut out));
    }

    /// The tries of [Self::goes_out]. The same answer twice is not asked every minute: [AGAIN_AFTER_MIN], and it is said once.
    fn way_out(&self, board: &Board, change: &ChangeId, by: &Named, why: &str, named: Option<(u64, u64)>) -> Result<(), Fault> {
        let (mut since_ms, mut written) = (named.map_or_else(|| self.time.now_ms(), |(since, _)| since), named.is_some());
        let wait_ms = named.map_or(0, |(_, wait)| wait);
        let mut until = if wait_ms > 0 { self.time.now_ms().saturating_add(wait_ms) } else { 0 };
        let (mut seen, mut failed, mut same, mut said, mut blind) = (0_u32, 0_u32, 0_usize, String::new(), false);
        let withdrawn = |since_ms: u64| -> Result<bool, Fault> {
            let rows = self.log.after(0, usize::MAX)?;
            Ok(rows.iter().rev().find_map(|e| match &e.event {
                Event::Stays { change: c, by, why, since_ms: at, .. } if c == change && *at >= since_ms => Some(crate::bad::is_withdrawal(by, why)),
                _ => None,
            }) == Some(true))
        };
        while !(self.over)() {
            let Some((asks, read_first)) = held(&board.named).get(change).copied() else { return Ok(()) };
            let stays = |since_ms: u64, why: &str| Event::Stays { change: change.clone(), by: by.as_str().into(), since_ms, why: why.to_owned(), read_first };
            if asks != seen {
                (seen, since_ms, written, until, failed, same) = (asks, self.time.now_ms(), false, 0, 0, 0);
                said.clear();
                blind = false;
            }
            if self.time.now_ms() < until || blind && self.enter.blind(None).is_some() {
                std::thread::sleep(NAP);
                continue;
            }
            if written && withdrawn(since_ms)? {
                let mut named = held(&board.named);
                if named.get(change).copied() == Some((seen, read_first)) {
                    named.remove(change);
                    return Ok(());
                }
                continue;
            }
            if !written {
                self.log.append(since_ms, stays(since_ms, why)).map_err(|Fault(why)| Fault(format!("{NO_BOOK}: {} is not accepted as named: {why}", change.0)))?;
                written = true;
            }
            let Err(Fault(not)) = self.named(self.enter, &board.going, change, by, why, read_first) else {
                held(&board.named).remove(change);
                return Ok(());
            };
            // Main keeps what was to go until the push check can read again: said at once and once, and it goes as soon as that does.
            if let Some(why) = not.strip_prefix(crate::words::BLIND) {
                if !std::mem::replace(&mut blind, true) {
                    let not = format!("{}{}", crate::words::BLIND, why.split(" Next: ").next().unwrap_or_default());
                    (self.say)(&format!("!!!! MAIN KEEPS {}, named by {} to go out: {not}", change.0, by.as_str()));
                    self.log.append(self.time.now_ms(), stays(since_ms, &not))?;
                }
                continue;
            }
            failed += 1;
            let answer = same_answer(&not);
            if answer != said {
                (said, same) = (answer, 0);
                (self.say)(&format!("the way out by name: !!!! {not}; it is asked again after {AGAIN_AFTER_MIN:?} minutes, then every {} minutes", AGAIN_AFTER_MIN[3]));
            }
            // Why it can not go: once, and not for a first try that a moment later goes well.
            if failed == 2 && !withdrawn(since_ms)? {
                self.log.append(self.time.now_ms(), stays(since_ms, &not))?;
            }
            until = self.time.now_ms().saturating_add(AGAIN_AFTER_MIN[same.min(3)] * 60_000);
            same += 1;
        }
        Ok(())
    }

    /// A part has gone round once more. One that stops is seen by its last beat ([still]).
    fn beat(&self, board: &Board, part: Part, did: &str) {
        let now = self.time.now_ms();
        let mut beats = held(&board.beats);
        if beats.get(&part).is_some_and(|last| now.saturating_sub(*last) < BEAT_MS) {
            return;
        }
        beats.insert(part, now);
        let round = board.rounds.load(Ordering::SeqCst);
        if let Err(Fault(why)) = self.log.append(now, Event::Beat { tally: None, part: part.name().into(), round, did: did.into(), ended: None }) {
            (self.say)(&format!("the beat of {}: {why}", part.name()));
        }
    }

    /// Does `part` until it has worked once or the engine ends.
    fn stand(&self, name: &str, mut part: impl FnMut() -> Result<(), Fault>) {
        while !(self.over)() {
            let why = match catch_unwind(AssertUnwindSafe(&mut part)) {
                Ok(Ok(())) => return,
                Ok(Err(Fault(why))) => why,
                Err(_) => "it ended in a panic".into(),
            };
            if !(self.over)() {
                (self.say)(&format!("{name}: !!!! {why}; it starts again"));
                self.pause(self.conf.look_ms);
            }
        }
    }

    /// Waits `ms`, and says every minute of it that the part waits and is not stuck.
    fn rest(&self, board: &Board, part: Part, did: &str, ms: u64) {
        let until = self.time.now_ms().saturating_add(ms);
        while !(self.over)() {
            let now = self.time.now_ms();
            if now >= until {
                return;
            }
            self.beat(board, part, did);
            self.pause(BEAT_MS.min(until - now));
        }
    }

    fn pause(&self, ms: u64) {
        let until = self.time.now_ms().saturating_add(ms);
        while self.time.now_ms() < until && !(self.over)() {
            std::thread::sleep(NAP);
        }
    }

    fn pause_behind(&self, board: &Board, seen_ask: u64, ms: u64) {
        let until = self.time.now_ms().saturating_add(ms);
        while self.time.now_ms() < until && !(self.over)() && board.round_ask.load(Ordering::SeqCst) == seen_ask {
            std::thread::sleep(NAP);
        }
    }

    fn any_hunt_active(&self, board: &Board) -> bool {
        // A hunt or a kept finding hurries only while the test it is for is still red: a green in a whole
        // round since ends it. Before the first round ends every entry counts. A take-out still named to go
        // out is no test's hunt: it hurries as it did.
        let red = held(&board.red_now);
        let hunted = |t: &TestId| red.as_ref().is_none_or(|r| r.contains(t));
        held(&board.hunts).iter().any(|(t, h)| hunted(t) && matches!(h, Hunted::Now(_) | Hunted::Asked { .. } | Hunted::StillRed { .. }))
            || !held(&board.named).is_empty()
            || held(&board.kept).keys().any(|t| hunted(t))
    }

    /// True where the engine has work at the door, in a take-out, or in a hunt: then main is asked of as it always was.
    fn busy(&self, board: &Board) -> bool {
        self.enter.waiting() > 0
            || self.any_hunt_active(board)
            || !held(&board.named).is_empty()
            || self.enter.blind(None).is_some()
    }

    /// Follows main: writes down what others pushed, and asks the remote of it. One place decides how often the remote is
    /// asked ([REST_LOOK_MS]): where the engine has work at the door, in a take-out or in a hunt, it is asked as it always was,
    /// and what our own push told us of main counts as an answer ([Self::pushed]). At rest it is asked at most once in
    /// `REST_LOOK_MS`, and a commit that came past the door is seen at the latest after that long.
    fn follow(&self, board: &Board) -> Result<(), Fault> {
        let now = self.time.now_ms();
        if now < *held(&board.asked.0) && !self.busy(board) {
            return Ok(());
        }
        self.follow_raw()?;
        *held(&board.asked.0) = now.saturating_add(REST_LOOK_MS);
        Ok(())
    }

    /// Asks the remote of main, however the clock stands: the work paths (a hunt's look, a push, a take-out) ask every time,
    /// and only the idle polling behind ([Self::follow]) rests between asks.
    fn follow_raw(&self) -> Result<(), Fault> {
        (self.follow)()
    }

    /// Our own push told us of main: counts as an answer, so the next rest does not ask again at once.
    fn pushed(&self, board: &Board) {
        *held(&board.asked.0) = self.time.now_ms().saturating_add(REST_LOOK_MS);
    }

    fn behind(&self, board: &Board) -> Result<(), Fault> {
        // Main is followed all the same, and the part says that it is here.
        if self.conf.own_tests {
            // Said at once, not only when the beat it began with is a minute old.
            held(&board.beats).remove(&Part::Behind);
            while !(self.over)() {
                self.follow(board)?;
                board.rounds.fetch_add(1, Ordering::SeqCst);
                self.beat(board, Part::Behind, behind::OWN);
                self.pause(self.conf.look_ms);
            }
            return Ok(());
        }
        let runner = Standing::new(self.conf.behind.clone(), self.shop);
        let notify_log = NotifyLog { inner: self.log, board };
        let mut silent = 0u32;
        let mut seen_ask = 0u64;
        *held(&board.red_now) = None;
        // The second looks at reds go on beside the rounds: a newer head does not wait for one.
        runner.beside(&notify_log, self.time, || {
            while !(self.over)() {
                self.follow(board)?;
                board.rounds.fetch_add(1, Ordering::SeqCst);
                let ask = board.round_ask.load(Ordering::SeqCst);
                let asked = ask != seen_ask;
                let hurry = self.conf.behind.apart_ms > 0 && (asked || self.any_hunt_active(board));
                let round = runner.pass_with(&notify_log, self.time, hurry, |before, head, proofs| {
                    if let Err(Fault(why)) = self.many_reds(board, before, head, proofs) {
                        (self.say)(&format!("many reds: {why}"));
                    }
                })?;
                // An ask is spent by the first round that begins after it was made, its head the newest
                // landing or not. A pass that only waited out the pause, found nothing to run, or failed
                // spends nothing.
                if round.head.is_some() && round.waiting_until.is_none() {
                    seen_ask = ask;
                }
                *held(&board.red_now) = Some(runner.red_tests());
                if let (Some(why), Some(head)) = (round.why_now, &round.head) {
                    let why = if why != behind::HURRIED { why } else if asked { "asked for" } else { "a hunt or a take-out is under way" };
                    (self.say)(&format!("behind: the round on {} began because: {why}", head.place.commit.as_str().get(..12).unwrap_or_default()));
                }
                // A place that answers nothing is asked again, later each time.
                silent = round.silent.as_ref().map_or(0, |_| silent + 1);
                if round.silent.is_some() {
                    (self.say)(&format!("!!!! behind: {round}"));
                    self.pause(self.conf.look_ms.saturating_mul(1 << silent.min(6)));
                }
                if let Some(none) = &round.twice {
                    let did = crate::words::say_no_answer(none);
                    self.log.append(self.time.now_ms(), Event::Beat { tally: None, part: behind::PART.into(), round: board.rounds.load(Ordering::SeqCst), did, ended: None })?;
                }
                if round.proofs.is_empty() {
                    self.pause_behind(board, ask, self.conf.look_ms);
                }
            }
            Ok(())
        })
    }

    /// Asks the project's own check behind main of the newest head, one question at a time, and writes the answers down. A first red is
    /// asked once more on another box, so that nobody is told of a red of the box.
    fn lints(&self, board: &Board) -> Result<(), Fault> {
        let mut lints = Lints::default();
        while !(self.over)() {
            lints.read(&self.log.after(lints.read_to, usize::MAX)?);
            let Some(place) = lints.owes().map(|l| l.place.clone()) else {
                self.beat(board, Part::Lints, "the check waits for a head that has built");
                self.pause(self.conf.look_ms);
                continue;
            };
            // One failure may be the box's: only a red the second look bore out rests the check. The rest counts from where
            // that run began: one of 17 min hid the cure for 5 min more.
            if let (Some(red_at), Some(red)) = (lints.last_red_ms(), lints.red()) {
                if self.time.now_ms().saturating_sub(red_at) < LINTS_AGAIN_MS {
                    let since = fleetd_infra::time::epoch_ts((red.since_ms / 1000) as i64);
                    let head = red.first.as_str().get(..12).unwrap_or(red.first.as_str());
                    let again = fleetd_infra::time::epoch_ts((red_at.saturating_add(LINTS_AGAIN_MS) / 1000) as i64);
                    self.beat(board, Part::Lints, &format!("the check is red since {since} on {head}{LINTS_REST}{again}"));
                    self.pause(self.conf.look_ms);
                    continue;
                }
            }
            self.beat(board, Part::Lints, "the check waits for a head that has built");
            let retry_after = lints.pending_second_runner(&place.commit).map(str::to_owned);
            let ask = Ask { check: Check::Lints, place, why: For::Behind, change: None, wall_ms: self.types_wall_ms };
            // It says meanwhile that it is at the question; one that never comes back stops saying so after its wall.
            let busy = Busy { part: LINTS, round: board.rounds.load(Ordering::SeqCst), log: self.log, time: self.time, beat_ms: BEAT_MS, longest_ms: self.types_wall_ms };
            let at = ask.place.commit.as_str().get(..12).unwrap_or_default().to_owned();
            // The first answer stands in the log at once, so the news of a red does not wait for the second box to run the
            // whole check again. Its answer is told once; when it comes back written the second look's answer is written after
            // it.
            let mut first: Option<Proof> = None;
            let said = busy.at(
                || format!("{LINTS_ASKING}{at}"),
                || {
                    if let Some(runner) = retry_after.as_deref() {
                        if runner.is_empty() {
                            return self.shop.run(std::slice::from_ref(&ask));
                        }
                        let not_on = [runner.to_owned()].into();
                        return self.shop.run_but(std::slice::from_ref(&ask), &not_on);
                    }
                    let said = self.shop.run(std::slice::from_ref(&ask));
                    let red = said.first().filter(|p| p.answer == Answer::Failed && !lints.is_red()).cloned();
                    if let Some(red) = red {
                        // Written now, whatever comes of the other box: a watcher reads the log while it is out. A fault
                        // writing it is written down and the look goes on, as a beat that can not be written is (watch.rs:84).
                        if let Err(why) = self.log.append(self.time.now_ms(), Event::Answered(red.clone())) {
                            (self.say)(&format!("the answer of the check behind main at {at} could not be written: {}", why.0));
                        }
                        let not_on = [red.runner.clone()].into();
                        first = Some(red.clone());
                        let mut said = vec![red];
                        said.extend(self.shop.run_but(std::slice::from_ref(&ask), &not_on));
                        said
                    } else {
                        said
                    }
                },
            );
            let mut none = (said.is_empty() || (first.is_some() && said.len() == 1)).then(|| "nobody answered".to_owned());
            for p in said {
                if let Answer::NotAnswered(why) = p.answer {
                    none = Some(why);
                } else if first.as_ref().is_some_and(|f| *f == p) {
                    // Stands in the log already, and is told once.
                } else {
                    self.log.append(self.time.now_ms(), Event::Answered(p))?;
                }
            }
            if let Some(why) = none {
                (self.say)(&format!("the check behind main at {}: {why}", ask.place.commit));
                self.rest(board, Part::Lints, "the check has no answer and is asked again", LINTS_AGAIN_MS);
            }
        }
        Ok(())
    }

    /// Asks the project's look for secrets of every commit that came onto main past the door, as the door asks it of a change, and
    /// writes the answers down. A red is said once, as loud as this engine can, and is in the log for whoever tells the room. What
    /// has no answer is asked again and again, and its silence is written once.
    fn scans(&self, board: &Board) -> Result<(), Fault> {
        let mut scans = Scans::default();
        // By commit: how often it gave no answer to this engine, and when it is asked again.
        let mut silent: HashMap<Oid, (u32, u64)> = HashMap::new();
        while !(self.over)() {
            self.beat(board, Part::Scans, "no commit past the door waits for its look");
            scans.read(&self.log.after(scans.read_to, usize::MAX)?);
            // The answer of a process that ended before it had written what the answer is of.
            let untold: Vec<Event> = scans.untold().map(|(l, red)| self.past_scan(l, red)).collect();
            if !untold.is_empty() {
                self.log.append_all(self.time.now_ms(), untold)?;
                continue;
            }
            let now = self.time.now_ms();
            let due: Vec<(LandedRef, bool)> = scans.owed(now).filter(|(l, _)| silent.get(&l.place.commit).is_none_or(|(_, at)| *at <= now)).take(SCANS_AT_ONCE).map(|(l, was)| (l.clone(), was)).collect();
            if due.is_empty() {
                self.pause(self.conf.look_ms);
                continue;
            }
            let asks: Vec<Ask> = due.iter().map(|(l, _)| Ask { check: Check::Secrets, place: l.place.clone(), why: For::Behind, change: None, wall_ms: self.types_wall_ms }).collect();
            let busy = Busy { part: SCANS, round: board.rounds.load(Ordering::SeqCst), log: self.log, time: self.time, beat_ms: BEAT_MS, longest_ms: self.types_wall_ms };
            let said = busy.at(|| format!("looking at {} commits past the door", asks.len()), || self.shop.run(&asks));
            for ((l, was_silent), ask) in due.iter().zip(&asks) {
                let proof = said.iter().find(|p| p.check == ask.check && p.place == ask.place);
                let event = match proof {
                    Some(p) if p.answer == Answer::Failed => vec![Event::Answered(p.clone()), self.past_scan(l, p)],
                    Some(p) if p.answer == Answer::Passed => vec![Event::Answered(p.clone())],
                    none => {
                        let (times, at) = silent.entry(l.place.commit.clone()).or_default();
                        *times += 1;
                        *at = self.time.now_ms().saturating_add(if *times < SCANS_SOON { LINTS_AGAIN_MS.min(self.conf.again_ms) } else { self.conf.again_ms });
                        // Why it is silent can be told in the words of the look, so it is not repeated.
                        let job = none.map(|p| p.job.clone()).unwrap_or_default();
                        (self.say)(&format!("!!!! {SECRETS} has no answer for {} by {}, which came past the door ({times} times asked{}): it is asked again, and that commit is not clean", l.place.commit, l.author, if job.is_empty() { String::new() } else { format!(", the last time as {job}") }));
                        if *was_silent || *times > 1 {
                            continue;
                        }
                        let nobody = Proof { check: Check::Secrets, place: l.place.clone(), answer: Answer::NotAnswered(String::new()), inputs: None, runner: "nobody".into(), job, started_ms: now, ended_ms: now, core_ms: 0, tests_ms: 0 };
                        vec![Event::Answered(Proof { answer: Answer::NotAnswered("no answer to the look at what came past the door".into()), ..none.cloned().unwrap_or(nobody) })]
                    }
                };
                self.log.append_all(self.time.now_ms(), event)?;
            }
        }
        Ok(())
    }

    /// What these tests' green runs printed, for [crate::heads::red_says]; without those that never passed or of which nobody can say.
    pub(super) fn green_words(&self, tests: &BTreeSet<TestId>) -> HashMap<TestId, Arc<crate::said::Green>> {
        // fail-open-allow: without it a red keeps all its words, as before there was a green run to hold them against
        let rows = self.log.after(0, usize::MAX).unwrap_or_default();
        crate::heads::greens(&rows, tests, &|p| self.shop.words(p))
    }

    /// The row about a commit past the door that is red, said aloud here.
    fn past_scan(&self, l: &Landed, red: &Proof) -> Event {
        let printed = self.shop.words(red);
        let paths: Vec<String> = l.touched.paths.iter().cloned().collect();
        let scan = crate::scans::found(&l.place, &l.author, &paths, printed.as_deref(), format!("{} job {}", red.runner, red.job));
        (self.say)(&format!("!!!! {}", scan.line()));
        Event::Beat { tally: None, part: Part::Enter.name().into(), round: 0, did: crate::words::say_past_scan(&scan), ended: None }
    }

    /// Every red goes to a hunt as soon as its answer is in the log, the ones with the fewest suspects first; the reds that were
    /// open before this engine began go at once. No round of the runner is waited for. But main first: what passes on its newest
    /// head needs no hunt, so all that wait are asked there in one go, and a go without an answer holds nobody longer than one run.
    /// Concurrent hunts share head-jobs through `HuntBroker`, with `hunts_at_once` braking concurrent head-jobs rather than questions.
    fn hunts(&self, board: &Board) -> Result<(), Fault> {
        let broker = HuntBroker::new(self, board, self.conf.hunts_at_once);
        self.hunts_with(board, &broker)
    }

    fn hunts_with(&self, board: &Board, broker: &HuntBroker<'_>) -> Result<(), Fault> {
        let shared_trees = SharedTrees::new(self.trees);
        let ctx = HuntCtx { board, broker, trees: &shared_trees };
        std::thread::scope(|hs| {
            let _stop = StopOnDrop(broker);
            if self.conf.hunts_at_once > 0 {
                hs.spawn(|| broker.dispatch_loop(hs));
            }
            let mut reds = Reds::default();
            // Reds that followed a hunt to its end and are open still: asked on the head that came of it, each goes its own way.
            // False: it is to be asked yet.
            let mut freed: HashMap<TestId, bool> = HashMap::new();
            let mut reworded: Vec<(TestId, Oid, String)> = Vec::new();
            // What each open red says, by the head it was first seen at: read once, one job's output once.
            let mut says: HashMap<(TestId, Oid), Option<Said>> = HashMap::new();
            // By open red: the newest landing (index in `builds.line`) there was when it was last asked, or found to need none.
            let mut watched: HashMap<TestId, usize> = HashMap::new();
            // Those of them marked so only because their hunt began: one told no change is asked once it has ended.
            let mut deferred: HashSet<TestId> = HashSet::new();
            // By open red whose look is held back though a landing reaches it: its first red, the rule, and since when.
            let mut held_back: HashMap<TestId, (Oid, &'static str, u64)> = HashMap::new();
            let key = |r: &Red| (r.test.clone(), r.first_red.commit.clone());
            while !(self.over)() {
                if broker.is_stopped() && !(self.over)() {
                    return Err(Fault("the hunt dispatcher ended".into()));
                }
                reds.follow(self.log)?;
                let mut printed: HashMap<String, Option<String>> = HashMap::new();
                let all_open = reds.open();
                says.retain(|(test, head), _| all_open.iter().any(|r| r.test == *test && r.first_red.commit == *head));
                for red in all_open {
                    says.entry(key(&red)).or_insert_with(|| {
                        let proof = reds.first_proof(&red)?;
                        let log = printed.entry(proof.job.clone()).or_insert_with(|| self.shop.words(proof).map(|w| crate::said::plain(&w).into_owned()));
                        Said::of(&red.first_red.commit, log.as_deref()?, &red.test)
                    });
                }
                let (open, running, waiting) = {
                    // Held while the log is read: a hunt writes its end before it rests, so none is started on what was known before.
                    let mut hunts = held(&board.hunts);
                    reds.follow(self.log)?;
                    for (test, until, line) in mem::take(&mut reworded) {
                        let did = crate::words::say_new_words(&test, &until, &line);
                        self.log.append(self.time.now_ms(), Event::Beat { tally: None, part: TAKE_OUT.into(), round: board.rounds.load(Ordering::SeqCst), did, ended: None })?;
                        // A hunt that runs goes on for the old words; a rest after one says nothing of the new.
                        if !matches!(hunts.get(&test), Some(Hunted::Now(_))) {
                            hunts.remove(&test);
                        }
                        freed.remove(&test);
                        (self.say)(&format!("{test} says something else now, a new red since {until}: {line}"));
                    }
                    reds.follow(self.log)?;
                    let now = self.time.now_ms();
                    let open = reds.open();
                    let mut running = hunts.values().filter(|h| matches!(h, Hunted::Now(_))).count();
                    let mut waiting = 0;
                    hunts.retain(|t, h| !matches!(h, Hunted::StillRed { .. }) || open.iter().any(|r| r.test == *t));
                    // A hunt whose red has closed, by the log's own rule, asks nothing more ([HuntBroker::close]).
                    broker.close(hunts.iter().filter(|(t, h)| matches!(h, Hunted::Now(_)) && !open.iter().any(|r| r.test == **t)).map(|(t, _)| t.clone()).collect());
                    let awaited = |since_ms: u64| now < since_ms.saturating_add(self.conf.out.wall_ms);
                    let is_open = |t: &TestId| open.iter().find(|r| r.test == *t);
                    let rests = |hunts: &HashMap<TestId, Hunted>, t: &TestId| match hunts.get(t) {
                        Some(Hunted::Now(_)) => true,
                        Some(Hunted::Rest { until_ms: TILL_SIGHT, .. }) => self.enter.blind(None).is_some(),
                        Some(Hunted::Rest { round, until_ms }) => round.is_some_and(|r| board.rounds.load(Ordering::SeqCst) <= r) || now < *until_ms,
                        Some(Hunted::Asked { .. } | Hunted::StillRed { .. }) | None => false,
                    };
                    freed.retain(|t, _| is_open(t).is_some());
                    held(&board.kept).retain(|t, _| is_open(t).is_some());
                    broker.forget(|t| is_open(t).is_some());
                    let at_it = |g: &Group| match hunts.get(&g.lead) {
                        _ if g.since.is_none() => is_open(&g.lead).is_some_and(|r| !rests(&hunts, &r.test) && !reds.is_told(r, now, self.conf.again_ms)),
                        Some(Hunted::Now(_)) => true,
                        // One that has its proof and only waits to be asked once more still leads while its red is open.
                        Some(Hunted::Rest { .. }) => is_open(&g.lead).is_some() && held(&board.kept).contains_key(&g.lead),
                        // A known change was not the cause, and its own search is about to begin.
                        _ => is_open(&g.lead).is_some_and(|r| !reds.is_told(r, now, self.conf.again_ms)) && !reds.ended_since(&g.lead, g.since),
                    };
                    let ended: Vec<Group> = broker.groups(|groups| {
                        groups.iter_mut().for_each(|g| g.with.retain(|t, _| is_open(t).is_some()));
                        let (stay, ended) = std::mem::take(groups).into_iter().partition(at_it);
                        *groups = stay;
                        ended
                    });
                    for group in ended.into_iter().filter(|g| !g.with.is_empty()) {
                        self.follow_the_end(&group, broker, &open, &mut hunts, &mut freed)?;
                    }
                    let mut ask = Vec::new();
                    let mut ask_after = Vec::new();
                    let mut to_spawn = Vec::new();
                    // With a place for each, a red on the very head where it is to be proven is hunted at once: it is asked again there
                    // until it counts, and the look beside its opening round is its first look at main. More than that are asked
                    // there together, and only those that are red still go on. A first red on an older head is asked there first, and
                    // where `beside_look` below says so its hunt runs beside that look, and does nothing before the look has said red.
                    let few = running + open.iter().filter(|r| !rests(&hunts, &r.test) && !reds.is_told(r, now, self.conf.again_ms)).count() <= self.conf.hunts_at_once;
                    // One job's reds are asked together. With more open than have a place each, what a job printed while a first look at
                    // reds of its own is out goes in the next one, all of it.
                    let later: BTreeSet<TestId> = if few {
                        BTreeSet::new()
                    } else {
                        let looking = held(&board.looking);
                        let job_of = |r: &Red| reds.first_proof(r).map(|p| p.job.clone()).filter(|j| !j.is_empty());
                        let out: BTreeSet<String> = open.iter().filter(|r| looking.contains_key(&r.test)).filter_map(job_of).collect();
                        let new = |r: &&Red| !hunts.contains_key(&r.test) && !watched.contains_key(&r.test) && !freed.contains_key(&r.test);
                        open.iter().filter(new).filter(|r| job_of(r).is_some_and(|j| out.contains(&j))).map(|r| r.test.clone()).collect()
                    };
                    // By part, the change a still-open red was held for that said all there is: another red whose one
                    // suspect is it is the same cause, told of it with no run of its own.
                    let held_guilty = reds.held_guilty();
                    for red in &open {
                        let told = rests(&hunts, &red.test) || reds.is_told(red, now, self.conf.again_ms);
                        let Some(last) = reds.last(&red.test).filter(|_| !told) else { continue };
                        // Its one suspect is already proven guilty of another red of its part that said all there is.
                        let only = match red.between.split_first() {
                            Some((first, rest)) if rest.iter().all(|l| l.change == first.change) => Some(&first.change),
                            _ => None,
                        };
                        // A look at it is out: only what that says tells whether main has it still.
                        if let Some(change) = only.filter(|_| !held(&board.looking).contains_key(&red.test)) {
                            if let Some((lead, guilty, why)) = held_guilty.get(red.test.part()) {
                                if guilty == change && *lead != red.test {
                                    let row = Event::Hunted {
                                        test: red.test.clone(),
                                        first_red: red.first_red.commit.clone(),
                                        end: Ending::Held,
                                        guilty: Some(guilty.clone()),
                                        why: Some(why.clone()),
                                    };
                                    self.log.append(self.time.now_ms(), row)?;
                                    continue;
                                }
                            }
                        }
                        let cause = cause_of(red);
                        // One of those that look like it is hunted: this one follows it.
                        // One that came while the others' words were read waits one look for its own.
                        let Some(said) = says.get(&key(red)) else {
                            waiting += 1;
                            continue;
                        };
                        let follows = broker.groups(|groups| Group::follows(groups, &red.test, &cause, said.as_ref(), !freed.contains_key(&red.test)));
                        if follows {
                            waiting += 1;
                            continue;
                        }
                        let full = self.conf.hunts_at_once == 0 || running >= MAX_ACTIVE_HUNTS;
                        let has_kept = held(&board.kept).contains_key(&red.test);
                        let settled = |l: &Landed| held(&board.apart).contains(&(red.test.clone(), l.place.commit.clone())) || self.log.after(0, usize::MAX).is_ok_and(|rows| take_out::is_gone(&rows, l));
                        // A first red that would be asked on main first, and whose test stands where one of its landings was: that
                        // one is likely red there too, so its hunt goes beside that look ([Self::one_hunt]). Only where the hunt
                        // can hold back all it does until the look has said red. Anything else waits for the look.
                        let beside_look = few && !full && !has_kept && !hunts.contains_key(&red.test) && !freed.contains_key(&red.test)
                            && reds.asks_main_first(red) && !reds.is_red_where_proven(red) && !held(&board.looking).contains_key(&red.test)
                            && red.between.iter().any(|l| l.touched.paths.iter().any(|p| crate::choose::stands_in(p, red.test.part())))
                            && self.can_speculate(board, red, 0, reds.known(red, settled).as_ref()).unwrap_or(false);
                        let (first, wait) = match hunts.get(&red.test) {
                            _ if beside_look => (false, false),
                            _ if has_kept || !reds.asks_main_first(red) => (false, false),
                            Some(Hunted::Asked { since_ms }) => (false, awaited(*since_ms)),
                            // Main may have cured it while it stood in line.
                            Some(Hunted::StillRed { at_ms }) => (full && now >= at_ms.saturating_add(self.conf.again_ms), false),
                            _ if few && !freed.contains_key(&red.test) && reds.is_red_where_proven(red) => (false, false),
                            _ => (true, true),
                        };
                        if first && !later.contains(&red.test) && !held(&board.looking).contains_key(&red.test) {
                            let after = freed.get_mut(&red.test).filter(|asked| !**asked).map(|asked| *asked = true).is_some();
                            if after { &mut ask_after } else { &mut ask }.push(red.clone());
                        }
                        if full || wait {
                            waiting += 1;
                            continue;
                        }
                        let known = reds.known(red, settled);
                        running += 1;
                        hunts.insert(red.test.clone(), Hunted::Now(None));
                        broker.groups(|groups| {
                            let since = Some(reds.read_to());
                            match groups.iter_mut().find(|g| g.lead == red.test) {
                                Some(group) => group.since = since,
                                None => groups.push(Group { cause, said: said.clone(), lead: red.test.clone(), since, agreed: 0, with: BTreeMap::new() }),
                            }
                        });
                        if beside_look {
                            *held(&board.looking).entry(red.test.clone()).or_default() += 1;
                        }
                        // A pass on a shaky head removes it from the open reds, not from the attempts already spent there.
                        to_spawn.push((red.clone(), last.clone(), reds.fails(&red.test).max(last.times), known, beside_look));
                    }
                    // Every open red (settled, resting, hunted or following too) is asked on main's newest head as soon as an
                    // undo or a landing that can reach it came after the head it was last asked on, and no look of it is out. What may
                    // be its cure does not wait for a look on an older head: it is asked beside that one, once at a time.
                    watched.retain(|t, _| is_open(t).is_some());
                    deferred.retain(|t| {
                        let out = matches!(hunts.get(t), Some(Hunted::Now(_)));
                        // The hunt wrote its end before it left, and the log was read under this lock.
                        if !out && is_open(t).is_some_and(|r| reds.told_no_change(r)) {
                            watched.remove(t);
                        }
                        out
                    });
                    let mut watch_only: BTreeSet<TestId> = BTreeSet::new();
                    let mut maybe_cured: BTreeSet<TestId> = BTreeSet::new();
                    let mut holds: HashMap<TestId, (Oid, &'static str)> = HashMap::new();
                    let kept: HashMap<TestId, (Option<Oid>, ChangeId)> = held(&board.kept).iter().map(|(t, k)| (t.clone(), (k.landed.clone(), k.change.clone()))).collect();
                    if self.conf.hunts_at_once > 0 && !open.is_empty() {
                        self.sync_builds(board)?;
                        let state = held(&board.builds);
                        if let Some(tip) = (0..state.builds.line.len()).rev().find(|&i| state.builds.status_at(i) != HeadStatus::Failed) {
                            let in_ask: BTreeSet<TestId> = ask.iter().chain(&ask_after).map(|r| r.test.clone()).collect();
                            let in_spawn: BTreeSet<&TestId> = to_spawn.iter().map(|(r, ..)| &r.test).collect();
                            let looked_guard = held(&board.looked);
                            let looking = held(&board.looking);
                            for red in &open {
                                let Some(floor) = state.fail_floor(&red.test, &red.first_red.commit) else { continue };
                                let last = watched.get(&red.test).copied();
                                let out = looking.get(&red.test).copied().unwrap_or(0);
                                if later.contains(&red.test) || tip <= floor || last.is_some_and(|at| tip <= at) {
                                    continue;
                                }
                                let asked_on = looked_guard.get(&red.test).and_then(|l| state.builds.pos(&l.head));
                                let base = floor.max(asked_on.or(last).unwrap_or(0));
                                let since = state.builds.line.get(base + 1..=tip).unwrap_or(&[]);
                                let reached: Vec<&Landed> = since.iter().filter(|l| l.undoes.is_some() || self.reach.reaches(&red.test, &l.touched) != Some(false)).map(|l| &**l).collect();
                                let guilty = kept
                                    .get(&red.test)
                                    .filter(|(landed, c)| red.between.iter().rfind(|l| l.change == *c).is_some_and(|l| landed.as_ref() == Some(&l.place.commit)))
                                    .map(|(_, c)| c);
                                let said = says.get(&key(red)).and_then(Option::as_ref);
                                let cure = reached.iter().any(|l| may_cure(red, guilty, said, l));
                                // The look that is out has not chosen its head yet: it will be the newest.
                                if out > 1 || (out > 0 && !(cure && asked_on.is_some())) {
                                    if !reached.is_empty() {
                                        let rule = match (out, cure) {
                                            (0 | 1, false) => "one look is out and may_cure sees no cure",
                                            (0 | 1, true) => "one look is out that has not chosen its head",
                                            _ => "two looks are out",
                                        };
                                        holds.insert(red.test.clone(), (red.first_red.commit.clone(), rule));
                                    }
                                    continue;
                                }
                                watched.insert(red.test.clone(), tip);
                                // A hunt spawned for it this round has not said its piece: the tip counts as asked only while
                                // it runs, so no look goes beside it for that tip. A hunt that ends with no change writes no row when
                                // a cure that already landed closes its red, so then the tip is asked after all.
                                if last.is_none() && in_spawn.contains(&red.test) && !in_ask.contains(&red.test) {
                                    deferred.insert(red.test.clone());
                                }
                                if cure {
                                    maybe_cured.insert(red.test.clone());
                                }
                                if in_ask.contains(&red.test) || (last.is_none() && in_spawn.contains(&red.test)) {
                                    continue;
                                }
                                if !reached.is_empty() {
                                    watch_only.insert(red.test.clone());
                                    ask_after.push(red.clone());
                                }
                            }
                        }
                    }
                    // A hold is said when it has ended, with how long it was.
                    held_back.retain(|test, (first_red, rule, since)| {
                        let still = holds.get(test).is_some_and(|(f, r)| f == first_red && r == rule);
                        if let Some(line) = (!still).then(|| board.held_line(test, first_red, rule, *since, now)).flatten() {
                            (self.say)(&line);
                        }
                        still
                    });
                    for (test, (first_red, rule)) in holds {
                        held_back.entry(test).or_insert((first_red, rule, now));
                    }
                    // Each is asked when it is seen: one question out at a time made a red wait for the answer about another.
                    // The open reds in `ask_after` go in one job: each would build the same crates for one test.
                    let mut asks: Vec<(Vec<Red>, Pace)> = Vec::new();
                    if self.conf.hunts_at_once > 0 {
                        if !ask.is_empty() {
                            asks.push((ask, Pace::Now));
                        }
                        if !ask_after.is_empty() {
                            let cure = ask_after.len() == 1 && maybe_cured.contains(&ask_after[0].test);
                            asks.push((ask_after, if cure { Pace::Cure } else { Pace::After }));
                        }
                    }
                    for (batch, pace) in &asks {
                        batch.iter().for_each(|r| *held(&board.looking).entry(r.test.clone()).or_default() += 1);
                        for red in batch {
                            if !(pace.after() && watch_only.contains(&red.test)) && !rests(&hunts, &red.test) {
                                hunts.insert(red.test.clone(), Hunted::Asked { since_ms: now });
                            }
                        }
                    }
                    // Register ALL participants BEFORE spawning any thread so the whole batch reaches the broker together.
                    let looks = to_spawn.iter().filter(|(.., beside_look)| *beside_look).count();
                    let mut parts = broker.register(to_spawn.len() + looks + asks.len());
                    let since_seq = reds.read_to();
                    let ctx_ref = &ctx;
                    for (red, last, times, known, beside_look) in to_spawn {
                        let part = parts.pop().unwrap();
                        let look = beside_look.then(|| parts.pop().unwrap());
                        hs.spawn(move || self.one_hunt(ctx_ref, part, &red, &last, times, since_seq, known.as_ref(), look));
                    }
                    for (ask, pace) in asks {
                        let part = parts.pop().unwrap();
                        let said: HashMap<TestId, Said> = ask.iter().filter_map(|r| Some((r.test.clone(), says.get(&key(r))?.clone()?))).collect();
                        let no_change: HashSet<TestId> = ask.iter().filter(|r| reds.told_no_change(r)).map(|r| r.test.clone()).collect::<HashSet<_>>();
                        hs.spawn(move || self.main_first(ctx_ref, part, &ask, &said, &no_change, now, pace));
                    }
                    (open.len(), running, waiting)
                };
                self.hunts_live(board, open, running, waiting);
                // Outside the lock on the hunts: the words of a job are fetched.
                reworded = reds.new_words(&|p| self.shop.words(p), &|tests| self.green_words(tests));
                let until = self.time.now_ms().saturating_add(self.conf.look_ms);
                while self.time.now_ms() < until && !(self.over)() && !board.hunts_nudge.swap(false, Ordering::SeqCst) && !broker.is_stopped() {
                    std::thread::sleep(NAP);
                }
            }
            Ok(())
        })
    }

    /// The hunt of this group is over. A change that was found and stays on main is held for those that answered as the hunt's red
    /// did wherever its search asked, across the boundary of that change, in the same words. Whatever else came of it, main says of each whether it is red still.
    fn follow_the_end(&self, group: &Group, broker: &HuntBroker<'_>, open: &[Red], hunts: &mut HashMap<TestId, Hunted>, freed: &mut HashMap<TestId, bool>) -> Result<(), Fault> {
        let own = |e: &Entry| if let Event::Hunted { test, end, guilty, why, .. } = &e.event { (*test == group.lead).then(|| (*end, guilty.clone(), why.clone())) } else { None };
        let lead_open = open.iter().any(|r| r.test == group.lead);
        let rows = self.log.after(group.since.unwrap_or(u64::MAX), usize::MAX)?;
        let held_for = lead_open.then(|| rows.iter().rev().find_map(own).filter(|(end, ..)| *end == Ending::Held).and_then(|(_, guilty, why)| Some((guilty?, why)))).flatten();
        let rest = if let Some(Hunted::Rest { round, until_ms }) = hunts.get(&group.lead) { Some((*round, *until_ms)) } else { None };
        for (red, whole) in group.with.iter().filter_map(|(t, whole)| Some((open.iter().find(|r| r.test == *t)?, *whole))) {
            let boundary = |guilty: &ChangeId| {
                let i = red.between.iter().rposition(|l| l.change == *guilty)?;
                let before = if i == 0 { red.old_words.as_ref().or(red.last_green.as_ref()).map_or(&red.between[0].place.parent, |g| &g.commit) } else { &red.between[i - 1].place.commit };
                let passed_before = broker.answered(&red.test, before) == Some(Answer::Passed);
                let failed_at = broker.answered(&red.test, &red.between[i].place.commit) == Some(Answer::Failed) || i + 1 == red.between.len();
                (whole && group.agreed > 0 && passed_before && failed_at).then_some(())
            };
            match (&held_for, rest) {
                (Some((guilty, why)), Some((round, until_ms))) if boundary(guilty).is_some() => {
                    let row = Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: Ending::Held, guilty: Some(guilty.clone()), why: why.clone() };
                    self.log.append(self.time.now_ms(), row)?;
                    hunts.insert(red.test.clone(), Hunted::Rest { round, until_ms });
                }
                _ => {
                    if matches!(hunts.get(&red.test), Some(Hunted::StillRed { .. })) {
                        hunts.remove(&red.test);
                    }
                    freed.insert(red.test.clone(), false);
                }
            }
        }
        Ok(())
    }

    /// The look at main that a hunt goes beside. What it found where the red is not red on the newest head: then the hunt
    /// gives up. None: red there, no answer, or the look was called off, so the hunt goes on.
    fn first_look(&self, ctx: &HuntCtx<'_>, part: Participant<'_>, red: &Red, gate: &Mutex<(bool, Option<u64>)>) -> Option<Now> {
        let _over = LookOver(ctx.board, std::slice::from_ref(red));
        let look = || self.look_cancelable(ctx.board, ctx.broker, &part, std::slice::from_ref(red), Pace::Now, Some(gate));
        let looked = catch_unwind(AssertUnwindSafe(look)).unwrap_or_else(|_| Err(Fault("a panic".into())));
        drop(part);
        match looked {
            Ok(Look::Checked(mut spared)) => spared.remove(&red.test),
            Ok(Look::TimedOut(_)) => None,
            Err(Fault(why)) => {
                (self.say)(&format!("{} was not asked on the newest head, so it is hunted: {why}", red.test));
                None
            }
        }
    }

    /// What passes on main's newest head is spared its hunt. One pass closes no red, for some are red only now and then: it is
    /// no answer in the log, so the red stays open with all its suspects, and is hunted when it comes back.
    fn main_first(&self, ctx: &HuntCtx<'_>, part: Participant<'_>, reds: &[Red], said: &HashMap<TestId, Said>, no_change: &HashSet<TestId>, since_ms: u64, pace: Pace) {
        let _over = LookOver(ctx.board, reds);
        let look = || match self.look(ctx.board, ctx.broker, &part, reds, pace)? {
            Look::Checked(spared) => Ok(spared),
            Look::TimedOut(_) => Ok(HashMap::new()),
        };
        let spared = catch_unwind(AssertUnwindSafe(look)).unwrap_or_else(|_| Err(Fault("a panic".into())));
        drop(part);
        let spared = spared.unwrap_or_else(|Fault(why)| {
            (self.say)(&format!("the reds were not asked on the newest head, so each is hunted: {why}"));
            HashMap::new()
        });
        (self.say)(&format!("{} of {} reds pass on the newest head and are not hunted", spared.len(), reds.len()));
        let mut hunts = held(&ctx.board.hunts);
        let at_ms = self.time.now_ms();
        let mut closed_any = false;
        for red in reds {
            let same = said.get(&red.test).and_then(|ours| reds.iter().take_while(|r| r.test != red.test).find(|r| spared.contains_key(&r.test) && said.get(&r.test) == Some(ours)));
            let was_asked = matches!(hunts.get(&red.test), Some(Hunted::Asked { since_ms: s }) if *s == since_ms);
            if let Some(now @ (Now::Green(_, true) | Now::Gone { .. })) = spared.get(&red.test) {
                closed_any = true;
                ctx.broker.close_and_call_off(&red.test);
                // A hunt that is at it is cut, and is left its place until it has ended: it is handed what the look knows.
                if let Some(Hunted::Now(told)) = hunts.get_mut(&red.test) {
                    *told = Some((now.clone(), same.map(|r| r.test.clone())));
                    continue;
                }
                // A follower, say: nothing was written of it since it went red, and once closed nothing else ever would be.
                // A fresh `Now::Gone` also writes the close row after a take-out so Clocks and `q main` drop the gone test.
                // A red told no change and never green since reaches a mend pass only through the watch: it was never
                // marked asked and its NoChange row stands written, so without this arm its green pass closes it with
                // no row for the green line to read.
                if was_asked || self.unwritten(red) || matches!(now, Now::Green(..)) && no_change.contains(&red.test) || matches!(now, Now::Gone { news: true, .. }) {
                    match self.spare(red, now, same.map(|r| &r.test)) {
                        Ok(true) => drop(hunts.remove(&red.test)),
                        Ok(false) => {
                            let rest = Hunted::Rest { round: Some(ctx.board.rounds.load(Ordering::SeqCst)), until_ms: at_ms.saturating_add(self.conf.again_ms) };
                            hunts.insert(red.test.clone(), rest);
                        }
                        Err(_) => {
                            hunts.insert(red.test.clone(), Hunted::StillRed { at_ms });
                        }
                    }
                }
                continue;
            }
            // It took too long, and the red went its way.
            if !was_asked {
                continue;
            }
            match spared.get(&red.test).map(|now| self.spare(red, now, same.map(|r| &r.test))) {
                Some(Ok(true)) => drop(hunts.remove(&red.test)),
                // Said already: it rests, so that it is not asked again at once.
                Some(Ok(false)) => {
                    let rest = Hunted::Rest { round: Some(ctx.board.rounds.load(Ordering::SeqCst)), until_ms: at_ms.saturating_add(self.conf.again_ms) };
                    hunts.insert(red.test.clone(), rest);
                }
                _ => {
                    hunts.insert(red.test.clone(), Hunted::StillRed { at_ms });
                }
            }
        }
        drop(hunts);
        if closed_any {
            *held(&ctx.board.answered_seq) += 1;
            ctx.board.answered_wake.notify_all();
        }
    }

    /// Advances `board.builds` with delta log rows since its watermark, without holding `board.builds` during log I/O.
    fn sync_builds(&self, board: &Board) -> Result<(), Fault> {
        let seen = held(&board.builds).seen;
        let rows = self.log.after(seen, usize::MAX)?;
        if !rows.is_empty() {
            held(&board.builds).advance(&rows);
        }
        Ok(())
    }

    /// Shared bounded wait for a confirmation head anchored at fixed landing index `n0`, detached from the hunt broker.
    /// Never holds `board.builds` across `part.away`, `sleep`, `follow`, or `log.after`.
    /// Not [`crate::joined::wait_confirm_head`]: that one is bounded by the caller's `wall_ms` (take_out.rs passes
    /// `set.wall_ms`, not `types_wall_ms`), ends the wait when its `step` says so, and has no engine-end cancellation.
    fn wait_confirm_head(&self, board: &Board, part: &Participant<'_>, n0: usize) -> Result<Confirm, Fault> {
        part.away(|| {
            let deadline = self.time.now_ms().saturating_add(self.types_wall_ms);
            loop {
                let decision = {
                    let state = held(&board.builds);
                    match state.builds.confirm_head(n0) {
                        ConfirmHead::Good(at, l) => Some(Confirm::Head { at, landed: Box::new(l.clone()), fallback: false }),
                        ConfirmHead::Fallback(at, l) => Some(Confirm::Head { at, landed: Box::new(l.clone()), fallback: true }),
                        ConfirmHead::NoneBuilt => Some(Confirm::NoneBuilt),
                        ConfirmHead::Wait => None,
                    }
                };
                if let Some(res) = decision {
                    return Ok(res);
                }
                if self.time.now_ms() >= deadline {
                    return Ok(Confirm::TimedOut);
                }
                if (self.over)() {
                    return Err(Fault("the engine is ending".into()));
                }
                std::thread::sleep(NAP);
                if (self.over)() {
                    return Err(Fault("the engine is ending".into()));
                }
                self.follow_raw()?;
                self.sync_builds(board)?;
            }
        })
    }

    /// Anchors at the current newest landing index `n0` in `board.builds` and waits for its confirmation head.
    /// Returns `Ok(None)` when main has no landings in the log yet.
    fn wait_latest_confirm_head(&self, board: &Board, part: &Participant<'_>) -> Result<Option<Confirm>, Fault> {
        self.sync_builds(board)?;
        let Some(n0) = held(&board.builds).builds.line.len().checked_sub(1) else {
            return Ok(None);
        };
        self.wait_confirm_head(board, part, n0).map(Some)
    }

    /// The one place that asks whether reds are red at all now, on the confirmation head of main, listed or not: a single test
    /// runs at any commit. In `Pace::BeforeOut`, waits (bounded by `types_wall_ms`) on any unanswered head `>= N0` rather than
    /// falling back to an older head `< N0` that could hide a cure. Those that need no search are returned. In shared calls a pass
    /// only points, and the test alone has to say it again. Neither passes nor failures are written to the log, so a pass closes
    /// no red and a fail on a newer head or beside another test never poisons clocks or feeds a take-out's `Twice` proof on an older head.
    fn look(&self, board: &Board, broker: &HuntBroker<'_>, part: &Participant<'_>, reds: &[Red], pace: Pace) -> Result<Look, Fault> {
        self.look_cancelable(board, broker, part, reds, pace, None)
    }

    fn look_cancelable(&self, board: &Board, broker: &HuntBroker<'_>, part: &Participant<'_>, reds: &[Red], pace: Pace, gate: Option<&Mutex<(bool, Option<u64>)>>) -> Result<Look, Fault> {
        if gate.is_some_and(|g| held(g).0) {
            return Ok(Look::Checked(HashMap::new()));
        }
        let mut now_ms = self.time.now_ms();
        let soon = |l: &Looked| pace == Pace::Search && l.gone.is_none() && now_ms < l.at_ms.saturating_add(LOOK_AGAIN_MS);
        let reds: Vec<&Red> = { let looked = held(&board.looked); reds.iter().filter(|r| !looked.get(&r.test).is_some_and(soon)).collect() };
        let mut spared = HashMap::new();
        if reds.is_empty() {
            return Ok(Look::Checked(spared));
        }
        part.away(|| self.follow_raw())?;
        self.sync_builds(board)?;
        let began = now_ms;
        let head = if pace == Pace::BeforeOut || pace.after() {
            let Some(n0) = held(&board.builds).builds.line.len().checked_sub(1) else {
                return Ok(Look::Checked(spared));
            };
            let confirm = self.wait_confirm_head(board, part, n0)?;
            let waited_to = self.time.now_ms();
            // A look before a take-out waits too, by its own rule: only the looks at open reds are said.
            if pace.after() && waited_to >= began.saturating_add(1000) {
                for red in &reds {
                    if let Some(line) = board.held_line(&red.test, &red.first_red.commit, "the type check of the newest head", began, waited_to) {
                        (self.say)(&line);
                    }
                }
            }
            match confirm {
                Confirm::Head { landed, .. } => {
                    self.sync_builds(board)?;
                    now_ms = self.time.now_ms();
                    landed.place
                }
                Confirm::NoneBuilt => return Ok(Look::Checked(spared)),
                Confirm::TimedOut => return Ok(Look::TimedOut("a newer head's type check did not answer before the wall".into())),
            }
        } else {
            let Some(head) = held(&board.builds).newest_good_place() else {
                return Ok(Look::Checked(spared));
            };
            head
        };
        let prior_gone: Vec<Option<(Oid, u64)>> = {
            let looked = held(&board.looked);
            reds.iter().map(|r| looked.get(&r.test).and_then(|l| l.gone.map(|since| (l.head.clone(), since)))).collect()
        };
        let (seq, head_at, facts) = {
            let state = held(&board.builds);
            let head_at = state.builds.pos(&head.commit);
            let facts: Vec<_> = reds
                .iter()
                .zip(&prior_gone)
                .map(|(red, gone)| {
                    let still_gone = gone.as_ref().is_some_and(|(h, since)| state.still_gone(&red.test, h, *since));
                    let floor = state.fail_floor(&red.test, &red.first_red.commit);
                    (still_gone, floor)
                })
                .collect();
            (state.seen, head_at, facts)
        };
        let mut asks = Vec::new();
        {
            let mut looked = held(&board.looked);
            for ((red, gone_snap), (still_gone, floor)) in reds.iter().zip(&prior_gone).zip(facts) {
                let t = &red.test;
                let last = looked.get(t);
                // Gone stays gone until somebody sees it red again on this head or a newer one.
                if still_gone && last.and_then(|l| l.gone.map(|s| (&l.head, s))) == gone_snap.as_ref().map(|(h, s)| (h, *s)) {
                    spared.insert(t.clone(), Now::Gone { on: head.commit.clone(), news: false });
                    continue;
                }
                // Never ask a head at or before where the log already knows this test failed.
                let already = match pace {
                    Pace::Now | Pace::After | Pace::Cure => false,
                    Pace::Search => last.is_some_and(|l| l.head == head.commit),
                    // No answer there is no red one, and neither is a red after a pass.
                    Pace::BeforeOut | Pace::Proof => last.is_some_and(|l| l.head == head.commit && l.is_red()),
                };
                if head_at > floor && !already {
                    let red = last.and_then(|l| l.red.clone()).filter(|p| p.place.commit != head.commit);
                    let green = last.and_then(|l| l.green.clone());
                    looked.insert(t.clone(), Looked { head: head.commit.clone(), at_ms: now_ms, red, green, gone: None });
                    asks.push(Ask { check: Check::Test(t.clone()), place: head.clone(), why: For::Blame, change: None, wall_ms: self.conf.out.wall_ms });
                }
            }
        }
        let run_solo = matches!(pace, Pace::BeforeOut | Pace::Proof) || (pace.after() && asks.len() == 1);
        let crowd = asks.len() > self.conf.hunts_at_once.max(many::MANY_REDS);
        let gone = |p: &Proof| matches!(&p.answer, Answer::NotAnswered(why) if why == NO_SUCH_TEST || why.starts_with(RAN_NOTHING));
        let passed = |p: &Proof| p.answer == Answer::Passed && p.place == head;
        let not_asked = |t: &TestId| {
            let state = held(&board.builds);
            let mut looked = held(&board.looked);
            // Another look may have set out on a newer head: that one is asked.
            if looked.get(t).is_some_and(|l| l.head == head.commit) {
                if let Some(l) = looked.remove(t).and_then(|l| l.not_asked(|c| state.builds.pos(c))) {
                    looked.insert(t.clone(), l);
                }
            }
        };
        let clear_unmarked = || {
            for ask in &asks {
                if let Check::Test(t) = &ask.check {
                    let unmarked = held(&board.looked).get(t).is_some_and(|l| l.head == head.commit && !l.is_red() && l.gone.is_none());
                    if unmarked {
                        not_asked(t);
                    }
                }
            }
        };
        let mut beside = Vec::new();
        let (said, alone) = if pace == Pace::Cure && run_solo {
            let alone;
            (alone, beside) = broker.run_both(&asks);
            (Vec::new(), alone)
        } else if pace == Pace::BeforeOut || (pace == Pace::After && run_solo) {
            (Vec::new(), broker.run_concrete_gated(&asks, &BTreeSet::new(), Priority::MainFirst, true, gate))
        } else {
            let said = broker.run_concrete_gated(&asks, &BTreeSet::new(), Priority::MainFirst, run_solo, gate);
            if gate.is_some_and(|g| held(g).0) {
                clear_unmarked();
                return Ok(Look::Checked(HashMap::new()));
            }
            let again: Vec<Ask> = asks.iter().filter(|a| said.iter().any(|p| passed(p) && p.check == a.check)).cloned().collect();
            let alone = broker.run_concrete_gated(&again, &BTreeSet::new(), Priority::MainFirst, !crowd, gate);
            (said, alone)
        };
        if gate.is_some_and(|g| held(g).0) {
            clear_unmarked();
            return Ok(Look::Checked(HashMap::new()));
        }
        // No answer is no red one: nothing may go on it, and the next one who wants to go asks this head again.
        if let Some((t, why)) = alone.iter().filter(|p| pace == Pace::BeforeOut && !gone(p)).find_map(|p| if let (Check::Test(t), Answer::NotAnswered(why)) = (&p.check, &p.answer) { Some((t, why)) } else { None }) {
            not_asked(t);
            self.say_look(board, &asks, began, |_| format!("no answer: {why}"))?;
            return Ok(Look::TimedOut(format!("no answer on the newest head: {why}")));
        }
        for p in said.iter().chain(&alone).filter(|p| p.place == head) {
            let Check::Test(t) = &p.check else { continue };
            if gone(p) {
                if let Some(l) = held(&board.looked).get_mut(t).filter(|l| l.head == head.commit) {
                    l.gone = Some(seq);
                }
                spared.insert(t.clone(), Now::Gone { on: head.commit.clone(), news: true });
            }
        }
        // A red that passes there is asked once more at once, and green again closes it, from the first green on. Green once
        // says too little: some are red only now and then. Each is asked alone, up to MANY_REDS and the places for looks; a
        // larger crowd, one bad box, closes on two joint passes, as after a round behind main, which asks no test alone.
        let red: BTreeSet<TestId> = said.iter().chain(&alone).filter(|p| p.answer == Answer::Failed).filter_map(|p| if let Check::Test(t) = &p.check { Some(t.clone()) } else { None }).collect();
        if run_solo {
            let state = held(&board.builds);
            let mut looked = held(&board.looked);
            // One that has passed there as well is asked once more before a take-out.
            for red in said.iter().chain(&alone).filter(|r| r.answer == Answer::Failed && !said.iter().any(|p| passed(p) && p.check == r.check)) {
                let Check::Test(t) = &red.check else { continue };
                if let Some(l) = looked.get_mut(t) {
                    l.heard_red(red, |c| state.builds.pos(c));
                }
            }
        }
        let first: Vec<Proof> = alone.into_iter().filter(passed).collect();
        let twice = |p: &Proof| (pace.after() || crowd) && said.iter().any(|s| s.check == p.check && passed(s));
        let again: Vec<Ask> = asks.iter().filter(|a| first.iter().any(|p| p.check == a.check && !twice(p))).cloned().collect();
        let second = if again.is_empty() || !beside.is_empty() { beside } else { broker.run_concrete_gated(&again, &BTreeSet::new(), Priority::MainFirst, true, gate) };
        if gate.is_some_and(|g| held(g).0) {
            clear_unmarked();
            return Ok(Look::Checked(HashMap::new()));
        }
        for mut p in first {
            let Check::Test(t) = p.check.clone() else { continue };
            let head = p.place.commit.clone();
            {
                let state = held(&board.builds);
                if let Some(l) = held(&board.looked).get_mut(&t) {
                    l.heard_green(&head, |c| state.builds.pos(c));
                }
            }
            let mut closed = twice(&p) || second.iter().any(|s| s.check == p.check && passed(s));
            if closed {
                // One row closes it. The pass in the shared job is none, a neighbor there may have made it, but it was the first.
                let at = said.iter().chain(&second).filter(|s| s.check == p.check && passed(s)).map(|s| s.ended_ms).min().unwrap_or(p.ended_ms);
                p.ended_ms = at.min(p.ended_ms);
                // An unwritten pass cannot close the red, but it still stops this hunt.
                if let Err(Fault(why)) = self.log.append(self.time.now_ms(), Event::Answered(p)) {
                    closed = false;
                    (self.say)(&format!("the pass of {t} on {head} was not written: {why}"));
                }
            }
            spared.insert(t, Now::Green(head, closed));
        }
        if let Err(fault) = self.say_look(board, &asks, began, |t| match spared.get(t) {
            Some(Now::Green(_, false)) => "green".into(),
            Some(Now::Green(_, true)) => "green twice".into(),
            Some(Now::Gone { .. }) => "no such test".into(),
            None if red.contains(t) => "red".into(),
            None => "not shown".into(),
        }) {
            // Losing the timing row must not turn a green or missing test into permission to take a change out.
            if spared.is_empty() {
                return Err(fault);
            }
            (self.say)(&format!("the look's beat was not written: {}", fault.0));
        }
        Ok(Look::Checked(spared))
    }

    /// Writes down what a look asked and how long it took, for who counts the minutes of a take-out. A beat, and of a part
    /// of its own: no clock and no hunt reads it as an answer, and it keeps no part alive.
    fn say_look(&self, board: &Board, asks: &[Ask], began_ms: u64, said: impl Fn(&TestId) -> String) -> Result<(), Fault> {
        let seconds = self.time.now_ms().saturating_sub(began_ms) / 1000;
        let round = board.rounds.load(Ordering::SeqCst);
        let beats: Vec<Event> = asks
            .iter()
            .filter_map(|a| {
                let Check::Test(t) = &a.check else { return None };
                let did = format!("{t} on {}: {}, {seconds} s", a.place.commit, said(t));
                Some(Event::Beat { tally: None, part: LOOK.into(), round, did, ended: None })
            })
            .collect();
        if !beats.is_empty() {
            self.log.append_all(self.time.now_ms(), beats)?;
        }
        Ok(())
    }

    /// No hunt's row stands for this red since it went red, and the log could be read.
    fn unwritten(&self, red: &Red) -> bool {
        self.log.after(0, usize::MAX).is_ok_and(|rows| {
            let began = rows.iter().find(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == red.first_red.commit)).map_or(0, |e| e.seq);
            !rows.iter().any(|e| e.seq > began && matches!(&e.event, Event::Hunted { test, .. } if *test == red.test))
        })
    }

    /// Writes down that a red is not searched, and why. False: that was said before.
    fn spare(&self, red: &Red, now: &Now, same: Option<&TestId>) -> Result<bool, Fault> {
        if matches!(now, Now::Gone { news: false, .. }) {
            return Ok(false);
        }
        let why = now.why();
        let why = same.map_or(why.clone(), |first| format!("{why}{}{first}", take_out::ONE_RED));
        (self.say)(&format!("{}: {why}", red.test));
        self.log.append(self.time.now_ms(), Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: Ending::Cured, guilty: None, why: Some(why) })?;
        Ok(true)
    }

    /// Says by the clock what the hunts are at. A wait that is longer than any run may take is not covered: then the beat stops,
    /// and its last word names what hangs.
    fn hunts_live(&self, board: &Board, reds: usize, hunts: usize, waiting: usize) {
        let did = format!("{reds} reds, {hunts} hunts, {waiting} waiting");
        let did = match board.waits.longest() {
            None => did,
            Some((n, since, what)) => {
                let age = self.time.now_ms().saturating_sub(since);
                if age >= self.conf.out.wall_ms.saturating_mul(2) {
                    return;
                }
                format!("{did}; {n} {AWAITED}, the longest for {} min: {what}", age / 60_000)
            }
        };
        self.beat(board, Part::TakeOut, &did);
    }

    /// Whether this red can run its opening round beside `red_again` or a first look without risking premature side effects.
    fn can_speculate(&self, board: &Board, red: &Red, times: u32, known: Option<&Landed>) -> Result<bool, Fault> {
        if self.conf.hunts_at_once <= 1
            || times > self.conf.behind.reruns
            || known.is_some()
            || (red.last_green.is_none() && red.old_words.is_none())
            || red.between.last().is_none_or(|l| l.place.commit != red.first_red.commit)
            || held(&board.looked).get(&red.test).is_some_and(|l| l.gone.is_some())
        {
            return Ok(false);
        }
        let suspect = |change: &ChangeId| red.between.iter().rfind(|l| l.change == *change);
        let rows = self.log.after(0, usize::MAX)?;
        let has_kept = held(&board.kept)
            .get(&red.test)
            .is_some_and(|k| suspect(&k.change).is_some_and(|l| k.landed.as_ref() == Some(&l.place.commit) && !take_out::is_gone(&rows, l)));
        Ok(!has_kept)
    }

    #[allow(clippy::too_many_arguments)]
    fn one_hunt(&self, ctx: &HuntCtx<'_>, part: Participant<'_>, red: &Red, last: &LastRed, times: u32, since_seq: u64, known: Option<&Landed>, look: Option<Participant<'_>>) {
        // With a look beside it the hunt is held as beside the second red: nothing is written or taken out until both said red.
        let speculate = look.is_some() || self.can_speculate(ctx.board, red, times, known).unwrap_or(false);
        let shaky_green = AtomicBool::new(false);
        let mut spared = None;
        let went = if speculate {
            let spec = SpecGate::new();
            let spec_part = ctx.broker.register(1).pop().unwrap();
            let look_gate: Mutex<(bool, Option<u64>)> = Mutex::default();
            let call_off_look = || {
                let request = {
                    let mut g = held(&look_gate);
                    g.0 = true;
                    g.1.take()
                };
                if let Some(id) = request {
                    ctx.broker.abort_concrete(id);
                }
            };
            std::thread::scope(|s| {
                let spec_ref = &spec;
                let hunt_handle = s.spawn(move || {
                    catch_unwind(AssertUnwindSafe(|| self.hunt_with_spec(ctx, &spec_part, red, known, Some(spec_ref))))
                });
                let look_gate = &look_gate;
                let looks = look.map(|look| {
                    s.spawn(move || {
                        let now = self.first_look(ctx, look, red, look_gate);
                        if let Some(now) = &now {
                            if matches!(now, Now::Green(_, true) | Now::Gone { .. }) {
                                ctx.broker.close_and_call_off(&red.test);
                                *held(&ctx.board.answered_seq) += 1;
                                ctx.board.answered_wake.notify_all();
                            }
                            spec_ref.cancel(ctx.broker, &red.test);
                        }
                        now
                    })
                });
                // A panic flushing answers must cancel and wake the hunt before the scope joins it.
                let confirmed = catch_unwind(AssertUnwindSafe(|| {
                    let again = self.red_again(ctx, &part, red, last, times, since_seq);
                    drop(part); // No thinking slot during log I/O or join, including on unwind.
                    if matches!(&again, Ok(false)) {
                        shaky_green.store(true, Ordering::SeqCst);
                    }
                    if !matches!(again, Ok(true)) {
                        call_off_look();
                    }
                    // First: a look that found it cured has called the second red's job off too.
                    spared = looks.and_then(|l| l.join().ok().flatten());
                    if spared.is_some() || !again? {
                        return Ok(false);
                    }
                    spec.confirm(self.log)?;
                    Ok(true)
                }));
                match confirmed {
                    Ok(Ok(true)) => {
                        let first = if red.last_green.is_none() { ". It was never green, so the change that brought it is looked up first" } else { "" };
                        (self.say)(&format!("looks for the cause of {}: searches among {} suspects{first}", red.test, red.between.len()));
                        hunt_handle.join().unwrap_or_else(Err)
                    }
                    Ok(Ok(false)) => {
                        spec.cancel(ctx.broker, &red.test);
                        let _ = hunt_handle.join();
                        ctx.broker.call_on(&red.test);
                        Ok(Ok(0))
                    }
                    Ok(Err(f)) => {
                        spec.cancel(ctx.broker, &red.test);
                        let _ = hunt_handle.join();
                        ctx.broker.call_on(&red.test);
                        Ok(Err(f))
                    }
                    Err(panic) => {
                        call_off_look();
                        spec.cancel(ctx.broker, &red.test);
                        let _ = hunt_handle.join();
                        ctx.broker.call_on(&red.test);
                        Err(panic)
                    }
                }
            })
        } else {
            let res = catch_unwind(AssertUnwindSafe(|| {
                if self.red_again(ctx, &part, red, last, times, since_seq)? {
                    self.hunt(ctx, &part, red, known)
                } else {
                    shaky_green.store(true, Ordering::SeqCst);
                    Ok(0)
                }
            }));
            drop(part);
            res
        };
        ctx.broker.forget(|t| *t != red.test);
        {
            let mut hunts = held(&ctx.board.hunts);
            // A look closed this red and cut the hunt: before it says that it ends, the red gets the one row it has not got.
            let told = match hunts.get_mut(&red.test) {
                Some(Hunted::Now(told)) => told.take(),
                _ => None,
            };
            // What the look beside this hunt found is written as a look before a hunt writes it, and the red rests the same way.
            if let Some(now) = spared {
                match self.spare(red, &now, None) {
                    Ok(true) => drop(hunts.remove(&red.test)),
                    Ok(false) => {
                        let rest = Hunted::Rest { round: Some(ctx.board.rounds.load(Ordering::SeqCst)), until_ms: self.time.now_ms().saturating_add(self.conf.again_ms) };
                        hunts.insert(red.test.clone(), rest);
                    }
                    Err(Fault(why)) => {
                        (self.say)(&format!("the end of the hunt for {} is not written: {why}", red.test));
                        hunts.insert(red.test.clone(), Hunted::StillRed { at_ms: self.time.now_ms() });
                    }
                }
            } else {
                if let Some((now, same)) = told.filter(|_| self.unwritten(red)) {
                    if let Err(Fault(why)) = self.spare(red, &now, same.as_ref()) {
                        (self.say)(&format!("the end of the hunt for {} is not written: {why}", red.test));
                    }
                }
                let rest = match went {
                    Ok(Ok(rest)) => rest,
                    // Not a fault: it was cut off because there is nothing left to find.
                    Ok(Err(_)) if ctx.broker.is_closed(&red.test) => {
                        (self.say)(&format!("the hunt for {} ends: its red has closed", red.test));
                        0
                    }
                    Ok(Err(Fault(why))) => {
                        if !(self.over)() {
                            (self.say)(&format!("the hunt for {}: {why}", red.test));
                        }
                        if why.starts_with(crate::words::BLIND) { TILL_SIGHT } else { self.conf.again_ms }
                    }
                    Err(_) => {
                        (self.say)(&format!("the hunt for {} ended in a panic", red.test));
                        self.conf.again_ms
                    }
                };
                // What came of a hunt that ended well is in the log, and says when the next one is due.
                if rest == 0 {
                    hunts.remove(&red.test);
                } else {
                    let has_kept = held(&ctx.board.kept).contains_key(&red.test);
                    let round = (!has_kept && rest != TILL_SIGHT).then(|| ctx.board.rounds.load(Ordering::SeqCst));
                    hunts.insert(red.test.clone(), Hunted::Rest { round, until_ms: self.time.now_ms().saturating_add(rest) });
                }
            }
            if !matches!(hunts.get(&red.test), Some(Hunted::Now(_))) {
                ctx.broker.reopen(&red.test);
            }
        }
        if shaky_green.load(Ordering::SeqCst) {
            self.confirm_shaky_green(ctx, red, last);
        }
    }

    fn confirm_shaky_green(&self, ctx: &HuntCtx<'_>, red: &Red, last: &LastRed) {
        let Ok(rows) = self.log.after(0, usize::MAX) else { return; };
        if !rows.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place == last.place)) {
            return;
        }
        let check = Check::Test(red.test.clone());
        let (mut saw_red, mut greens, mut tried_after_green) = (false, 0u32, false);
        let mut green_runners: BTreeSet<String> = BTreeSet::new();
        for e in &rows {
            match &e.event {
                Event::PassedBatch(b) if b.place == last.place && b.tests.iter().any(|t| t.test == red.test) => {
                    if saw_red {
                        greens = greens.saturating_add(1);
                        if !b.runner.is_empty() {
                            green_runners.insert(b.runner.clone());
                        }
                    }
                }
                Event::Answered(p) if p.check == check && p.place == last.place => match p.answer {
                    Answer::Failed => {
                        (saw_red, greens, tried_after_green) = (true, 0, false);
                        green_runners.clear();
                    }
                    Answer::Passed if saw_red => {
                        greens = greens.saturating_add(1);
                        if !p.runner.is_empty() {
                            green_runners.insert(p.runner.clone());
                        }
                    }
                    Answer::NotAnswered(_) if saw_red && greens >= 1 => tried_after_green = true,
                    _ => {}
                },
                _ => {}
            }
        }
        if !saw_red || greens != 1 || tried_after_green {
            return;
        }
        let not_on = if self.shop.one_place() { BTreeSet::new() } else { green_runners };
        let ask = Ask { check, place: last.place.clone(), why: For::Blame, change: None, wall_ms: self.conf.behind.wall_ms };
        let Some(confirm_part) = ctx.broker.register(1).pop() else { return; };
        let got = ctx.broker.run_concrete_gated(std::slice::from_ref(&ask), &not_on, Priority::Normal, true, None);
        drop(confirm_part);
        if let Some(said) = got.into_iter().find(|p| p.check == ask.check && p.place == ask.place) {
            if self.log.append(self.time.now_ms(), Event::Answered(said)).is_ok() {
                *held(&ctx.board.answered_seq) += 1;
                ctx.board.answered_wake.notify_all();
            }
        }
    }

    /// The second look at a red, on another box, while the round that saw it goes on. A pass there is an unsteady test, and
    /// nothing is hunted. What it says is in the log, so the round asks it no more. `times`: red so often since its last pass.
    /// If `behind`'s concurrent rerun answers first in the log, this calls off its slower duplicate job and proceeds at once.
    fn red_again(&self, ctx: &HuntCtx<'_>, _part: &Participant<'_>, red: &Red, last: &LastRed, mut times: u32, mut since_seq: u64) -> Result<bool, Fault> {
        let check = Check::Test(red.test.clone());
        let ask = Ask { check: check.clone(), place: last.place.clone(), why: For::Blame, change: None, wall_ms: self.conf.behind.wall_ms };
        let scan_log = |from: &mut u64, cur_times: &mut u32| -> Result<Option<bool>, Fault> {
            let rows = self.log.after(*from, usize::MAX)?;
            if let Some(last_row) = rows.last() {
                *from = last_row.seq;
            }
            for e in &rows {
                match &e.event {
                    Event::PassedBatch(b) if b.place == last.place && b.tests.iter().any(|t| t.test == red.test) => return Ok(Some(false)),
                    Event::Answered(p) if p.check == check && p.place == last.place => match p.answer {
                        Answer::Passed => return Ok(Some(false)),
                        Answer::Failed if self.shop.one_place() || !last.runners.contains(&p.runner) => {
                            *cur_times += 1;
                            if *cur_times > self.conf.behind.reruns {
                                return Ok(Some(true));
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            Ok(None)
        };
        let mut none = 0;
        while times <= self.conf.behind.reruns {
            // An answer appended after the scan's snapshot must wake the watcher, not become its baseline.
            let seen_gen = *held(&ctx.board.answered_seq);
            if let Some(decided) = scan_log(&mut since_seq, &mut times)? {
                return Ok(decided);
            }
            let gate: Mutex<(bool, Option<u64>)> = Mutex::default();
            let done = AtomicBool::new(false);
            let decided_by_log: Mutex<Option<bool>> = Mutex::default();
            // Proof check: always run alone so a neighbor in a shared job can never turn a passing test red on a second box.
            // Prioritized ahead of bisection so all surviving reds clear `red_again` and enter the search as one shared wave.
            let got = std::thread::scope(|s| {
                let watcher = s.spawn(|| {
                    let (mut watch_seq, mut watch_times, mut watch_gen) = (since_seq, times, seen_gen);
                    loop {
                        let mut g = held(&ctx.board.answered_seq);
                        while *g == watch_gen && !done.load(Ordering::SeqCst) {
                            g = ctx.board.answered_wake.wait(g).unwrap_or_else(PoisonError::into_inner);
                        }
                        if done.load(Ordering::SeqCst) {
                            return;
                        }
                        watch_gen = *g;
                        drop(g);
                        if let Ok(Some(decided)) = scan_log(&mut watch_seq, &mut watch_times) {
                            *held(&decided_by_log) = Some(decided);
                            let req_id = {
                                let mut gg = held(&gate);
                                gg.0 = true;
                                gg.1.take()
                            };
                            if let Some(id) = req_id {
                                ctx.broker.abort_concrete(id);
                            }
                            return;
                        }
                    }
                });
                let got = ctx.broker.run_concrete_gated(std::slice::from_ref(&ask), &last.runners, Priority::RedAgain, true, Some(&gate));
                {
                    let _g = held(&ctx.board.answered_seq);
                    done.store(true, Ordering::SeqCst);
                    ctx.board.answered_wake.notify_all();
                }
                let _ = watcher.join();
                got
            });
            let pre_decided = scan_log(&mut since_seq, &mut times)?;
            let log_decided = (*held(&decided_by_log)).or(pre_decided);
            let said = got.into_iter().find(|p| p.check == ask.check && p.place == ask.place);
            let Some(said) = said else {
                if let Some(decided) = log_decided {
                    return Ok(decided);
                }
                return Err(Fault("a red was asked again and nobody answered".into()));
            };
            let wrote = self.log.append(self.time.now_ms(), Event::Answered(said.clone()))?;
            since_seq = since_seq.max(wrote);
            match said.answer {
                Answer::Failed => {
                    times += 1;
                    if log_decided == Some(false) {
                        return Ok(false);
                    }
                }
                Answer::Passed => return Ok(false),
                Answer::NotAnswered(why) if log_decided.is_some() => {
                    let _ = why;
                    return Ok(log_decided.unwrap());
                }
                Answer::NotAnswered(why) if none >= self.conf.out.ask_again => return Err(Fault(format!("no second look: {why}"))),
                Answer::NotAnswered(_) => none += 1,
            }
        }
        Ok(true)
    }

    /// How long this red rests now. Not at all: a change went out, or main is green again, or it is not what is known already.
    fn hunt(&self, ctx: &HuntCtx<'_>, part: &Participant<'_>, red: &Red, known: Option<&Landed>) -> Result<u64, Fault> {
        self.hunt_with_spec(ctx, part, red, known, None)
    }

    fn hunt_with_spec(&self, ctx: &HuntCtx<'_>, part: &Participant<'_>, red: &Red, known: Option<&Landed>, spec: Option<&SpecGate>) -> Result<u64, Fault> {
        let board = ctx.board;
        let spec_log = spec.map(|g| SpeculativeLog::new(self.log, g));
        let log: &dyn Log = spec_log.as_ref().map_or(self.log, |l| l as &dyn Log);
        let run = BatchedRun::new_with_spec(self, board, ctx.broker, part, spec);
        let enter = BatchedEnter::new_with_spec(self, board, part, spec);
        let has = |place: &Place, test: &TestId| -> Result<bool, Fault> {
            let now = self.time.now_ms();
            part.away(|| board.lists.has(&place.commit, test, || board.waits.during(now, format!("the tests of {}", place.commit), || self.shop.list(place))))
        };
        let blame = Blame { set: self.conf.out.clone(), run: &run, has: &has, trees: ctx.trees, reach: self.reach, enter: &enter, log, time: self.time, going: &board.going };
        let because = Because::Test(red.test.clone());
        // Of two landings of one name among the suspects the newer one.
        let suspect = |change: &ChangeId| red.between.iter().rfind(|l| l.change == *change);
        let keep = |change: ChangeId| {
            let landed = suspect(&change).map(|l| l.place.commit.clone());
            drop(held(&board.kept).insert(red.test.clone(), Found { change, landed }));
        };
        // What was found for an older red, or is out since, says nothing of this one.
        let rows = self.log.after(0, usize::MAX)?;
        let kept = held(&board.kept).get(&red.test).filter(|k| suspect(&k.change).is_some_and(|l| k.landed.as_ref() == Some(&l.place.commit) && !take_out::is_gone(&rows, l))).cloned();
        // Nobody else was asked with this red about what is found, so nobody has said the same.
        let nobody_else = || ctx.broker.groups(|groups| groups.iter_mut().filter(|g| g.lead == red.test).for_each(|g| g.with.values_mut().for_each(|whole| *whole = false)));
        let of_another = kept.is_none();
        let kept = kept.or_else(|| known.map(|l| Found { change: l.change.clone(), landed: Some(l.place.commit.clone()) }));
        // What waits for the word of a person costs nothing meanwhile.
        let named = |change: &ChangeId, why: &str| {
            (self.say)(&format!("STAYS: {} is guilty of {}: {why}", change.0, red.test));
            Ok(self.conf.again_ms)
        };
        // What was to go and did not. It stays named where nobody could ask main.
        let not_now = |change: &ChangeId, end: &End, on: Option<&Oid>, spared: Option<&str>| {
            let why = spared.map(str::to_owned).or_else(|| on.map(|on| format!("the test passed on {on}, which is newer than every head it is red on"))).unwrap_or_else(|| format!("{end:?}"));
            (self.say)(&format!("hunt {}: {} was to go out, and no more goes: {why}", red.test, change.0));
            if *end == End::Cured {
                if let Some(why) = spared {
                    let row = Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: Ending::Cured, guilty: None, why: Some(why.to_owned()) };
                    return self.log.append(self.time.now_ms(), row).map(|_| 0);
                }
                return blame.ended_on(red, end, None, on, None).map(|()| 0);
            }
            keep(change.clone());
            Ok(self.conf.again_ms)
        };
        if let Some(Found { change, .. }) = kept {
            let full = blame.room_in_ms()?.max(blame.again_in_ms(red, std::slice::from_ref(&change))?);
            if full > 0 {
                return Ok(full);
            }
            held(&board.kept).remove(&red.test);
            // Found an hour ago or for another red: one round on the newest head says whether it holds here and now, and no new search.
            let head = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(&l.place) } else { None });
            let paths = match head.zip(suspect(&change)).map(|(head, l)| self.trees.without(head, &[l])).transpose()? {
                Some(Made::Clash(paths)) => paths,
                _ => Vec::new(),
            };
            match self.with_those_on_it(self.enter, &board.going, &change, &paths, &because, false, Some((&blame, red, &run)))? {
                Fell::NotNow(end, on, spared) => return not_now(&change, &end, on.as_ref(), spared.as_deref()),
                Fell::Out => {
                    (self.say)(&format!("hunt {}: {} was found before, is red again, and goes now", red.test, change.0));
                    return blame.ended(red, &End::Out { changes: vec![change], together: Vec::new() }, None).map(|()| 0);
                }
                Fell::Named(why) => {
                    if of_another {
                        nobody_else();
                    }
                    blame.ended(red, &End::Held { change: change.clone(), why: Hold::AsksAWord(why.clone()) }, None)?;
                    return named(&change, &why);
                }
                Fell::Stays => {}
            }
            // Two causes: the search of its own waits its turn among those that are not of this change either.
            if let Some(l) = known.filter(|l| l.change == change) {
                held(&board.apart).insert((red.test.clone(), l.place.commit.clone()));
                return Ok(0);
            }
        }
        // The look at main goes beside each round of the search ([BisectPick::beside]) and holds none up. A test that was not
        // there when it was looked for last is looked for first: mostly that takes no job, and it rests.
        if held(&board.looked).get(&red.test).is_some_and(|l| l.gone.is_some()) {
            if let Look::Checked(mut spared) = self.look(board, ctx.broker, part, std::slice::from_ref(red), Pace::Search)? {
                if let Some(now) = spared.remove(&red.test) {
                    return Ok(if self.spare(red, &now, None)? { 0 } else { self.conf.again_ms });
                }
            }
        }
        if spec.is_none() {
            let first = if red.last_green.is_none() { ". It was never green, so the change that brought it is looked up first" } else { "" };
            (self.say)(&format!("looks for the cause of {}: searches among {} suspects{first}", red.test, red.between.len()));
        }
        let hunt = blame.hunt_with_picker(red, Some(&run))?;
        let (rounds, runs) = (hunt.rounds, hunt.proofs.len());
        if hunt.by_itself {
            nobody_else();
        }
        if let End::Held { ref change, why: Hold::Clash(_) } = hunt.end {
            let wait = blame.again_in_ms(red, std::slice::from_ref(change))?;
            if wait > 0 {
                (self.say)(&format!("hunt {}: {} is found, and is asked once more in {} s", red.test, change.0, wait / 1000));
                keep(change.clone());
                return Ok(wait);
            }
        }
        let found = match hunt.end {
            End::Out { .. } | End::Cured => true,
            End::Held { ref change, why: Hold::Clash(ref paths) } => match self.with_those_on_it(self.enter, &board.going, change, paths, &because, false, Some((&blame, red, &run)))? {
                Fell::NotNow(end, on, spared) => return not_now(change, &end, on.as_ref(), spared.as_deref()),
                Fell::Out => true,
                Fell::Stays => false,
                Fell::Named(why) => {
                    blame.ended_on(red, &End::Held { change: change.clone(), why: Hold::AsksAWord(why.clone()) }, hunt.says.as_deref(), None, hunt.back)?;
                    return named(change, &why);
                }
            },
            End::Held { ref change, why: Hold::AsksAWord(ref why) } => return named(change, why),
            _ => false,
        };
        if let End::Held { ref change, why: Hold::Clash(ref paths) } = hunt.end {
            if found {
                blame.ended_on(red, &End::Out { changes: vec![change.clone()], together: Vec::new() }, hunt.says.as_deref(), None, hunt.back)?;
            } else {
                self.repair_forward(red, change, paths)?;
            }
        }
        if let End::Held { ref change, why: Hold::NoBuild(ref why) } = hunt.end {
            (self.say)(&format!("STAYS: {} is guilty of {}, and nothing goes out: {why}", change.0, red.test));
        }
        if hunt.end == End::Unsteady {
            let who: Vec<String> = red.between.iter().map(|l| format!("{} of {}", l.change.0, l.author)).collect();
            (self.say)(&format!("SHAKY: {} is red and green on one head. Nobody is accused and nothing goes out. If one of these brought it, its author cures the test: {}", red.test, who.join(", ")));
        }
        (self.say)(&format!("hunt {}: {} suspects, {rounds} rounds, {runs} runs: {:?}; done: {found}", red.test, red.between.len(), hunt.end));
        let wait = match hunt.end {
            End::Held { why: Hold::HourIsFull(_), .. } => blame.room_in_ms()?,
            End::Held { why: Hold::RedOnce(wait), .. } => wait,
            _ => 0,
        };
        if let (End::Held { change, .. }, true) = (hunt.end, wait > 0) {
            keep(change);
            return Ok(wait);
        }
        Ok(if found { 0 } else { self.conf.again_ms })
    }

    /// `enter`: the way out, held where the machine has a say of its own about the push ([mend::SinceBroken]).
    #[allow(clippy::too_many_arguments)]
    fn named(&self, enter: &dyn Enter, going: &Going, change: &ChangeId, by: &Named, why: &str, read_first: bool) -> Result<(), Fault> {
        (self.follow)()?;
        let end = {
            let landed = self.log.after(0, usize::MAX)?.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { (l.change == *change).then(|| l.clone()) } else { None });
            let _leaving = going.begin(&landed);
            by_word_read_first(change, by, why, read_first, enter, self.log)?
        };
        let by = by.as_str();
        match end {
            End::Out { .. } | End::Cured => {}
            End::Held { why: Hold::Clash(ref paths), .. } => {
                match self.with_those_on_it(enter, going, change, paths, &Because::Word { by: by.into(), why: why.into() }, read_first, None)? {
                    Fell::Out => {}
                    Fell::Named(why) => return Err(Fault(why)),
                    // Only a test can be cured, and nobody named one.
                    Fell::Stays | Fell::NotNow(..) => {
                        let where_ = if paths.is_empty() { "on its own lane".into() } else { format!("in {paths:?}") };
                        return Err(Fault(format!("{} is named by {by} and later changes stand on it {where_}", change.0)));
                    }
                }
            }
            other => return Err(Fault(format!("{} is named by {by} and stays on main: {other:?}", change.0))),
        }
        Ok(())
    }

    /// Too much stands on a guilty change, or it does not come apart: it stays, and its author is asked for the repair on top of
    /// main. Said once for each landing of it.
    fn repair_forward(&self, red: &Red, change: &ChangeId, paths: &[String]) -> Result<(), Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let last = rows.iter().rev().find_map(|e| match &e.event {
            Event::Stays { change: c, by, why, .. } if c == change && !crate::bad::is_withdrawal(by, why) => Some(None),
            Event::Landed(l) if l.change == *change => Some(Some(l.author.clone())),
            _ => None,
        });
        let Some(Some(author)) = last else { return Ok(()) };
        if red.between.iter().rfind(|l| l.change == *change).is_none_or(|l| take_out::is_gone(&rows, l)) {
            return Ok(());
        }
        let where_ = if paths.is_empty() { "on its own lane".into() } else { format!("in {}", paths.join(" ")) };
        let why = format!(
            "{} is red with it. It does not come out with the at most {} later changes that may go with it, {where_}. {}",
            red.test, self.conf.fall_with, take_out::say_repairs(&author)
        );
        (self.say)(&format!("STAYS: {}: {why}", change.0));
        self.log.append(self.time.now_ms(), Event::Stays { change: change.clone(), by: FALL_WORD.into(), since_ms: self.time.now_ms(), why, read_first: false }).map(drop)
    }

    /// Writes down once that the row leaves a guilty change on main: its lead hears it by this row.
    fn kept_by_row(&self, change: &ChangeId, why: &str) -> Result<(), Fault> {
        let said = |e: &Entry| matches!(&e.event, Event::Stays { change: c, why, .. } if c == change && why.contains(take_out::BY_ROW));
        if self.log.after(0, usize::MAX)?.iter().any(said) {
            return Ok(());
        }
        self.log.append(self.time.now_ms(), Event::Stays { change: change.clone(), by: FALL_WORD.into(), since_ms: self.time.now_ms(), why: why.to_owned(), read_first: false }).map(drop)
    }

    /// Takes a guilty change out together with the later ones that stand on it, the newest first. For a test the
    /// evidence is asked here: red on the newest head, green without all of them. False: nothing went out. For a test
    /// it is the landing among its suspects that goes, and for a word the newest one. Once the guilty one is out (or if
    /// retries end after taking innocent ones out), puts each innocent one back once, oldest landed first, through the
    /// ordinary door. The later landings of its lane go too, and stay out, only where nothing speaks against it: they
    /// never keep the guilty one on main.
    #[allow(clippy::too_many_arguments)]
    fn with_those_on_it(&self, word: &dyn Enter, going: &Going, change: &ChangeId, paths: &[String], because: &Because, read_first: bool, hunt: Option<(&Blame<'_>, &Red, &dyn BisectPick)>) -> Result<Fell, Fault> {
        let mut paths = paths.to_vec();
        let mut taken: Vec<(Landed, Oid, bool)> = Vec::new();
        // For a main that does not build the proof is of the guilty one alone, and the door checks no build then.
        let mut lane = hunt.is_some() || !matches!(because, Because::Word { by, .. } if is_own_word(by));
        let enter: &dyn Enter = hunt.map_or(word, |(blame, _, _)| blame.enter);
        let mut out = None;
        // Main moved on under it: what stands on the guilty one is looked up again at once, a bounded number of times.
        let mut tries = 0;
        while out.is_none() && tries <= self.conf.out.ask_again {
            let with_lane = lane;
            match self.fall(going, enter, change, &mut paths, because, read_first, hunt, &mut lane, &mut taken) {
                Ok(Some(done)) => out = Some(Ok(done)),
                // The first try without its lane is none of those that main moved on under.
                Ok(None) => tries += usize::from(with_lane == lane),
                Err(fault) => out = Some(Err(fault)),
            }
        }
        let result = out.unwrap_or_else(|| {
            (self.say)(&format!("{} is guilty and stays: each time another one landed or went out on {paths:?} first", change.0));
            Ok(Fell::Stays)
        });
        // Those of its lane stay out only beside the guilty one.
        let stay_out = lane && matches!(result, Ok(Fell::Out));
        let taken: Vec<(Landed, Oid)> = taken.into_iter().filter(|(.., of_lane)| !(*of_lane && stay_out)).map(|(l, out, _)| (l, out)).collect();
        if !taken.is_empty() {
            if let Err(why) = self.put_back(enter, change, taken) {
                (self.say)(&format!("putting innocent changes back after {} failed: {}", change.0, why.0));
            }
        }
        result
    }

    /// One try. None: main moved on meanwhile, or something speaks against taking the later landings of its `lane` along, and
    /// the next try goes without them.
    #[allow(clippy::too_many_arguments)]
    fn fall(&self, going: &Going, enter: &dyn Enter, change: &ChangeId, paths: &mut Vec<String>, because: &Because, read_first: bool, hunt: Option<(&Blame<'_>, &Red, &dyn BisectPick)>, lane: &mut bool, taken: &mut Vec<(Landed, Oid, bool)>) -> Result<Option<Fell>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let landed: Vec<&Landed> = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None }).collect();
        let suspect = hunt.map(|(_, red, _)| red.between.iter().rfind(|l| l.change == *change).map(|l| &l.place.commit));
        let is = |l: &&Landed| l.change == *change && suspect.is_none_or(|of| of == Some(&l.place.commit));
        let Some(at) = landed.iter().rposition(is).filter(|at| !take_out::is_gone(&rows, landed[*at])) else { return Ok(Some(Fell::Stays)) };
        let Some(head) = landed.last().map(|l| l.place.clone()) else { return Ok(Some(Fell::Stays)) };
        let guilty = landed[at];
        let guilty_lane = crate::desk::branch_of(&guilty.change);
        let is_same_lane = |l: &Landed| *lane && l.undoes.is_none() && crate::desk::branch_of(&l.change) == guilty_lane && !take_out::is_gone(&rows, l);
        let mut must: Vec<(usize, &Landed)> = landed.iter().enumerate().skip(at + 1).rev().filter(|(_, l)| is_same_lane(l)).map(|(i, l)| (i, *l)).collect();
        let alone = |lane: &mut bool, why: &str, taken: &[(Landed, Oid, bool)]| -> Result<(), Fault> {
            *lane = false;
            (self.say)(&format!("the later landings of its lane do not go out with {}: {why}", change.0));
            if taken.iter().any(|(.., of_lane)| *of_lane) {
                self.log.append(self.time.now_ms(), Event::Beat { tally: None, part: TAKE_OUT.into(), round: 0, did: crate::words::say_lane_alone(change), ended: None })?;
            }
            Ok(())
        };
        let not = if must.len() > self.conf.fall_with {
            Some(format!("they are {}, and at most {} may", must.len(), self.conf.fall_with))
        } else {
            must.iter().find_map(|(_, l)| Some(format!("{} {}", l.change.0, self.conf.out.stays(l)?)))
        };
        if let Some(not) = not {
            alone(lane, &not, taken)?;
            must.clear();
        }
        // What clashes with its lane says nothing of the guilty one alone.
        let mut near = paths.clone();
        let must_commits: BTreeSet<&Oid> = must.iter().map(|(_, l)| &l.place.commit).collect();
        let mut found = None;
        if !must.is_empty() {
            let group: Vec<&Landed> = must.iter().map(|(_, l)| *l).collect();
            let all: Vec<&Landed> = group.iter().copied().chain([guilty]).collect();
            match self.trees.without(&head, &all)? {
                Made::Place(without) => found = Some((group, without)),
                Made::Clash(more) => {
                    for p in more {
                        if !near.contains(&p) {
                            near.push(p);
                        }
                    }
                }
            }
        }
        if found.is_none() {
            let on_it = |(_, l): &(usize, &&Landed)| {
                l.undoes.is_none()
                    && !must_commits.contains(&l.place.commit)
                    && near.iter().any(|p| l.touched.paths.contains(p))
                    && !take_out::is_gone(&rows, l)
            };
            let extra: Vec<(usize, &Landed)> = landed.iter().enumerate().skip(at + 1).rev().filter(on_it).map(|(i, l)| (i, *l)).collect();
            let room = self.conf.fall_with - must.len();
            // None or one extra, if that is enough; else all extras from the newest down (always with all same-lane followers).
            let none = must.is_empty().then(Vec::new).into_iter();
            let alone = none.chain(extra.iter().map(|l| vec![*l]));
            let many = (2..=extra.len()).map(|n| extra[..n].to_vec());
            for mut pick in alone.chain(many).filter(|g| g.len() <= room) {
                pick.extend_from_slice(&must);
                pick.sort_unstable_by_key(|(i, _)| std::cmp::Reverse(*i));
                let group: Vec<&Landed> = pick.into_iter().map(|(_, l)| l).collect();
                let all: Vec<&Landed> = group.iter().copied().chain([guilty]).collect();
                if let Made::Place(without) = self.trees.without(&head, &all)? {
                    found = Some((group, without));
                    break;
                }
            }
        }
        let Some((mut group, mut without)) = found else {
            if must.is_empty() {
                return Ok(Some(Fell::Stays));
            }
            alone(lane, "main does not come apart without them", taken)?;
            return Ok(None);
        };
        // One that touched the same file and does not stand on it stays: main comes apart without it going.
        // Try oldest first: if B stands on an innocent A, keeping A while B is still removed lets B stay next.
        // Same-lane followers always go with the guilty change even when they share no lines.
        for l in group.clone().into_iter().rev() {
            if must_commits.contains(&l.place.commit) {
                continue;
            }
            let less: Vec<&Landed> = group.iter().copied().filter(|g| g.place.commit != l.place.commit).collect();
            let all: Vec<&Landed> = less.iter().copied().chain([guilty]).collect();
            if let Made::Place(place) = self.trees.without(&head, &all)? {
                (group, without) = (less, place);
            }
        }
        // The same evidence as for one change alone.
        let leaving = going.begin(group.iter().copied().chain([guilty]));
        let mut red_on = vec![head.commit.clone()];
        if let Some((blame, red, looks)) = hunt {
            let all: Vec<Landed> = group.iter().copied().chain([guilty]).cloned().collect();
            let may_go = blame.may_go(red, &all, &head, &without)?;
            if let Some(on) = blame.cured_on(red)? {
                return Ok(Some(Fell::NotNow(End::Cured, Some(on), None)));
            }
            // Another one that went out meanwhile may have been enough: then the red is asked again, if it is still there.
            if !may_go {
                if must.is_empty() {
                    return Ok(Some(Fell::Stays));
                }
                alone(lane, "the red is not shown to end without them all, or the hour has no room for so many", taken)?;
                return Ok(None);
            }
            red_on.extend(looks.seen_red(&red.test).map(|p| p.place.commit));
            if !blame.holds(red, &head.commit, &leaving)? {
                return Ok(None);
            }
        }
        // Asked of all before the first one goes. A person's word is enough for it, the machine's is not.
        let machine = !matches!(because, Because::Word { by, .. } if !is_own_word(by));
        if let Some((l, why)) = group.iter().copied().chain([guilty]).filter(|_| machine).find_map(|l| Some((l, self.conf.out.stays(l)?))) {
            if !must.is_empty() && l.place.commit != guilty.place.commit {
                alone(lane, &format!("{} stands on them and {why}", l.change.0), taken)?;
                return Ok(None);
            }
            let said = take_out::asks_a_word(change, l, &why);
            // A search writes how it ended. Without one, only this row tells anybody.
            if hunt.is_none() && self.conf.out.by_row(l).is_some() {
                self.kept_by_row(change, &said)?;
            }
            return Ok(Some(Fell::Named(said)));
        }
        // A later landing of the same lane may have arrived since `head` was read: retry so it goes out too (or cures the red).
        let new_same_lane = |lane: bool| -> Result<bool, Fault> {
            let now_rows = self.log.after(0, usize::MAX)?;
            Ok(lane && now_rows
                .iter()
                .rev()
                .filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None })
                .take_while(|l| l.place.commit != head.commit)
                .any(|l| l.undoes.is_none() && crate::desk::branch_of(&l.change) == guilty_lane && !take_out::is_gone(&now_rows, l)))
        };
        if new_same_lane(*lane)? {
            return Ok(None);
        }
        let falls = Because::Word { by: FALL_WORD.into(), why: format!("{STANDS_ON}{}{WHICH_GOES_OUT}{because:?}", change.0) };
        let same_lane_falls = Because::Word { by: FALL_WORD.into(), why: format!("{SAME_LANE}{}{WHICH_GOES_OUT}{because:?}", change.0) };
        // For a test each push is held against what main took since the newest head it was seen red on ([AtPush]).
        let green = RefCell::new(None);
        let spared = RefCell::new(None);
        let mut ask = hunt.map(|(_, red, looks)| {
            let (green, spared) = (&green, &spared);
            move || match looks.still_red(red, false)? {
                StillRed::Red(on) => Ok(on),
                StillRed::Cured(on) => {
                    *green.borrow_mut() = on;
                    Err(Stop::End(End::Cured))
                }
                StillRed::Spared(why) => {
                    *spared.borrow_mut() = Some(why);
                    Err(Stop::End(End::Cured))
                }
                StillRed::TimedOut(why) => Err(Stop::End(End::Open(why))),
            }
        });
        let mut at_push = hunt.zip(ask.as_mut()).map(|((_, red, _), ask)| AtPush::new(&red.test, red_on, self.log, self.time, ask)).transpose()?;
        for (l, why, rf) in group
            .iter()
            .map(|l| (*l, if must_commits.contains(&l.place.commit) { &same_lane_falls } else { &falls }, false))
            .chain([(guilty, because, read_first)])
        {
            // Each way out takes a while too, and a round behind main may say it meanwhile.
            if let Some(on) = hunt.map(|(blame, red, _)| blame.cured_on(red)).transpose()?.flatten() {
                return Ok(Some(Fell::NotNow(End::Cured, Some(on), None)));
            }
            let end = match at_push.as_mut() {
                // Red still after a stopped push: main is looked at again for the lane, and the take-out goes on.
                Some(at) => loop {
                    match at.push(enter, l, guilty, why, rf) {
                        Ok(Some(end)) => break end,
                        Ok(None) if new_same_lane(*lane)? => return Ok(None),
                        Ok(None) => {}
                        Err(Stop::End(e)) => return Ok(Some(Fell::NotNow(e, green.take(), spared.take()))),
                        Err(Stop::Fault(f)) => return Err(f),
                    }
                },
                None => enter.undo_at_read_first(&l.change, &l.place.commit, why, rf)?,
            };
            match end {
                Some(Entered::Landed(out)) => {
                    if l.place.commit != guilty.place.commit {
                        taken.push((l.clone(), out.place.commit, must_commits.contains(&l.place.commit)));
                    }
                }
                None => return Ok(None),
                Some(Entered::Refused(Refusal::Conflict { paths: more, .. })) => {
                    paths.extend(more);
                    return Ok(None);
                }
                // Another lane uses what a later one of this lane brought.
                Some(Entered::Refused(why)) if !must.is_empty() && l.place.commit != guilty.place.commit => {
                    alone(lane, &format!("main refused the take-out of {}: {why:?}", l.change.0), taken)?;
                    return Ok(None);
                }
                Some(Entered::Refused(why)) => return Err(Fault(format!("main refused the take-out of {}: {why:?}", l.change.0))),
            }
        }
        Ok(Some(Fell::Out))
    }

    /// Puts back each innocent landing that went out only because it stood on `guilty`:
    /// one try each (never a loop), oldest landed first (reverse of take-out order), through the ordinary door,
    /// with a beat recording each outcome so the author's "went out" notice waits for this try.
    fn put_back(&self, enter: &dyn Enter, guilty: &ChangeId, taken: Vec<(Landed, Oid)>) -> Result<(), Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let already_tried = |out: &Oid| {
            rows.iter().any(|e| matches!(&e.event, Event::Beat { did, .. } if crate::words::reentered(did).is_some_and(|r| r.out == *out)))
        };
        let mut seen = BTreeSet::new();
        for (landed, out) in taken.into_iter().rev() {
            if !seen.insert(landed.place.commit.clone()) || already_tried(&out) {
                continue;
            }
            let named = named_since(&self.log.after(0, usize::MAX)?, &landed);
            let tried = match &named {
                Some((by, why, _)) => Ok(Some(Entered::Refused(Refusal::NotAllowed(format!("{by} took it out by its name: {why}"))))),
                None => enter.reenter(&landed.change, &landed.place.commit),
            };
            let end = match tried {
                Ok(Some(Entered::Landed(back))) => {
                    // Named while it was checked: whoever named it was told that it is out, and out it goes.
                    if let Some((by, why, rf)) = named_since(&self.log.after(0, usize::MAX)?, &landed) {
                        let gone = if back.change == landed.change { enter.undo_at_read_first(&back.change, &back.place.commit, &Because::Word { by: by.clone(), why }, rf) } else { Ok(None) };
                        match gone {
                            Ok(Some(Entered::Landed(_))) => (self.say)(&format!("{} goes out again: {by} took it out by its name meanwhile", landed.change.0)),
                            not => (self.say)(&format!("!!!! {} is back on main by {} and {by} took it out by its name. Next: undo {}: {not:?}", landed.change.0, back.place.commit, back.change.0)),
                        }
                    }
                    (self.say)(&format!("put {} back on main as {} after {} went out", landed.change.0, back.place.commit, guilty.0));
                    crate::words::ReenterEnd::Landed { commit: back.place.commit }
                }
                Ok(None) => {
                    (self.say)(&format!("{} is already back on main after {} went out", landed.change.0, guilty.0));
                    crate::words::ReenterEnd::AlreadyIn
                }
                Ok(Some(Entered::Refused(Refusal::Conflict { paths, .. }))) => {
                    (self.say)(&format!("could not put {} back after {} went out: clashes in {}", landed.change.0, guilty.0, paths.join(", ")));
                    crate::words::ReenterEnd::Conflict { paths }
                }
                Ok(Some(Entered::Refused(why))) => {
                    let said = describe_refusal(&why);
                    (self.say)(&format!("could not put {} back after {} went out: {said}", landed.change.0, guilty.0));
                    crate::words::ReenterEnd::Refused { why: said }
                }
                Err(Fault(why)) => {
                    (self.say)(&format!("putting {} back after {} went out hit a fault: {why}", landed.change.0, guilty.0));
                    crate::words::ReenterEnd::Fault { why }
                }
            };
            let record = crate::words::Reentered { change: landed.change, out, guilty: guilty.clone(), end };
            self.log.append(self.time.now_ms(), Event::Beat { tally: None, part: TAKE_OUT.into(), round: 0, did: crate::words::say_reenter(&record), ended: None })?;
        }
        Ok(())
    }
}

/// The person who took this very landing out by its name, why, and whether `--read-first` was asked, unless that was withdrawn.
fn named_since(rows: &[Entry], landed: &Landed) -> Option<(String, String, bool)> {
    let from = rows.iter().position(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == landed.place.commit))?;
    let mut named = None;
    for e in &rows[from..] {
        match &e.event {
            Event::Stays { change, by, why, .. } if *change == landed.change && crate::bad::is_withdrawal(by, why) => named = None,
            Event::Stays { change, by, why, read_first, .. } if *change == landed.change && !is_own_word(by) => {
                let (_, _, strict) = named.get_or_insert_with(|| (by.clone(), why.clone(), false));
                *strict |= *read_first;
            }
            _ => {}
        }
    }
    named
}

/// The first line of a refusal, as one word a reader can hold: what the change was refused for, and nothing else.
pub fn describe_refusal(why: &Refusal) -> String {
    match why {
        Refusal::Conflict { paths, .. } => {
            if paths.is_empty() { "it clashes".into() } else { format!("it clashes in {}", paths.join(", ")) }
        }
        Refusal::Red(proof) => match &proof.check {
            Check::Types(_) => {
                let job = if proof.job.is_empty() { String::new() } else { format!(" ({})", proof.job) };
                format!("it does not build without it{job}")
            }
            Check::Secrets => {
                // The whole of `scripts/land-secrets-check` refused it, not the leak scan alone: that script's own last
                // lines name the leg (test-size, outside-writers, danger-tests, export-decides, guard-birth, gofmt, the
                // tree checks). Its job is named as the types arm above names its own, and nothing of the log is read here.
                let job = if proof.job.is_empty() { String::new() } else { format!(", its log says which: {}", proof.job) };
                format!("the tree check refused it (secrets, source rules, test size or format){job}")
            }
            Check::Test(t) => format!("the test {t} failed"),
            Check::Lints => "lints failed".into(),
        },
        Refusal::ReadFirst(_) => "another family must read it first".into(),
        Refusal::Hook(msg) => format!("the hook refused it: {msg}"),
        Refusal::NotAllowed(msg) => msg.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Rows;
    use crate::seams::Listed;

    pub(super) struct Idle;
    impl Time for Idle {
        fn now_ms(&self) -> u64 {
            1_000
        }
    }
    impl Run for Idle {
        fn run(&self, _asks: &[Ask]) -> Vec<Proof> {
            Vec::new()
        }
    }
    impl Shop for Idle {
        fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
            Ok(Vec::new())
        }
    }
    impl Trees for Idle {
        fn place(&self, commit: &Oid) -> Result<Place, Fault> {
            Ok(Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() })
        }
        fn without(&self, head: &Place, _out: &[&Landed]) -> Result<Made, Fault> {
            Ok(Made::Place(head.clone()))
        }
        fn tests_alone(&self, _one: &Landed, _tests_at: &[String]) -> Result<Option<Place>, Fault> {
            Ok(None)
        }
    }
    impl Reach for Idle {
        fn reaches(&self, _test: &TestId, _touched: &crate::kinds::Touched) -> Option<bool> {
            None
        }
    }
    impl Enter for Idle {
        fn enter(&self, _change: &Change) -> Result<Entered, Fault> {
            Err(Fault("unused".into()))
        }
        fn undo(&self, _change: &ChangeId, _because: &Because) -> Result<Entered, Fault> {
            Err(Fault("unused".into()))
        }
    }

    #[test]
    fn hunts_returns_err_when_dispatcher_stops_unexpectedly_while_engine_is_live() {
        let conf = test_conf();
        let log = Rows::default();
        let idle = Idle;
        let engine = Engine {
            conf,
            enter: &idle,
            follow: &|| Ok(()),
            shop: &idle,
            types: &idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &idle,
            reach: &idle,
            log: &log,
            time: &idle,
            over: &|| false,
            say: &|_| {},
        };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, 2);
        // Simulate an unexpected dispatcher exit (e.g. DispatchGuard stopping the broker) while `over()` is false.
        broker.stop();
        let res = engine.hunts_with(&board, &broker);
        assert!(
            matches!(res, Err(Fault(ref why)) if why.contains("the hunt dispatcher ended")),
            "hunts_with must return Err so stand() restarts the hunts loop, got: {res:?}"
        );
    }

    #[test]
    fn look_reads_log_incrementally_not_from_zero() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingLog {
            inner: Rows,
            calls_from_zero: AtomicUsize,
            entries_returned: AtomicUsize,
        }
        impl Log for CountingLog {
            fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
                self.inner.append(at_ms, event)
            }
            fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
                if seq == 0 {
                    self.calls_from_zero.fetch_add(1, Ordering::SeqCst);
                }
                let rows = self.inner.after(seq, limit)?;
                self.entries_returned.fetch_add(rows.len(), Ordering::SeqCst);
                Ok(rows)
            }
        }

        let oid = |n: usize| Oid::try_from(format!("{:040x}", n + 1)).unwrap();
        let place = |n: usize| Place { commit: oid(n), tree: oid(n + 10_000), parent: oid(n.saturating_sub(1)) };
        let test_id = TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap();

        let log = CountingLog { inner: Rows::default(), calls_from_zero: AtomicUsize::new(0), entries_returned: AtomicUsize::new(0) };
        let seed_landings = 200usize;
        for n in 0..seed_landings {
            let l = Landed {
                change: ChangeId(format!("c{n}")),
                author: "ann".into(),
                place: place(n),
                touched: crate::kinds::Touched { parts: ["app".into()].into(), ..Default::default() },
                chosen: vec![],
                asked_at_ms: n as u64,
                waited: vec![],
                undoes: None,
                unread: false,
                none_owed: None,
                reader_ms: 0,
                lines: None,
                looked_at: None,
            };
            log.append(n as u64, Event::Landed(l)).unwrap();
            log.append(
                n as u64,
                Event::Answered(Proof {
                    check: Check::Types(["app".into()].into()),
                    place: place(n),
                    answer: Answer::Passed,
                    inputs: None,
                    runner: "b1".into(),
                    job: format!("j{n}"),
                    started_ms: n as u64,
                    ended_ms: n as u64,
                    core_ms: 1,
                    tests_ms: 0,
                }),
            )
            .unwrap();
        }

        let conf = test_conf();
        let idle = Idle;
        let engine = Engine {
            conf,
            enter: &idle,
            follow: &|| Ok(()),
            shop: &idle,
            types: &idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &idle,
            reach: &idle,
            log: &log,
            time: &idle,
            over: &|| false,
            say: &|_| {},
        };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, 2);
        let mut parts = broker.register(1);
        let part = parts.pop().unwrap();

        let mk_red = |n: usize| Red {
            old_words: None,
            test: test_id.clone(),
            last_green: None,
            first_red: crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 },
            between: vec![],
        };

        // Initial look syncs the existing 400 rows once.
        let _ = engine.look(&board, &broker, &part, &[mk_red(seed_landings - 1)], Pace::Now).unwrap();
        log.calls_from_zero.store(0, Ordering::SeqCst);
        log.entries_returned.store(0, Ordering::SeqCst);

        // Append 1 new landing + 1 types pass (2 delta rows), then call look repeatedly across both Pace::Now and Pace::BeforeOut.
        let next = seed_landings;
        log.append(
            next as u64,
            Event::Landed(Landed {
                change: ChangeId(format!("c{next}")),
                author: "ann".into(),
                place: place(next),
                touched: crate::kinds::Touched { parts: ["app".into()].into(), ..Default::default() },
                chosen: vec![],
                asked_at_ms: next as u64,
                waited: vec![],
                undoes: None,
                unread: false,
                none_owed: None,
                reader_ms: 0,
                lines: None,
                looked_at: None,
            }),
        )
        .unwrap();
        log.append(
            next as u64,
            Event::Answered(Proof {
                check: Check::Types(["app".into()].into()),
                place: place(next),
                answer: Answer::Passed,
                inputs: None,
                runner: "b1".into(),
                job: format!("j{next}"),
                started_ms: next as u64,
                ended_ms: next as u64,
                core_ms: 1,
             tests_ms: 0 }),
        )
        .unwrap();

        let red = mk_red(next);
        for _ in 0..5 {
            let _ = engine.look(&board, &broker, &part, std::slice::from_ref(&red), Pace::Now).unwrap();
            let _ = engine.look(&board, &broker, &part, std::slice::from_ref(&red), Pace::BeforeOut).unwrap();
        }

        let from_zero = log.calls_from_zero.load(Ordering::SeqCst);
        let walked = log.entries_returned.load(Ordering::SeqCst);
        assert_eq!(from_zero, 0, "Engine::look must not replay log from seq 0 on repeated hunt checks");
        assert!(walked <= 4, "Engine::look must walk only O(delta) new rows (expected <= 4, walked {walked})");
    }

    /// danger: revert: a red from before a green head stands for it, and a change that main has cured goes out.
    #[test]
    fn a_red_answer_counts_up_to_its_head_whatever_look_set_out_since() {
        let oid = |n: usize| Oid::try_from(format!("{:040x}", n + 1)).unwrap();
        let at = |c: &Oid| (0..9).find(|n| oid(*n) == *c);
        let red = |n: usize| Proof {
            check: Check::Test(TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap()),
            place: Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) },
            answer: Answer::Failed,
            inputs: None,
            runner: "b1".into(),
            job: "j".into(),
            started_ms: 0,
            ended_ms: 0,
            core_ms: 1,
            tests_ms: 0,
        };
        // Head looked at now, red so far, green so far, gone; the red that comes; what is held then.
        for (head, was, green, gone, comes, then) in [
            (5, None, None, None, 5, Some(5)),
            (5, Some(1), None, None, 3, Some(3)),
            (5, Some(4), None, None, 3, Some(4)),
            (5, None, Some(4), None, 3, None),
            (5, None, Some(3), None, 3, None),
            (5, None, Some(2), None, 3, Some(3)),
            (5, None, None, Some(7), 3, None),
            (5, Some(1), None, None, 20, Some(1)),
            // Two looks at one head: it was green there, or had no such test, and the red one comes last.
            (5, None, Some(5), None, 5, None),
            (5, None, None, Some(7), 5, None),
        ] {
            let mut l = Looked { head: oid(head), at_ms: 0, red: was.map(red), green: green.map(oid), gone };
            l.heard_red(&red(comes), at);
            assert_eq!(l.red.map(|p| p.place.commit), then.map(oid), "head {head}, red {was:?}, green {green:?}, gone {gone:?}, comes {comes}");
        }
        // A green one that comes late does not hide a newer green one.
        let mut l = Looked { head: oid(6), at_ms: 0, red: Some(red(1)), green: None, gone: None };
        for n in [5, 3] {
            l.heard_green(&oid(n), at);
        }
        l.heard_red(&red(4), at);
        assert!(l.red.is_none());
        // Nor does it take away a newer red one.
        l.heard_red(&red(7), at);
        l.heard_green(&oid(6), at);
        assert_eq!((l.red.map(|p| p.place.commit), l.green), (Some(oid(7)), Some(oid(6))));
        // A head without an answer is asked again, and what older ones said stays: green on 4, then 5 says nothing, then a red of 3.
        let l = Looked { head: oid(5), at_ms: 9, red: None, green: Some(oid(4)), gone: None };
        let mut l = l.not_asked(at).unwrap();
        assert_eq!((&l.head, l.at_ms), (&oid(4), 0));
        l.heard_red(&red(3), at);
        assert!(l.red.is_none());
        let silent = |red, head| Looked { head: oid(head), at_ms: 9, red, green: None, gone: None }.not_asked(at).map(|l| l.head);
        assert_eq!((silent(None, 5), silent(Some(red(2)), 5), silent(Some(red(5)), 5)), (None, Some(oid(2)), None));
    }

    #[test]
    fn look_builds_preserves_gone_and_floor_across_deltas() {
        let oid = |n: usize| Oid::try_from(format!("{:040x}", n + 1)).unwrap();
        let place = |n: usize| Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) };
        let test_id = TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap();
        let log = Rows::default();

        let land = |n: usize| {
            log.append(
                n as u64,
                Event::Landed(Landed {
                    change: ChangeId(format!("c{n}")),
                    author: "ann".into(),
                    place: place(n),
                    touched: crate::kinds::Touched { parts: ["app".into()].into(), ..Default::default() },
                    chosen: vec![],
                    asked_at_ms: n as u64,
                    waited: vec![],
                    undoes: None,
                    unread: false,
                    none_owed: None,
                    reader_ms: 0,
                    lines: None,
                    looked_at: None,
                }),
            )
            .unwrap()
        };
        let fail_test = |n: usize| {
            log.append(
                n as u64,
                Event::Answered(Proof {
                    check: Check::Test(test_id.clone()),
                    place: place(n),
                    answer: Answer::Failed,
                    inputs: None,
                    runner: "b1".into(),
                    job: format!("f{n}"),
                    started_ms: n as u64,
                    ended_ms: n as u64,
                    core_ms: 1,
                    tests_ms: 0,
                }),
            )
            .unwrap()
        };

        land(0);
        land(1);
        let gone_seq = fail_test(1);
        let mut lb = LookBuilds::default();
        lb.advance(&log.after(0, usize::MAX).unwrap());
        assert_eq!(lb.fail_floor(&test_id, &oid(0)), Some(1));
        assert!(lb.still_gone(&test_id, &oid(1), gone_seq), "no newer failure after gone_seq");

        // Failure on an older head (0 < 1) after gone_seq must NOT clear gone at head 1.
        fail_test(0);
        lb.advance(&log.after(lb.seen, usize::MAX).unwrap());
        assert!(lb.still_gone(&test_id, &oid(1), gone_seq), "failure on older head must keep gone");

        // Early failure on head 2 (before Landed(2)) resolves once Landed(2) arrives.
        fail_test(2);
        lb.advance(&log.after(lb.seen, usize::MAX).unwrap());
        assert!(lb.still_gone(&test_id, &oid(1), gone_seq), "unlanded commit has pos None < Some(1)");
        land(2);
        lb.advance(&log.after(lb.seen, usize::MAX).unwrap());
        assert!(!lb.still_gone(&test_id, &oid(1), gone_seq), "failure on head 2 >= 1 after gone_seq must clear gone");
        assert_eq!(lb.fail_floor(&test_id, &oid(0)), Some(2));
    }

    /// danger: reached-people: the first failed answer stood out of the landing log until a second box had run the
    /// whole check again, so the news of a red waited on the second look. The first answer must stand in the log before
    /// the second box has answered.
    #[test]
    fn the_first_failed_answer_stands_in_the_log_before_the_second_box_answers() {
        use std::sync::atomic::AtomicUsize;

        /// A shop whose second look looks at the landing log while the other box is still out: whatever the lints have
        /// written by then is what a watcher would read.
        struct SecondLooks<'a> {
            log: &'a dyn Log,
            said: AtomicUsize,
        }
        impl Run for SecondLooks<'_> {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::Failed, inputs: None, runner: "box-a".into(), job: "job-a".into(), started_ms: 1, ended_ms: 1, core_ms: 1, tests_ms: 0 }).collect()
            }
            /// The other box: it runs the whole check again. Before it does, count the lints answers already in the log.
            fn run_but(&self, asks: &[Ask], _: &BTreeSet<String>) -> Vec<Proof> {
                let standing = self.log.after(0, usize::MAX).unwrap().iter().filter(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Lints)).count();
                self.said.store(standing, Ordering::SeqCst);
                asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::Failed, inputs: None, runner: "box-b".into(), job: "job-b".into(), started_ms: 1, ended_ms: 1, core_ms: 1, tests_ms: 0 }).collect()
            }
        }
        impl Shop for SecondLooks<'_> {
            fn list(&self, _: &Place) -> Result<Vec<crate::seams::Listed>, Fault> {
                Ok(Vec::new())
            }
        }

        let oid = |n: usize| Oid::try_from(format!("{:040x}", n + 1)).unwrap();
        let place = |n: usize| Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) };
        let log = Rows::default();
        let at = 1_000_000;
        log.append(at, Event::Landed(Landed { change: ChangeId("c1".into()), author: "ann".into(), place: place(1), touched: Default::default(), chosen: vec![], asked_at_ms: at, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
        let (clock, idle, shop) = (Idle, Idle, SecondLooks { log: &log, said: AtomicUsize::new(0) });
        let turns = AtomicUsize::new(0);
        let over = || turns.fetch_add(1, Ordering::SeqCst) >= 4;
        let engine = Engine { conf: test_conf(), enter: &idle, follow: &|| Ok(()), shop: &shop, types: &idle, types_wall_ms: 60_000, lints: true, trees: &idle, reach: &idle, log: &log, time: &clock, over: &over, say: &|_| {} };
        engine.lints(&Board::default()).unwrap();
        assert_eq!(shop.said.load(Ordering::SeqCst), 1, "the first failed answer must stand in the log before the second box has answered");
    }

    /// danger: reached-people: main read red long after its cure had landed; and a red that stands must not run back to back
    #[test]
    fn a_red_check_is_asked_again_once_something_landed_and_five_minutes_passed() {
        use std::sync::atomic::AtomicUsize;

        struct ScriptedShop {
            calls: Mutex<Vec<Oid>>,
            excluded: Mutex<Vec<BTreeSet<String>>>,
            answer: Mutex<Answer>,
            second_answer: Mutex<Option<Answer>>,
            second_silent: std::sync::atomic::AtomicBool,
            time: Arc<AtomicU64>,
        }
        impl Run for ScriptedShop {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                let (mut calls, ans, now) = (self.calls.lock().unwrap(), self.answer.lock().unwrap().clone(), self.time.load(Ordering::SeqCst));
                asks.iter().map(|a| {
                    calls.push(a.place.commit.clone());
                    Proof { check: a.check.clone(), place: a.place.clone(), answer: ans.clone(), inputs: None, runner: "box-a".into(), job: format!("j-{now}"), started_ms: now, ended_ms: now, core_ms: 1, tests_ms: 0 }
                }).collect()
            }
            fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
                self.excluded.lock().unwrap().push(not_on.clone());
                if self.second_silent.load(Ordering::SeqCst) {
                    return Vec::new();
                }
                if let Some(ans) = self.second_answer.lock().unwrap().clone() {
                    let (mut calls, now) = (self.calls.lock().unwrap(), self.time.load(Ordering::SeqCst));
                    return asks.iter().map(|a| {
                        calls.push(a.place.commit.clone());
                        Proof { check: a.check.clone(), place: a.place.clone(), answer: ans.clone(), inputs: None, runner: "box-b".into(), job: format!("j-b-{now}"), started_ms: now, ended_ms: now, core_ms: 1, tests_ms: 0 }
                    }).collect();
                }
                self.run(asks).into_iter().map(|mut p| { p.runner = "box-b".into(); p }).collect()
            }
        }
        impl Shop for ScriptedShop {
            fn list(&self, _: &Place) -> Result<Vec<crate::seams::Listed>, Fault> { Ok(vec![]) }
        }
        struct FakeClock(Arc<AtomicU64>);
        impl Time for FakeClock { fn now_ms(&self) -> u64 { self.0.load(Ordering::SeqCst) } }

        let oid = |n: usize| Oid::try_from(format!("{:040x}", n + 1)).unwrap();
        let place = |n: usize| Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) };
        let log = Rows::default();
        let land = |n: usize, at_ms: u64| {
            log.append(at_ms, Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched: Default::default(), chosen: vec![], asked_at_ms: at_ms, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
        };

        let now = Arc::new(AtomicU64::new(1_000_000));
        let shop = ScriptedShop { calls: Mutex::new(Vec::new()), excluded: Mutex::new(Vec::new()), answer: Mutex::new(Answer::Failed), second_answer: Mutex::new(None), second_silent: false.into(), time: Arc::clone(&now) };
        let (clock, idle) = (FakeClock(Arc::clone(&now)), Idle);
        let run_ticks = |ticks: usize| {
            let turns = AtomicUsize::new(0);
            let over = || turns.fetch_add(1, Ordering::SeqCst) >= ticks;
            let engine = Engine { conf: test_conf(), enter: &idle, follow: &|| Ok(()), shop: &shop, types: &idle, types_wall_ms: 60_000, lints: true, trees: &idle, reach: &idle, log: &log, time: &clock, over: &over, say: &|_| {} };
            engine.lints(&Board::default()).unwrap();
            log.after(0, usize::MAX).unwrap().into_iter().rev().find_map(|e| match &e.event {
                Event::Beat { part, did, .. } if part == Part::Lints.name() => Some(did.clone()),
                _ => None,
            }).unwrap_or_default()
        };

        // 1. Head 1 lands and is red on both boxes at t = 1_000_000. With nothing landed it is not asked, however long.
        land(1, 1_000_000);
        run_ticks(2);
        assert!(!shop.calls.lock().unwrap().is_empty(), "first head must be linted");
        shop.calls.lock().unwrap().clear();
        now.store(1_000_000 + 36_000_000, Ordering::SeqCst);
        run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "nothing has landed: a red is not asked again");

        // 2. Something lands, and the check goes red on it too. Under five minutes after that answer a landing waits.
        land(2, 1_000_000 + 36_000_000);
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(2)]);
        shop.calls.lock().unwrap().clear();
        let red_at = 1_000_000 + 36_000_000;
        land(3, red_at + 1_000);
        *shop.answer.lock().unwrap() = Answer::Passed;
        now.store(red_at + LINTS_AGAIN_MS - 1_000, Ordering::SeqCst);
        let paused_beat = run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "never sooner than five minutes after the red");
        let since = fleetd_infra::time::epoch_ts(1_000);
        let again = fleetd_infra::time::epoch_ts(((red_at + LINTS_AGAIN_MS) / 1_000) as i64);
        assert_eq!(paused_beat, format!("the check is red since {since} on {} and is asked again at {again}", &oid(1).as_str()[..12]));

        // 3. At five minutes it is asked, whatever the landing touched.
        now.store(red_at + LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(3)], "something landed and five minutes passed");
        shop.calls.lock().unwrap().clear();

        // 4. After a green the next head is asked at once.
        land(4, red_at + LINTS_AGAIN_MS + 1_000);
        now.store(red_at + LINTS_AGAIN_MS + 1_000, Ordering::SeqCst);
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(4)], "after green, lints must run immediately");
        shop.calls.lock().unwrap().clear();

        // 5. A head whose answers are no answers (the second look gave nothing) rests nothing: the next head is asked.
        // An answer that is not answered is no red, whatever the first box said.
        shop.second_silent.store(true, Ordering::SeqCst);
        *shop.answer.lock().unwrap() = Answer::NotAnswered("the box went".into());
        land(5, red_at + LINTS_AGAIN_MS + 2_000);
        run_ticks(2);
        shop.calls.lock().unwrap().clear();
        land(6, red_at + LINTS_AGAIN_MS + 3_000);
        run_ticks(2);
        assert_eq!(shop.calls.lock().unwrap().first(), Some(&oid(6)), "a head with no answer must not rest the lints");

        // 6. First box Failed, second silent, nothing lands: after 5 minutes on a new Engine (the restart) the same head
        // is asked once more on another box; Passed there, main is green.
        let t6 = red_at + LINTS_AGAIN_MS + 10_000;
        now.store(t6, Ordering::SeqCst);
        *shop.answer.lock().unwrap() = Answer::Failed;
        *shop.second_answer.lock().unwrap() = None;
        shop.second_silent.store(true, Ordering::SeqCst);
        shop.calls.lock().unwrap().clear();
        shop.excluded.lock().unwrap().clear();
        land(7, t6);
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(7)], "first box must be asked on head 7");
        shop.calls.lock().unwrap().clear();
        shop.excluded.lock().unwrap().clear();
        shop.second_silent.store(false, Ordering::SeqCst);
        *shop.second_answer.lock().unwrap() = Some(Answer::Passed);
        now.store(t6 + LINTS_AGAIN_MS - 1_000, Ordering::SeqCst);
        run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "single-red retry must wait five minutes after restart");
        now.store(t6 + LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(7)], "after 5 minutes the single-failed head must be asked once more");
        assert_eq!(*shop.excluded.lock().unwrap(), vec![BTreeSet::from(["box-a".to_owned()])], "retry must exclude the first failed runner");
        let mut check_lints = Lints::default();
        check_lints.read(&log.after(0, usize::MAX).unwrap());
        assert!(!check_lints.is_red(), "Passed on the retry box must make main green");
        shop.calls.lock().unwrap().clear();
        now.store(t6 + 2 * LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "once green, nothing else is asked");

        // 7. Same scenario WITHOUT restart (single Engine): box-a fails, box-b returns NotAnswered, nothing lands;
        // after resting 5 min (and not double-resting 10 min), the same Engine asks another box and Passed makes main green.
        {
            struct StepClock {
                now: AtomicU64,
                step: AtomicU64,
            }
            impl Time for StepClock {
                fn now_ms(&self) -> u64 {
                    let s = self.step.load(Ordering::SeqCst);
                    if s > 0 { self.now.fetch_add(s, Ordering::SeqCst) + s } else { self.now.load(Ordering::SeqCst) }
                }
            }
            struct RetryShop<'a> {
                clock: &'a StepClock,
                second_calls: AtomicUsize,
                retry_at: AtomicU64,
                excluded: Mutex<Vec<BTreeSet<String>>>,
                done: std::sync::atomic::AtomicBool,
            }
            impl Run for RetryShop<'_> {
                fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                    let t = self.clock.now.load(Ordering::SeqCst);
                    asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::Failed, inputs: None, runner: "box-a".into(), job: "j-a".into(), started_ms: t, ended_ms: t, core_ms: 1, tests_ms: 0 }).collect()
                }
                fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
                    self.excluded.lock().unwrap().push(not_on.clone());
                    let n = self.second_calls.fetch_add(1, Ordering::SeqCst);
                    let t = self.clock.now.load(Ordering::SeqCst);
                    if n == 0 {
                        asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::NotAnswered("box-b silent".into()), inputs: None, runner: String::new(), job: String::new(), started_ms: t, ended_ms: t, core_ms: 0, tests_ms: 0 }).collect()
                    } else {
                        self.retry_at.store(t, Ordering::SeqCst);
                        self.done.store(true, Ordering::SeqCst);
                        asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::Passed, inputs: None, runner: "box-b".into(), job: "j-b".into(), started_ms: t, ended_ms: t, core_ms: 1, tests_ms: 0 }).collect()
                    }
                }
            }
            impl Shop for RetryShop<'_> {
                fn list(&self, _: &Place) -> Result<Vec<crate::seams::Listed>, Fault> { Ok(vec![]) }
            }
            let t7 = t6 + 3 * LINTS_AGAIN_MS;
            land(8, t7);
            let step_clock = StepClock { now: AtomicU64::new(t7), step: AtomicU64::new(0) };
            let rshop = RetryShop { clock: &step_clock, second_calls: AtomicUsize::new(0), retry_at: AtomicU64::new(0), excluded: Mutex::new(Vec::new()), done: false.into() };
            let after_done = AtomicUsize::new(0);
            let over = || {
                if rshop.done.load(Ordering::SeqCst) {
                    after_done.fetch_add(1, Ordering::SeqCst) >= 2
                } else {
                    step_clock.now.load(Ordering::SeqCst) >= t7 + 3 * LINTS_AGAIN_MS
                }
            };
            let engine = Engine {
                conf: test_conf(),
                enter: &idle,
                follow: &|| Ok(()),
                shop: &rshop,
                types: &idle,
                types_wall_ms: 60_000,
                lints: true,
                trees: &idle,
                reach: &idle,
                log: &log,
                time: &step_clock,
                over: &over,
                say: &|_| { step_clock.step.store(10_000, Ordering::SeqCst); },
            };
            engine.lints(&Board::default()).unwrap();
            assert_eq!(rshop.second_calls.load(Ordering::SeqCst), 2, "same Engine must retry after resting 5 minutes");
            let retry_at = rshop.retry_at.load(Ordering::SeqCst);
            assert!(retry_at >= t7 + LINTS_AGAIN_MS, "retry must rest at least LINTS_AGAIN_MS (got {})", retry_at - t7);
            assert!(retry_at < t7 + 2 * LINTS_AGAIN_MS, "retry must not double-rest (got {})", retry_at - t7);
            assert_eq!(*rshop.excluded.lock().unwrap(), vec![BTreeSet::from(["box-a".to_owned()]), BTreeSet::from(["box-a".to_owned()])]);
            let mut check_lints = Lints::default();
            check_lints.read(&log.after(0, usize::MAX).unwrap());
            assert!(!check_lints.is_red(), "same Engine Passed on retry must make main green");
        }

        // 8. If the retry box returns Failed, count becomes 2 and the same head is not asked again.
        let t8 = t6 + 10 * LINTS_AGAIN_MS;
        now.store(t8, Ordering::SeqCst);
        *shop.answer.lock().unwrap() = Answer::Failed;
        *shop.second_answer.lock().unwrap() = None;
        shop.second_silent.store(true, Ordering::SeqCst);
        shop.calls.lock().unwrap().clear();
        shop.excluded.lock().unwrap().clear();
        land(9, t8);
        run_ticks(2);
        shop.calls.lock().unwrap().clear();
        shop.excluded.lock().unwrap().clear();
        shop.second_silent.store(false, Ordering::SeqCst);
        *shop.second_answer.lock().unwrap() = Some(Answer::Failed);
        now.store(t8 + LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(9)], "retry box is asked once");
        assert_eq!(*shop.excluded.lock().unwrap(), vec![BTreeSet::from(["box-a".to_owned()])]);
        shop.calls.lock().unwrap().clear();
        now.store(t8 + 5 * LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "two failed answers on head 9 must stop further asks");

        // 9. Stretch with two failures across two heads: a single failure on the new head does NOT re-ask it.
        let t10 = t8 + 6 * LINTS_AGAIN_MS;
        now.store(t10, Ordering::SeqCst);
        *shop.answer.lock().unwrap() = Answer::Passed;
        *shop.second_answer.lock().unwrap() = None;
        shop.calls.lock().unwrap().clear();
        land(10, t10);
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(10)]);
        let t11 = t10 + 1_000;
        now.store(t11, Ordering::SeqCst);
        *shop.answer.lock().unwrap() = Answer::Failed;
        shop.second_silent.store(true, Ordering::SeqCst);
        shop.calls.lock().unwrap().clear();
        land(11, t11);
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(11)]);
        // A newer head lands before head 11 is retried, and fails once -> whole stretch now has failed == 2.
        land(12, t11 + 1_000);
        now.store(t11 + LINTS_AGAIN_MS, Ordering::SeqCst);
        shop.calls.lock().unwrap().clear();
        run_ticks(2);
        assert_eq!(*shop.calls.lock().unwrap(), vec![oid(12)], "newer head 12 goes first");
        shop.calls.lock().unwrap().clear();
        now.store(t11 + 5 * LINTS_AGAIN_MS, Ordering::SeqCst);
        run_ticks(3);
        assert!(shop.calls.lock().unwrap().is_empty(), "stretch already has failed == 2 across heads 11 and 12, so head 12 must not be re-asked");
    }

    #[test]
    fn a_round_asked_with_nothing_new_does_not_spin() {
        let (idle, log, looks) = (Idle, Rows::default(), AtomicU64::new(0));
        let began = std::time::Instant::now();
        let engine = Engine {
            conf: Conf { look_ms: 1_000, ..test_conf() },
            enter: &idle,
            follow: &|| {
                looks.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            shop: &idle,
            types: &idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &idle,
            reach: &idle,
            log: &log,
            time: &idle,
            over: &|| began.elapsed() > Duration::from_millis(300),
            say: &|_| {},
        };
        let board = Board::default();
        board.round_ask.store(1, Ordering::SeqCst);
        engine.behind(&board).unwrap();
        assert_eq!(looks.load(Ordering::SeqCst), 1, "the clock stands, so it looks once and rests");
    }

    /// A shop that lists nothing, or the one test it is given, and counts its listings; `run` answers nothing.
    #[derive(Default)]
    struct Lister(std::sync::atomic::AtomicUsize, Option<TestId>);
    impl Run for Lister {
        fn run(&self, _asks: &[Ask]) -> Vec<Proof> {
            Vec::new()
        }
    }
    impl Shop for Lister {
        fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(self.1.iter().map(|t| Listed { test: t.clone(), reads: None, danger: false, door: false }).collect())
        }
    }

    /// A clock that stands still: `apart_ms` never runs out inside the test.
    struct Fixed(u64);
    impl Time for Fixed {
        fn now_ms(&self) -> u64 {
            self.0
        }
    }

    fn oid(n: usize) -> Oid {
        Oid::try_from(format!("{:040x}", n + 1)).unwrap()
    }
    fn place(n: usize) -> Place {
        Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) }
    }
    fn land(log: &Rows, n: usize, at_ms: u64) {
        log.append(
            at_ms,
            Event::Landed(Landed {
                change: ChangeId(format!("c{n}")),
                author: "ann".into(),
                place: place(n),
                touched: Default::default(),
                chosen: vec![],
                asked_at_ms: at_ms,
                waited: vec![],
                undoes: None,
                unread: false,
                none_owed: None,
                reader_ms: 0,
                lines: None,
                looked_at: None,
            }),
        )
        .unwrap();
    }
    fn answer(log: &Rows, n: usize, check: Check, answer: Answer, at_ms: u64) {
        log.append(
            at_ms,
            Event::Answered(Proof {
                check,
                place: place(n),
                answer,
                inputs: None,
                runner: "box-a".into(),
                job: format!("j{n}"),
                started_ms: at_ms,
                ended_ms: at_ms,
                core_ms: 1,
                tests_ms: 0,
            }),
        )
        .unwrap();
    }

    /// danger: reached-people: a "fleet land round" ask spent only by a round that listed the newest landing
    /// stayed live across rounds on older heads, so every landing during `apart_ms` ran a full round at once.
    #[test]
    fn a_round_ask_is_spent_by_the_first_round_that_begins() {
        use std::sync::atomic::AtomicUsize;

        let (idle, log, lister, still) = (Idle, Rows::default(), Lister::default(), Fixed(1_000_000));
        land(&log, 1, 1_000_000);
        let board = Board::default();
        // `over` is asked once a turn, before the round: the script lands there, the round reads it after.
        let turns = AtomicUsize::new(0);
        let over = || {
            match turns.fetch_add(1, Ordering::SeqCst) {
                // The ask comes after the first round, while main still stands on the head it listed.
                1 => board.round_ask.store(1, Ordering::SeqCst),
                // A round on that same head begins and spends the ask; then a landing during `apart_ms`.
                2 => land(&log, 2, 1_000_000),
                _ => {}
            }
            turns.load(Ordering::SeqCst) >= 10
        };
        let mut conf = test_conf();
        conf.behind.apart_ms = 3_600_000;
        let engine = Engine {
            conf,
            enter: &idle,
            follow: &|| Ok(()),
            shop: &lister,
            types: &idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &idle,
            reach: &idle,
            log: &log,
            time: &still,
            over: &over,
            say: &|_| {},
        };
        engine.behind(&board).unwrap();
        assert_eq!(
            lister.0.load(Ordering::SeqCst),
            1,
            "the ask was spent by the round that began on the head already listed; the landing after it waits out apart_ms"
        );
    }

    /// danger: reached-people: a hunt entry outlived its red, so `any_hunt_active` hurried every `apart_ms`
    /// round for a test green a whole round and the pause never held while the hunts map still named it.
    #[test]
    fn a_hunt_hurries_only_until_its_test_has_a_green_in_a_whole_round() {
        use std::sync::atomic::AtomicUsize;

        let t = TestId::try_from(["pkg", "suite", "hunt-one"].map(String::from)).unwrap();
        // The test is on the listing, or a listing without it ends its red before the hunt can matter.
        let (idle, log, lister, still) = (Idle, Rows::default(), Lister(AtomicUsize::new(0), Some(t.clone())), Fixed(1_000_000));
        land(&log, 1, 1_000_000);
        answer(&log, 1, Check::Test(t.clone()), Answer::Failed, 1_000_000);
        let board = Board::default();
        // `over` is asked once a turn, before the round: the script lands there, the round reads it after.
        let turns = AtomicUsize::new(0);
        let over = || {
            match turns.fetch_add(1, Ordering::SeqCst) {
                // The hunt stands named for the red test; a landing and its green come in the same step.
                1 => {
                    held(&board.hunts).insert(t.clone(), Hunted::Asked { since_ms: 1_000_000 });
                    land(&log, 2, 1_000_000);
                    answer(&log, 2, Check::Test(t.clone()), Answer::Passed, 1_000_000);
                }
                2 => land(&log, 3, 1_000_000),
                _ => {}
            }
            turns.load(Ordering::SeqCst) >= 10
        };
        let mut conf = test_conf();
        conf.behind.apart_ms = 3_600_000;
        let engine = Engine {
            conf,
            enter: &idle,
            follow: &|| Ok(()),
            shop: &lister,
            types: &idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &idle,
            reach: &idle,
            log: &log,
            time: &still,
            over: &over,
            say: &|_| {},
        };
        engine.behind(&board).unwrap();
        assert_eq!(
            lister.0.load(Ordering::SeqCst),
            2,
            "the round that saw the green still counted the hunt; the landing after it waits out apart_ms"
        );
    }

    #[test]
    #[allow(clippy::needless_return)]
    fn ten_beats_at_rest_ask_the_remote_once_and_an_entry_asks_it_at_once() {
        /// A clock that stands still: ten beats inside one 60 s rest, with the engine's own pace of the remote.
        struct Still;
        impl Time for Still {
            fn now_ms(&self) -> u64 {
                1_000_000
            }
        }
        let (log, looks) = (Rows::default(), AtomicU64::new(0));
        let engine = Engine {
            conf: Conf { look_ms: 0, ..test_conf() },
            enter: &Idle,
            follow: &|| {
                looks.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            shop: &Idle,
            types: &Idle,
            types_wall_ms: 60_000,
            lints: false,
            trees: &Idle,
            reach: &Idle,
            log: &log,
            time: &Still,
            over: &|| false,
            say: &|_| {},
        };
        let board = Board::default();
        // Ten beats at rest, all inside one 60 s: the remote is asked once, not ten times.
        for _ in 0..10 {
            engine.follow(&board).unwrap();
        }
        assert_eq!(looks.load(Ordering::SeqCst), 1, "ten beats at rest inside 60 s ask the remote once");
        // An entry in between: the engine is busy, so the remote is asked at once.
        held(&board.named).insert(ChangeId("c1".into()), (0, false));
        engine.follow(&board).unwrap();
        assert_eq!(looks.load(Ordering::SeqCst), 2, "an entry in between asks the remote at once");
        // Our own push told us of main: counts as an answer, so the next rest does not ask again at once.
        engine.pushed(&board);
        held(&board.named).clear();
        engine.follow(&board).unwrap();
        assert_eq!(looks.load(Ordering::SeqCst), 2, "what our own push told us of main counts as an answer");
    }

    pub(super) fn test_conf() -> Conf {
        let v = serde_json::json!({
            "look_ms": 0,
            "again_ms": 60_000,
            "hunts_at_once": 2,
            "fall_with": 1,
            "behind": {
                "beat_ms": 60_000, "cores": 2, "round_ms": 60_000,
                "longest_age_ms": 60_000, "keep_ms": 60_000, "guard_ms": 60_000,
                "reruns": 1, "wall_ms": 60_000, "guess_core_ms": 1, "danger_weight": 1
            },
            "out": {
                "red_runs": 1, "green_runs": 1, "cure_runs": 1,
                "each_at_once": 1, "commits_a_round": 1, "ask_again": 1,
                "guilty_a_red": 1, "out_an_hour": 10, "core_ms_a_red": 100_000,
                "wall_ms": 60_000, "apart_ms": 0
            }
        });
        serde_json::from_value(v).unwrap()
    }

}
