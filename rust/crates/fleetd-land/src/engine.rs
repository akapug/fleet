//! The one loop: changes come in side by side, one standing runner goes round behind them, and a red sends its change out.
//!
//! Nothing here waits for anything else. A change is on main after its merge, its secret scan and its type check; the runner
//! and the hunts read the same log and never stand in front. Each part stands alone: one that fails or panics says so, waits
//! a little and starts again from the log.

mod batch;
mod many;
mod mend;

use batch::{BatchedEnter, BatchedRun, HuntBroker, Participant, Priority, SharedTrees, StopOnDrop};

use crate::bad::Bad;
use crate::behind::{self, Standing};
use crate::behind_shop::NO_SUCH_TEST;
use crate::clocks::LastRed;
use crate::joined::{Builds, Confirm, ConfirmHead, HeadStatus};
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, Oid, Place, Proof, Refusal, TestId};
use crate::lints::Lints;
use crate::log::{Ending, Entry, Event, Log};
use crate::project::RAN_NOTHING;
use crate::reds::Reds;
use crate::seams::{Ask, Enter, For, Red, Run, Shop, Time};
use crate::watch::{AWAITED, BEGINS, NOT_IN, NOT_READ, TAKE_OUT};
use crate::take_out::{self, by_word, Blame, End, Going, Hold, Lists, Made, Reach, Trees};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::Scope;
use std::time::Duration;

/// The engine's numbers. There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
pub struct Conf {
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
    Out { change: ChangeId, by: Named, why: String },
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
}

impl Part {
    const ALL: [Self; 3] = [Self::Enter, Self::Behind, Self::TakeOut];
    fn name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Behind => behind::PART,
            Self::TakeOut => TAKE_OUT,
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
#[derive(Debug, Default)]
pub struct Still {
    last: HashMap<String, (u64, String)>,
    not_in: Option<(u64, u64, usize, String)>,
}

impl Still {
    pub fn take(&mut self, e: &Entry) {
        match &e.event {
            Event::Landed(l) if l.change.0 != l.place.commit.as_str() => self.not_in = None,
            Event::Beat { did, .. } if did.starts_with(NOT_IN) || did.starts_with(NOT_READ) => {
                // A main that stays unread is written down again within minutes; after a longer gap it was read in between.
                let gap = if did.starts_with(NOT_READ) { STILL_MS } else { TRIED_MS };
                let kept = self.not_in.as_ref().filter(|b| e.at_ms.saturating_sub(b.1) < gap);
                let since = kept.map_or(e.at_ms, |b| b.0);
                let count = kept.map_or(1, |b| b.2 + 1);
                self.not_in = Some((since, e.at_ms, count, did.clone()));
            }
            Event::Beat { part, did, .. } => {
                let goes_on = did.starts_with(BEGINS) && self.last.get(part.as_str()).is_some_and(|(_, before)| before.starts_with(BEGINS));
                if !goes_on {
                    self.last.insert(part.clone(), (e.at_ms, did.clone()));
                }
            }
            _ => {}
        }
    }

    pub fn lines(&self, now_ms: u64) -> Vec<String> {
        if self.last.is_empty() {
            return vec!["RED: no engine has ever stood over this log".into()];
        }
        let of = |part: Part| match self.last.get(part.name()) {
            None => Some(format!("RED: the part {} has never gone round", part.name())),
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
        Part::ALL.into_iter().filter_map(of).chain(shut).collect()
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
    hunts: Mutex<HashMap<TestId, Hunted>>,
    going: Going,
    lists: Lists,
    /// Named by somebody and not out yet, each on its one way out.
    named: Mutex<HashSet<ChangeId>>,
    /// Found guilty for this test, and not gone because the hour had no room.
    kept: Mutex<HashMap<TestId, Found>>,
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
    /// The test ran alone on `head` (not beside other tests in a shared job).
    solo: bool,
    /// The test was not there; the log number then.
    gone: Option<u64>,
}

/// How [Engine::look] paces and isolates its question on the newest built head.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pace {
    /// Before hunts begin (`main_first`): ask the newest built head unless the log already says this red failed there or after.
    Now,
    /// Right before a take-out: ask solo if a newer built head has landed (or was only checked in a shared job), ignoring
    /// [LOOK_AGAIN_MS] so a cure that landed during confirmation always stops the take-out.
    BeforeOut,
    /// Before a search or before each of its rounds: at most once a head and once every [LOOK_AGAIN_MS].
    Search,
}

/// Why a red needs no search now.
enum Now {
    Green(Oid),
    /// No such test ran there. `news`: it was not said yet.
    Gone { on: Oid, news: bool },
}

/// Result of [Engine::look]: either checked against a confirmation head, or timed out waiting for an unanswered head's type check.
enum Look {
    Checked(HashMap<TestId, Now>),
    TimedOut(String),
}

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
    fn words(&self, proof: &Proof) -> Option<String> {
        self.engine.shop.words(proof)
    }
}

impl Enter for Seen<'_> {
    fn enter(&self, change: &Change) -> Result<Entered, Fault> {
        self.engine.enter.enter(change)
    }
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo(change, because))
    }
    fn undo_at(&self, change: &ChangeId, commit: &Oid, because: &Because) -> Result<Option<Entered>, Fault> {
        self.waits.during(self.engine.time.now_ms(), format!("the way out of {}", change.0), || self.engine.enter.undo_at(change, commit, because))
    }
}

/// What a hunt has found and did not take out yet, for the red that began at `since`.
#[derive(Clone)]
struct Found {
    change: ChangeId,
    landed: Option<Oid>,
    since: Oid,
}

enum Hunted {
    /// Actively participating in the shared-head hunt pool.
    Now,
    /// It came to nothing: not again before a round that began after it, nor before this time.
    Rest { round: u64, until_ms: u64 },
    /// Asked on main's newest head since then, together with all that waited. No hunt before the answer.
    Asked { since_ms: u64 },
    /// Red on main's newest head too, or nobody could say, at this time: it is hunted.
    StillRed { at_ms: u64 },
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
}

/// The word where the record does not take a row that must stand before the act.
const NO_BOOK: &str = "cannot write my book";

/// Lints without an answer are asked again after this long.
const LINTS_AGAIN_MS: u64 = 300_000;
pub const BUILD_WORD: &str = "the type check of main";
pub(crate) const FALL_WORD: &str = "the landing system";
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

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Engine<'_> {
    /// Runs until `over`. The orders may end earlier; the runner and the hunts go on.
    pub fn run(&self, orders: &Receiver<Order>) {
        let board = Board::default();
        let board = &board;
        // An engine that begins: every part has all of its time from now.
        Part::ALL.iter().for_each(|p| self.beat(board, *p, &format!("{BEGINS}, built from {}", built_from())));
        std::thread::scope(|s| {
            s.spawn(move || self.stand("the standing runner", || self.behind(board)));
            s.spawn(move || self.stand("the type check of main", || self.builds(board)));
            if self.lints {
                s.spawn(move || self.stand("the check behind main", || self.lints()));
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
                    Ok(by) => self.goes_out(s, board, change.clone(), by, why.clone(), Some(*since_ms)),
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
                        s.spawn(move || self.stand("the way in", || self.enter.enter(&c).map(drop)));
                    }
                    Ok(Order::Out { change, by, why }) => {
                        self.goes_out(s, board, change, by, why, None);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => std::thread::sleep(NAP),
                }
            }
        });
    }

    /// Takes a named change out, and tries until it is out. First the record, then the act: until the row of a new name is
    /// `written` nothing goes out, for a process that begins anew would know nothing of it.
    fn goes_out<'s>(&'s self, s: &'s Scope<'s, '_>, board: &'s Board, change: ChangeId, by: Named, why: String, written_ms: Option<u64>) {
        let (since_ms, mut written) = (written_ms.unwrap_or_else(|| self.time.now_ms()), written_ms.is_some());
        // Asked again it is the same wish: another way out beside this one would check the same undo once more.
        if !held(&board.named).insert(change.clone()) {
            return;
        }
        let (mut tries, on_its_way) = (0_u32, change.clone());
        let mut out = move || {
            if !written {
                let named = Event::Stays { change: change.clone(), by: by.as_str().into(), since_ms, why: why.clone() };
                self.log.append(since_ms, named).map_err(|Fault(why)| Fault(format!("{NO_BOOK}: {} is not accepted as named: {why}", change.0)))?;
                written = true;
            }
            let end = self.named(&board.going, &change, &by, &why);
            if let Err(Fault(why)) = &end {
                tries += 1;
                // Why it can not go: once, and not for a first try that a moment later goes well.
                if tries == 2 {
                    self.log.append(self.time.now_ms(), Event::Stays { change: change.clone(), by: by.as_str().into(), since_ms, why: why.clone() })?;
                }
            }
            end
        };
        s.spawn(move || {
            self.stand("the way out by name", &mut out);
            held(&board.named).remove(&on_its_way);
        });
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
        if let Err(Fault(why)) = self.log.append(now, Event::Beat { part: part.name().into(), round, did: did.into(), ended: None }) {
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

    fn pause(&self, ms: u64) {
        let until = self.time.now_ms().saturating_add(ms);
        while self.time.now_ms() < until && !(self.over)() {
            std::thread::sleep(NAP);
        }
    }

    fn behind(&self, board: &Board) -> Result<(), Fault> {
        let runner = Standing::new(self.conf.behind.clone(), self.shop);
        let mut silent = 0u32;
        while !(self.over)() {
            (self.follow)()?;
            board.rounds.fetch_add(1, Ordering::SeqCst);
            let round = runner.round_with(self.log, self.time, |before, head, proofs| {
                if let Err(Fault(why)) = self.many_reds(board, before, head, proofs) {
                    (self.say)(&format!("many reds: {why}"));
                }
            })?;
            // A place that answers nothing is asked again, later each time.
            silent = round.silent.as_ref().map_or(0, |_| silent + 1);
            if round.silent.is_some() {
                (self.say)(&format!("!!!! behind: {round}"));
                self.pause(self.conf.look_ms.saturating_mul(1 << silent.min(6)));
            }
            if round.proofs.is_empty() {
                self.pause(self.conf.look_ms);
            }
        }
        Ok(())
    }

    /// Asks the project's own check behind main of the newest head, one question at a time, and writes the answers down. A first red is
    /// asked once more on another box, so that nobody is told of a red of the box.
    fn lints(&self) -> Result<(), Fault> {
        let mut lints = Lints::default();
        while !(self.over)() {
            lints.read(&self.log.after(lints.read_to, usize::MAX)?);
            let Some(place) = lints.owes().map(|l| l.place.clone()) else {
                self.pause(self.conf.look_ms);
                continue;
            };
            let ask = Ask { check: Check::Lints, place, why: For::Behind, change: None, wall_ms: self.types_wall_ms };
            let mut said = self.shop.run(std::slice::from_ref(&ask));
            if let Some(red) = said.first().filter(|p| p.answer == Answer::Failed && !lints.is_red()) {
                let not_on = [red.runner.clone()].into();
                said.extend(self.shop.run_but(std::slice::from_ref(&ask), &not_on));
            }
            let mut none = said.is_empty().then(|| "nobody answered".to_owned());
            for p in said {
                if let Answer::NotAnswered(why) = p.answer {
                    none = Some(why);
                } else {
                    self.log.append(self.time.now_ms(), Event::Answered(p))?;
                }
            }
            if let Some(why) = none {
                (self.say)(&format!("the check behind main at {}: {why}", ask.place.commit));
                self.pause(LINTS_AGAIN_MS);
            }
        }
        Ok(())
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
            while !(self.over)() {
                if broker.is_stopped() && !(self.over)() {
                    return Err(Fault("the hunt dispatcher ended".into()));
                }
                let (open, running, waiting) = {
                    // Held while the log is read: a hunt writes its end before it rests, so none is started on what was known before.
                    let mut hunts = held(&board.hunts);
                    reds.follow(self.log)?;
                    let now = self.time.now_ms();
                    let open = reds.open();
                    let mut running = hunts.values().filter(|h| matches!(h, Hunted::Now)).count();
                    let mut waiting = 0;
                    hunts.retain(|t, h| !matches!(h, Hunted::StillRed { .. }) || open.iter().any(|r| r.test == *t));
                    // A hunt whose red has closed, by the log's own rule, asks nothing more ([HuntBroker::close]).
                    broker.close(hunts.iter().filter(|(t, h)| matches!(h, Hunted::Now) && !open.iter().any(|r| r.test == **t)).map(|(t, _)| t.clone()).collect());
                    let awaited = |since_ms: u64| now < since_ms.saturating_add(self.conf.out.wall_ms);
                    let mut ask = Vec::new();
                    let mut to_spawn = Vec::new();
                    for red in &open {
                        let rests = match hunts.get(&red.test) {
                            Some(Hunted::Now) => true,
                            Some(Hunted::Rest { round, until_ms }) => board.rounds.load(Ordering::SeqCst) <= *round || now < *until_ms,
                            Some(Hunted::Asked { .. } | Hunted::StillRed { .. }) | None => false,
                        };
                        let Some(last) = reds.last(&red.test).filter(|_| !rests && !reds.is_told(red, now, self.conf.again_ms)) else { continue };
                        let full = self.conf.hunts_at_once == 0 || running >= MAX_ACTIVE_HUNTS;
                        let (first, wait) = match hunts.get(&red.test) {
                            _ if !reds.asks_main_first(red) => (false, false),
                            Some(Hunted::Asked { since_ms }) => (false, awaited(*since_ms)),
                            // Main may have cured it while it stood in line.
                            Some(Hunted::StillRed { at_ms }) => (full && now >= at_ms.saturating_add(self.conf.again_ms), false),
                            _ => (true, true),
                        };
                        if first {
                            ask.push(red.clone());
                        }
                        if full || wait {
                            waiting += 1;
                            continue;
                        }
                        let settled = |l: &Landed| held(&board.apart).contains(&(red.test.clone(), l.place.commit.clone())) || self.log.after(0, usize::MAX).is_ok_and(|rows| take_out::is_gone(&rows, l));
                        let known = reds.known(red, settled);
                        running += 1;
                        hunts.insert(red.test.clone(), Hunted::Now);
                        to_spawn.push((red.clone(), last.clone(), known));
                    }
                    let start_main = self.conf.hunts_at_once > 0 && !ask.is_empty() && !hunts.values().any(|h| matches!(h, Hunted::Asked { since_ms } if awaited(*since_ms)));
                    if start_main {
                        hunts.extend(ask.iter().map(|red| (red.test.clone(), Hunted::Asked { since_ms: now })));
                    }
                    // Register ALL participants BEFORE spawning any thread so the whole batch reaches the broker together.
                    let mut parts = broker.register(to_spawn.len() + usize::from(start_main));
                    let ctx_ref = &ctx;
                    for (red, last, known) in to_spawn {
                        let part = parts.pop().unwrap();
                        hs.spawn(move || self.one_hunt(ctx_ref, part, &red, &last, known.as_ref()));
                    }
                    if start_main {
                        let part = parts.pop().unwrap();
                        hs.spawn(move || self.main_first(ctx_ref, part, &ask, now));
                    }
                    (open.len(), running, waiting)
                };
                self.hunts_live(board, open, running, waiting);
                let until = self.time.now_ms().saturating_add(self.conf.look_ms);
                while self.time.now_ms() < until && !(self.over)() && !board.hunts_nudge.swap(false, Ordering::SeqCst) && !broker.is_stopped() {
                    std::thread::sleep(NAP);
                }
            }
            Ok(())
        })
    }

    /// What passes on main's newest head is spared its hunt. One pass closes no red, for some are red only now and then: it is
    /// no answer in the log, so the red stays open with all its suspects, and is hunted when it comes back.
    fn main_first(&self, ctx: &HuntCtx<'_>, part: Participant<'_>, reds: &[Red], since_ms: u64) {
        let look = || match self.look(ctx.board, ctx.broker, &part, reds, Pace::Now)? {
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
        let mut still_red = false;
        for red in reds {
            // It took too long, and the red went its way.
            if !matches!(hunts.get(&red.test), Some(Hunted::Asked { since_ms: s }) if *s == since_ms) {
                continue;
            }
            match spared.get(&red.test).map(|now| self.spare(red, now)) {
                Some(Ok(true)) => drop(hunts.remove(&red.test)),
                // Said already: it rests, so that it is not asked again at once.
                Some(Ok(false)) => {
                    let rest = Hunted::Rest { round: ctx.board.rounds.load(Ordering::SeqCst), until_ms: at_ms.saturating_add(self.conf.again_ms) };
                    hunts.insert(red.test.clone(), rest);
                }
                _ => {
                    hunts.insert(red.test.clone(), Hunted::StillRed { at_ms });
                    still_red = true;
                }
            }
        }
        drop(hunts);
        if still_red {
            ctx.board.hunts_nudge.store(true, Ordering::SeqCst);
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
                (self.follow)()?;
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
        let mut now_ms = self.time.now_ms();
        let soon = |l: &Looked| pace == Pace::Search && l.gone.is_none() && now_ms < l.at_ms.saturating_add(LOOK_AGAIN_MS);
        let reds: Vec<&Red> = { let looked = held(&board.looked); reds.iter().filter(|r| !looked.get(&r.test).is_some_and(soon)).collect() };
        let mut spared = HashMap::new();
        if reds.is_empty() {
            return Ok(Look::Checked(spared));
        }
        part.away(|| (self.follow)())?;
        self.sync_builds(board)?;
        let head = if pace == Pace::BeforeOut {
            let Some(n0) = held(&board.builds).builds.line.len().checked_sub(1) else {
                return Ok(Look::Checked(spared));
            };
            match self.wait_confirm_head(board, part, n0)? {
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
        let run_solo = pace == Pace::BeforeOut;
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
                    Pace::Now => false,
                    Pace::Search => last.is_some_and(|l| l.head == head.commit),
                    Pace::BeforeOut => last.is_some_and(|l| l.head == head.commit && l.solo),
                };
                if head_at > floor && !already {
                    looked.insert(t.clone(), Looked { head: head.commit.clone(), at_ms: now_ms, solo: run_solo, gone: None });
                    asks.push(Ask { check: Check::Test(t.clone()), place: head.clone(), why: For::Blame, change: None, wall_ms: self.conf.out.wall_ms });
                }
            }
        }
        let passed = |p: &Proof| p.answer == Answer::Passed && p.place == head;
        let (said, alone) = if run_solo {
            (Vec::new(), broker.run_concrete(&asks, &BTreeSet::new(), Priority::MainFirst, true))
        } else {
            let said = broker.run_concrete(&asks, &BTreeSet::new(), Priority::MainFirst, false);
            let again: Vec<Ask> = asks.iter().filter(|a| said.iter().any(|p| passed(p) && p.check == a.check)).cloned().collect();
            let alone = broker.run_concrete(&again, &BTreeSet::new(), Priority::MainFirst, true);
            if !alone.is_empty() {
                let mut looked = held(&board.looked);
                for p in &alone {
                    if let Check::Test(t) = &p.check {
                        if let Some(l) = looked.get_mut(t).filter(|l| l.head == head.commit) {
                            l.solo = true;
                        }
                    }
                }
            }
            (said, alone)
        };
        let gone = |p: &Proof| matches!(&p.answer, Answer::NotAnswered(why) if why == NO_SUCH_TEST || why.starts_with(RAN_NOTHING));
        for p in said.iter().chain(&alone).filter(|p| p.place == head) {
            let Check::Test(t) = &p.check else { continue };
            if gone(p) {
                if let Some(l) = held(&board.looked).get_mut(t) {
                    l.gone = Some(seq);
                }
                spared.insert(t.clone(), Now::Gone { on: head.commit.clone(), news: true });
            }
        }
        for p in alone.into_iter().filter(passed) {
            if let Check::Test(t) = p.check {
                spared.insert(t, Now::Green(p.place.commit));
            }
        }
        Ok(Look::Checked(spared))
    }

    /// Writes down that a red is not searched, and why. False: that was said before.
    fn spare(&self, red: &Red, now: &Now) -> Result<bool, Fault> {
        let why = match now {
            Now::Green(head) => format!("green once on {head}, so it was not hunted. It stays open"),
            Now::Gone { news: false, .. } => return Ok(false),
            Now::Gone { on, .. } => format!("no such test ran on {on}: deleted, renamed, or it skips itself there. So it was not hunted"),
        };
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

    fn one_hunt(&self, ctx: &HuntCtx<'_>, part: Participant<'_>, red: &Red, last: &LastRed, known: Option<&Landed>) {
        let went = catch_unwind(AssertUnwindSafe(|| if self.red_again(ctx, &part, red, last)? { self.hunt(ctx, &part, red, known) } else { Ok(0) }));
        drop(part);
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
                self.conf.again_ms
            }
            Err(_) => {
                (self.say)(&format!("the hunt for {} ended in a panic", red.test));
                self.conf.again_ms
            }
        };
        let mut hunts = held(&ctx.board.hunts);
        // What came of a hunt that ended well is in the log, and says when the next one is due.
        if rest == 0 {
            hunts.remove(&red.test);
        } else {
            let round = ctx.board.rounds.load(Ordering::SeqCst);
            hunts.insert(red.test.clone(), Hunted::Rest { round, until_ms: self.time.now_ms().saturating_add(rest) });
        }
    }

    /// The second look at a red, on another box, while the round that saw it goes on. A pass there is an unsteady test, and
    /// nothing is hunted. What it says is in the log, so the round asks it no more.
    fn red_again(&self, ctx: &HuntCtx<'_>, _part: &Participant<'_>, red: &Red, last: &LastRed) -> Result<bool, Fault> {
        let check = Check::Test(red.test.clone());
        let ask = Ask { check, place: last.place.clone(), why: For::Blame, change: None, wall_ms: self.conf.behind.wall_ms };
        let (mut times, mut none) = (last.times, 0);
        while times <= self.conf.behind.reruns {
            // Proof check: always run alone so a neighbor in a shared job can never turn a passing test red on a second box.
            // Prioritized ahead of bisection so all surviving reds clear `red_again` and enter the search as one shared wave.
            let said = ctx
                .broker
                .run_concrete(std::slice::from_ref(&ask), &last.runners, Priority::RedAgain, true)
                .into_iter()
                .find(|p| p.check == ask.check && p.place == ask.place);
            let said = said.ok_or_else(|| Fault("a red was asked again and nobody answered".into()))?;
            self.log.append(self.time.now_ms(), Event::Answered(said.clone()))?;
            match said.answer {
                Answer::Failed => times += 1,
                Answer::Passed => return Ok(false),
                Answer::NotAnswered(why) if none >= self.conf.out.ask_again => return Err(Fault(format!("no second look: {why}"))),
                Answer::NotAnswered(_) => none += 1,
            }
        }
        Ok(true)
    }

    /// How long this red rests now. Not at all: a change went out, or main is green again, or it is not what is known already.
    fn hunt(&self, ctx: &HuntCtx<'_>, part: &Participant<'_>, red: &Red, known: Option<&Landed>) -> Result<u64, Fault> {
        let board = ctx.board;
        let run = BatchedRun::new(self, board, ctx.broker, part);
        let enter = BatchedEnter::new(self, board, part);
        let has = |place: &Place, test: &TestId| -> Result<bool, Fault> {
            let now = self.time.now_ms();
            part.away(|| board.lists.has(&place.commit, test, || board.waits.during(now, format!("the tests of {}", place.commit), || self.shop.list(place))))
        };
        let blame = Blame { set: self.conf.out.clone(), run: &run, has: &has, trees: ctx.trees, reach: self.reach, enter: &enter, log: self.log, time: self.time, going: &board.going };
        let because = Because::Test(red.test.clone());
        let since = red.first_red.commit.clone();
        // Of two landings of one name among the suspects the newer one.
        let suspect = |change: &ChangeId| red.between.iter().rfind(|l| l.change == *change);
        let keep = |change: ChangeId| {
            let landed = suspect(&change).map(|l| l.place.commit.clone());
            drop(held(&board.kept).insert(red.test.clone(), Found { change, landed, since: since.clone() }));
        };
        // What was found for an older red, or is out since, says nothing of this one.
        let rows = self.log.after(0, usize::MAX)?;
        let kept = held(&board.kept).get(&red.test).filter(|k| k.since == since && suspect(&k.change).is_some_and(|l| k.landed.as_ref() == Some(&l.place.commit) && !take_out::is_gone(&rows, l))).cloned();
        let kept = kept.or_else(|| known.map(|l| Found { change: l.change.clone(), landed: Some(l.place.commit.clone()), since: since.clone() }));
        // What waits for the word of a person costs nothing meanwhile.
        let named = |change: &ChangeId, why: &str| {
            (self.say)(&format!("STAYS: {} is guilty of {}: {why}", change.0, red.test));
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
            match self.with_those_on_it(&board.going, &change, &paths, &because, Some((&blame, red)))? {
                Fell::Out => {
                    (self.say)(&format!("hunt {}: {} was found before, is red again, and goes now", red.test, change.0));
                    return blame.ended(red, &End::Out { changes: vec![change], together: Vec::new() }, None).map(|()| 0);
                }
                Fell::Named(why) => {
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
        if let Look::Checked(mut spared) = self.look(board, ctx.broker, part, std::slice::from_ref(red), Pace::Search)? {
            if let Some(now) = spared.remove(&red.test) {
                return Ok(if self.spare(red, &now)? { 0 } else { self.conf.again_ms });
            }
        }
        (self.say)(&format!("looks for the cause of {}: searches among {} suspects", red.test, red.between.len()));
        let hunt = blame.hunt_with_picker(red, Some(&run))?;
        let (rounds, runs) = (hunt.rounds, hunt.proofs.len());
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
            End::Held { ref change, why: Hold::Clash(ref paths) } => match self.with_those_on_it(&board.going, change, paths, &because, Some((&blame, red)))? {
                Fell::Out => true,
                Fell::Stays => false,
                Fell::Named(why) => {
                    blame.ended(red, &End::Held { change: change.clone(), why: Hold::AsksAWord(why.clone()) }, hunt.says.as_deref())?;
                    return named(change, &why);
                }
            },
            End::Held { ref change, why: Hold::AsksAWord(ref why) } => return named(change, why),
            _ => false,
        };
        if let End::Held { ref change, why: Hold::Clash(ref paths) } = hunt.end {
            if found {
                blame.ended(red, &End::Out { changes: vec![change.clone()], together: Vec::new() }, hunt.says.as_deref())?;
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

    fn named(&self, going: &Going, change: &ChangeId, by: &Named, why: &str) -> Result<(), Fault> {
        (self.follow)()?;
        let end = {
            let landed = self.log.after(0, usize::MAX)?.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { (l.change == *change).then(|| l.clone()) } else { None });
            let _leaving = going.begin(&landed);
            by_word(change, by, why, self.enter, self.log)?
        };
        let by = by.as_str();
        match end {
            End::Out { .. } | End::Cured => {}
            End::Held { why: Hold::Clash(ref paths), .. } => {
                match self.with_those_on_it(going, change, paths, &Because::Word { by: by.into(), why: why.into() }, None)? {
                    Fell::Out => {}
                    Fell::Named(why) => return Err(Fault(why)),
                    Fell::Stays => return Err(Fault(format!("{} is named by {by} and later changes stand on it in {paths:?}", change.0))),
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
            Event::Stays { change: c, .. } if c == change => Some(None),
            Event::Landed(l) if l.change == *change => Some(Some(l.author.clone())),
            _ => None,
        });
        let Some(Some(author)) = last else { return Ok(()) };
        if red.between.iter().rfind(|l| l.change == *change).is_none_or(|l| take_out::is_gone(&rows, l)) {
            return Ok(());
        }
        let why = format!(
            "{} is red with it. It does not come out with the at most {} later changes that may go with it, in {}. So {author} repairs it: a cure on top of main, handed in like any change",
            red.test, self.conf.fall_with, paths.join(" ")
        );
        (self.say)(&format!("STAYS: {}: {why}", change.0));
        self.log.append(self.time.now_ms(), Event::Stays { change: change.clone(), by: FALL_WORD.into(), since_ms: self.time.now_ms(), why }).map(drop)
    }

    /// Takes a guilty change out together with the later ones that stand on it, the newest first. For a test the evidence is
    /// asked here: red on the newest head, green without all of them. False: nothing went out.
    /// For a test it is the landing among its suspects that goes, and for a word the newest one.
    fn with_those_on_it(&self, going: &Going, change: &ChangeId, paths: &[String], because: &Because, hunt: Option<(&Blame<'_>, &Red)>) -> Result<Fell, Fault> {
        let mut paths = paths.to_vec();
        // Main moved on under it: what stands on the guilty one is looked up again at once, a bounded number of times.
        for _ in 0..=self.conf.out.ask_again {
            if let Some(done) = self.fall(going, change, &mut paths, because, hunt)? {
                return Ok(done);
            }
        }
        (self.say)(&format!("{} is guilty and stays: each time another one landed or went out on {paths:?} first", change.0));
        Ok(Fell::Stays)
    }

    /// One try. None: main moved on meanwhile.
    fn fall(&self, going: &Going, change: &ChangeId, paths: &mut Vec<String>, because: &Because, hunt: Option<(&Blame<'_>, &Red)>) -> Result<Option<Fell>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let landed: Vec<&Landed> = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None }).collect();
        let suspect = hunt.map(|(_, red)| red.between.iter().rfind(|l| l.change == *change).map(|l| &l.place.commit));
        let is = |l: &&Landed| l.change == *change && suspect.is_none_or(|of| of == Some(&l.place.commit));
        let Some(at) = landed.iter().rposition(is).filter(|at| !take_out::is_gone(&rows, landed[*at])) else { return Ok(Some(Fell::Stays)) };
        let Some(head) = landed.last().map(|l| l.place.clone()) else { return Ok(Some(Fell::Stays)) };
        let guilty = landed[at];
        let on_it = |l: &&&Landed| l.undoes.is_none() && paths.iter().any(|p| l.touched.paths.contains(p)) && !take_out::is_gone(&rows, l);
        let later: Vec<&Landed> = landed[at + 1..].iter().rev().filter(on_it).copied().collect();
        // None or one, if that is enough; else all of them from the newest down.
        let alone = std::iter::once(Vec::new()).chain(later.iter().map(|l| vec![*l]));
        let many = (2..=later.len()).map(|n| later[..n].to_vec());
        let mut found = None;
        for group in alone.chain(many).filter(|g| g.len() <= self.conf.fall_with) {
            let all: Vec<&Landed> = group.iter().copied().chain([guilty]).collect();
            if let Made::Place(without) = self.trees.without(&head, &all)? {
                found = Some((group, without));
                break;
            }
        }
        let Some((mut group, mut without)) = found else { return Ok(Some(Fell::Stays)) };
        // One that touched the same file and does not stand on it stays: main comes apart without it going.
        for l in group.clone() {
            let less: Vec<&Landed> = group.iter().copied().filter(|g| g.place.commit != l.place.commit).collect();
            let all: Vec<&Landed> = less.iter().copied().chain([guilty]).collect();
            if let Made::Place(place) = self.trees.without(&head, &all)? {
                (group, without) = (less, place);
            }
        }
        // The same evidence as for one change alone.
        let leaving = going.begin(group.iter().copied().chain([guilty]));
        if let Some((blame, red)) = hunt {
            let all: Vec<Landed> = group.iter().copied().chain([guilty]).cloned().collect();
            // Another one that went out meanwhile may have been enough: then the red is asked again, if it is still there.
            if !blame.may_go(red, &all, &head, &without)? {
                return Ok(Some(Fell::Stays));
            }
            if !blame.holds(red, &head.commit, &leaving)? {
                return Ok(None);
            }
        }
        // Asked of all before the first one goes. A person's word is enough for it, the machine's is not.
        let machine = !matches!(because, Because::Word { by, .. } if !is_own_word(by));
        if let Some(l) = group.iter().copied().chain([guilty]).find(|l| machine && l.touched.for_good()) {
            return Ok(Some(Fell::Named(take_out::asks_a_word(change, l))));
        }
        let falls = Because::Word { by: FALL_WORD.into(), why: format!("it stands on {}, which goes out: {because:?}", change.0) };
        for (l, why) in group.iter().map(|l| (*l, &falls)).chain([(guilty, because)]) {
            match self.enter.undo_at(&l.change, &l.place.commit, why)? {
                Some(Entered::Landed(_)) => {}
                None => return Ok(None),
                Some(Entered::Refused(Refusal::Conflict { paths: more, .. })) => {
                    paths.extend(more);
                    return Ok(None);
                }
                Some(Entered::Refused(why)) => return Err(Fault(format!("main refused the take-out of {}: {why:?}", l.change.0))),
            }
        }
        Ok(Some(Fell::Out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Rows;
    use crate::seams::Listed;

    struct Idle;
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
                touched: crate::kinds::Touched { parts: BTreeSet::from(["app".into()]), ..Default::default() },
                chosen: vec![],
                asked_at_ms: n as u64,
                waited: vec![],
                undoes: None,
            };
            log.append(n as u64, Event::Landed(l)).unwrap();
            log.append(
                n as u64,
                Event::Answered(Proof {
                    check: Check::Types(BTreeSet::from(["app".into()])),
                    place: place(n),
                    answer: Answer::Passed,
                    inputs: None,
                    runner: "b1".into(),
                    job: format!("j{n}"),
                    started_ms: n as u64,
                    ended_ms: n as u64,
                    core_ms: 1,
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
                touched: crate::kinds::Touched { parts: BTreeSet::from(["app".into()]), ..Default::default() },
                chosen: vec![],
                asked_at_ms: next as u64,
                waited: vec![],
                undoes: None,
            }),
        )
        .unwrap();
        log.append(
            next as u64,
            Event::Answered(Proof {
                check: Check::Types(BTreeSet::from(["app".into()])),
                place: place(next),
                answer: Answer::Passed,
                inputs: None,
                runner: "b1".into(),
                job: format!("j{next}"),
                started_ms: next as u64,
                ended_ms: next as u64,
                core_ms: 1,
            }),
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
                    touched: crate::kinds::Touched { parts: BTreeSet::from(["app".into()]), ..Default::default() },
                    chosen: vec![],
                    asked_at_ms: n as u64,
                    waited: vec![],
                    undoes: None,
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

    fn test_conf() -> Conf {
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
