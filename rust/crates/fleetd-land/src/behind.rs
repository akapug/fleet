//! C. The standing runner: every test has its own clock, and a fixed number of cores goes to the tests that stand to say
//! the most, always on the newest head. It holds no change up.
//!
//! A test is DUE when what it reads is not what its last pass read. Otherwise the pass still counts and the test is not run.
//! One listing of the newest head serves every due test; the heads between two listings are never built. A round ends when its
//! tests have their first answer: the second looks at its reds go on beside the next one ([Standing::beside]), and a test that
//! is out for one is not asked anew until it is back, or its answer would come too late to count. A red counts when
//! the same test, once more on the same head with only the other reds beside it, is red again; a red that goes away is unsteady, and no pass. A red
//! without its second look is always due, whoever saw it: on whichever head is newest.
//!
//! Nothing is kept here that the log does not hold: after a restart the first listing finds the same tests due. A `Shop` knows
//! how a project lists its tests and runs one; nothing here does.

use crate::clocks::Clocks;
use crate::joined::Builds;
use crate::kinds::{Answer, Because, ChangeId, Check, Digest, Fault, Landed, Names, Oid, Place, Proof, TestId, Touched};
use crate::log::{Ended, Entry, Event, LandedRef, Log};
pub use crate::log::Tally;
use crate::words;
use crate::seams::{Ask, Carried, For, Listed, Red, Shop, Time};
use crate::watch::Busy;
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Rows of the log read at once.
const PAGE: usize = 4096;

/// The settings of the standing runner. There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
pub struct Conf {
    /// Cores it holds, and never more.
    pub cores: u32,
    /// How long one round of asks may take on those cores, so that the next round starts on a newer head.
    pub round_ms: u64,
    /// A due test older than this is late: it goes first, and it is named.
    pub longest_age_ms: u64,
    /// A pass is asked again after this long even where nothing it read has changed.
    pub keep_ms: u64,
    /// The same for a test that guards a named danger (money, a login, a secret): it is asked again on the newest head after
    /// this long, before anything that landed.
    pub guard_ms: u64,
    /// Times a red is asked again, with only the other reds beside it, before it counts.
    pub reruns: u32,
    /// Over this one test is stopped.
    pub wall_ms: u64,
    /// What a test is taken to cost before it has run once.
    pub guess_core_ms: u64,
    /// How many times more a test counts that guards a named danger.
    pub danger_weight: u64,
    /// It says in the log at least this often that it lives, also in the middle of a long build. A step longer than
    /// `longest_age_ms` says nothing more: that is no life.
    pub beat_ms: u64,
    /// Minimum time between the starts of two full rounds when nothing is red, due by clock, or asked now.
    /// Absent or 0 = as today (begin a round as soon as main moves).
    #[serde(default)]
    pub apart_ms: u64,
    /// So many landings behind the last listed head end that pause too: what one red round has to search stays bounded.
    /// Absent or 0 = no bound.
    #[serde(default)]
    pub apart_landings: u64,
    /// So long a pass stands although what the test reads has changed, where no landing since it changed a file of the
    /// test's crate: the runner is sent [UNTOUCHED] for it. A test that reads the tree stands so for `guard_ms` at most, and
    /// not at all where it ever took a change out. Every other test that did, and one that guards a named danger, whichever
    /// it is, stands for `guard_ms` at most. Every test of a part a take-out names is asked as without this. Absent or 0 = as
    /// without it.
    /// Changes to dependencies or external includes may wait too. Expiry makes a test due, not necessarily finished.
    #[serde(default)]
    pub whole_ms: u64,
}

/// Sent to the runner as the digest of a pass whose crate was not touched, and listed by it as what a test reads that it
/// left out so: nothing is known of it at that head, so its last green stays where it was.
pub const UNTOUCHED: &str = "*";

/// The same of a pass younger than [Conf::guard_ms]: the runner leaves out a test that reads the tree for it too. One that
/// does not know the word runs the test. In the log it is [UNTOUCHED].
pub const UNTOUCHED_YOUNG: &str = "*young";

/// Whether a change of this file is a change to the crate in this folder: a file of it, or one of the workspace that holds
/// the crates and is in none of them (its manifest, its lock).
fn changes(path: &str, folder: &str) -> bool {
    under(path, folder) || folder.split_once('/').zip(folder.rsplit_once('/')).is_some_and(|((root, _), (crates, _))| under(path, root) && !under(path, crates))
}

fn under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

fn is_workspace_lock(path: &str, folder: &str) -> bool {
    folder.split_once('/').is_some_and(|(root, _)| path.strip_prefix(root) == Some("/Cargo.lock"))
}

/// Whether this landing touches `branch` on main: it is a landing of the branch, or it takes the branch out.
fn touches_branch(l: &LandedRef, branch: &str) -> bool {
    crate::desk::branch_of(&l.change) == branch || l.undoes.as_ref().is_some_and(|u| crate::desk::branch_of(u) == branch)
}

/// A due test that nobody has answered for longer than allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Late {
    pub test: TestId,
    pub age_ms: u64,
}

/// What one round did.
#[derive(Debug, Default)]
pub struct Round {
    pub head: Option<Landed>,
    /// Proofs written, the second looks at a red with them.
    pub proofs: Vec<Proof>,
    /// Confirmed reds, for whoever goes round by round. The engine's hunts read each red from the log as it comes.
    pub reds: Vec<Red>,
    pub late: Vec<Late>,
    /// Tests whose standing green pass from an earlier round held on this head without being re-run here.
    pub carried: usize,
    /// Listed tests the runner left out because their crate was not touched: their green is of an older head.
    pub unread: usize,
    /// Tests with no answer on this head when the round ended. One that said both red and green there has answered.
    pub due: usize,
    /// Tests that skip themselves on this head. They are asked again when something lands in their part.
    pub skipped: usize,
    /// How many landed after the head and have not built as they stand: no round tests them yet.
    pub unbuilt: usize,
    /// How many tests it asked, a second look at a red not counted, and how many of them were answered.
    pub ended: Option<Ended>,
    /// NO VERDICT: so many were asked, not one was answered, and why. Nothing is written of them one by one.
    pub silent: Option<(usize, String)>,
    /// The tests this round asked and got no answer of, in the order asked.
    pub no_answer: Vec<TestId>,
    /// Those whose job said nothing of them for the second round in a row: told like a red, once.
    pub twice: Option<words::NoAnswer>,
    /// When the runner waits out `apart_ms` before beginning the next full round: the earliest start time (ms).
    pub waiting_until: Option<u64>,
    /// Whether this round listed a new head, and it was the newest landing: an older one is not the head that an ask named.
    pub listed_new: bool,
    /// Why this round began on its new head when it did, and not after the pause. None where no new head began.
    pub why_now: Option<&'static str>,
}

/// The seconds in the words "N s of test time": how long each test took by its own clock, added up. That is no CPU,
/// and more tests side by side make it longer at the same work.
pub(crate) fn test_time_s(words: &str) -> Option<u64> {
    words.strip_suffix(" s of test time").or_else(|| words.strip_suffix(" core s"))?.trim().parse().ok()
}

impl fmt::Display for Round {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(earliest_ms) = self.waiting_until {
            return write!(f, "{}", say_wait(earliest_ms));
        }
        if let Some((n, why)) = &self.silent {
            return write!(f, "{SILENT}: {n} tests without an answer at {}: {why}", self.head.as_ref().map_or("none", |h| h.place.commit.as_str()));
        }
        let count = |a: fn(&Answer) -> bool| self.proofs.iter().filter(|p| a(&p.answer)).count();
        let core_ms: u64 = self.proofs.iter().map(|p| p.core_ms).sum();
        let head = self.head.as_ref().map_or("none", |h| h.place.commit.as_str());
        let (green, red, none) = (count(|a| *a == Answer::Passed), count(|a| *a == Answer::Failed), count(|a| matches!(a, Answer::NotAnswered(_)) && !a.is_skipped()));
        // A test that failed and was not borne out red by a second look yet, or ever: without it "red" reads as every failure.
        let once: HashSet<&TestId> = self.proofs.iter().filter(|p| p.answer == Answer::Failed).filter_map(|p| match &p.check {
            Check::Test(t) if self.reds.iter().all(|r| r.test != *t) => Some(t),
            _ => None,
        }).collect();
        if self.carried > 0 {
            write!(f, "head {head}: {green} passed, {} carried, {red} failed, {none} not answered in {} s of test time; {} due, {} late, {} red twice, {} failed once", self.carried, core_ms / 1000, self.due, self.late.len(), self.reds.len(), once.len())?;
        } else {
            write!(f, "head {head}: {green} passed, {red} failed, {none} not answered in {} s of test time; {} due, {} late, {} red twice, {} failed once", core_ms / 1000, self.due, self.late.len(), self.reds.len(), once.len())?;
        }
        if self.skipped > 0 { write!(f, ", {} skipped by themselves", self.skipped)? }
        if self.unread > 0 { write!(f, ", {} {UNREAD}", self.unread)? }
        if self.unbuilt > 0 { write!(f, "{UNBUILT}{}", self.unbuilt)? }
        if self.no_answer.is_empty() { Ok(()) } else { write!(f, "{NO_ANSWER_FROM}{}", words::first_tests(&self.no_answer[..self.no_answer.len().min(words::NAMED_TESTS)], self.no_answer.len())) }
    }
}

impl Round {
    pub fn tally(&self) -> Option<Tally> {
        if self.waiting_until.is_some() || self.silent.is_some() {
            return None;
        }
        let head = self.head.as_ref()?.place.commit.clone();
        let count = |a: fn(&Answer) -> bool| self.proofs.iter().filter(|p| a(&p.answer)).count() as u64;
        Some(Tally {
            head,
            passed: count(|a| *a == Answer::Passed),
            carried: self.carried as u64,
            failed: count(|a| *a == Answer::Failed),
            unanswered: count(|a| matches!(a, Answer::NotAnswered(_)) && !a.is_skipped()),
            due: self.due as u64,
            late: self.late.len() as u64,
            red: self.reds.len() as u64,
            skipped: self.skipped as u64,
            unread: self.unread as u64,
        })
    }
}

/// [Round::why_now] where the caller hurried it: only the caller knows for whom.
pub const HURRIED: &str = "hurried";

/// After the number of tests of [Round::unread].
const UNREAD: &str = "not read at this head";

/// Before the number of landings the head of a round is behind.
const UNBUILT: &str = "; landed after it and not built: ";

/// The counts of a beat's `did`, when it is an ended round's own word ([`Round`]'s display).
pub fn tally(did: &str) -> Option<Tally> {
    let rest = did.strip_prefix("head ")?;
    let rest = rest.split_once(NO_ANSWER_FROM).map_or(rest, |(counts, _)| counts);
    let rest = rest.split_once(UNBUILT).map_or(rest, |(counts, _)| counts);
    let (head, counts) = rest.split_once(": ")?;
    let head = Oid::try_from(head.to_owned()).ok()?;
    let (asked, end) = counts.split_once("; ")?;
    let mut asked = asked.split(", ");
    let passed: u64 = asked.next()?.strip_suffix(" passed")?.parse().ok()?;
    let next = asked.next()?;
    let (carried, failed_part) = match next.strip_suffix(" carried") {
        Some(c) => (c.parse().ok()?, asked.next()?),
        None => (0, next),
    };
    let failed: u64 = failed_part.strip_suffix(" failed")?.parse().ok()?;
    let (unanswered, core) = asked.next()?.split_once(" not answered in ")?;
    let unanswered: u64 = unanswered.parse().ok()?;
    test_time_s(core)?;
    if asked.next().is_some() {
        return None;
    }
    let mut end = end.split(", ");
    let due: u64 = end.next()?.strip_suffix(" due")?.parse().ok()?;
    let late: u64 = end.next()?.strip_suffix(" late")?.parse().ok()?;
    // Logs hold both: "N red", and since then "N red twice, M failed once".
    let reds = end.next()?;
    let red: u64 = match reds.strip_suffix(" red twice") {
        Some(n) => {
            let _: u64 = end.next()?.strip_suffix(" failed once")?.parse().ok()?;
            n
        }
        None => reds.strip_suffix(" red")?,
    }
    .parse()
    .ok()?;
    let mut next = end.next();
    let skipped = match next.and_then(|s| s.strip_suffix(" skipped by themselves")) {
        Some(s) => {
            next = end.next();
            s.parse().ok()?
        }
        None => 0,
    };
    let unread = match next {
        Some(s) => s.strip_suffix(UNREAD)?.trim_end().parse().ok()?,
        None => 0,
    };
    if end.next().is_some() {
        return None;
    }
    Some(Tally { head, passed, carried, failed, unanswered, due, late, red, skipped, unread })
}

/// Compact record of the last standing pass for one test (avoids retaining a full `Proof` per test).
#[derive(Debug, Clone)]
struct PassMark {
    commit: Oid,
    tree: Oid,
    inputs: Option<Digest>,
    ended_ms: u64,
}

/// What the log says of one test beyond its clock.
#[derive(Debug, Default)]
struct Past {
    /// The last pass that stands.
    pass: Option<PassMark>,
    /// Where the last red that counts was seen, and what the test read there when it first failed.
    red: Option<(Option<Digest>, Oid)>,
    failed: Option<(Option<Digest>, Oid)>,
    /// Consecutive clean passes on the failed digest since the last failure (matches `answered::History` needing 2 greens after red).
    greens_after_fail: Option<u32>,
    /// Distinct commits on main where this test had a confirmed non-unsteady red.
    confirmed_reds: HashSet<Oid>,
    core_ms: u64,
    /// What the tests themselves took on that pass: the runner's own time, 0 when it did not say one.
    tests_ms: u64,
    /// How far down main the last answer stood that was read here. One of an older head comes from a hunt and changes nothing.
    at: usize,
    /// Answers in a row on one commit: the commit, passes, reds, and no answers.
    here: Option<(Oid, u32, u32, u32)>,
    /// Its last word is that it skips itself.
    skips: bool,
}

#[derive(Debug)]
struct Due {
    since_ms: u64,
    danger: bool,
    /// Nothing it reads has changed: the clock of the guards asks.
    by_clock: bool,
    /// Its place in the order of the change that chose it, the best one if there are several.
    chosen: Option<usize>,
    /// What the listing says it reads there: written beside a pass whose own program does not say it.
    reads: Option<Digest>,
    /// The listing before had no such test, and a landing since touched its part: asked before all others, so that one that
    /// was never green is known at once.
    born: bool,
}

/// A crate, with indexes in `landed`, oldest first: a round asks them of its head, which may be behind the newest landing.
struct Crate {
    folder: String,
    /// The landings that changed it.
    changed: Vec<usize>,
    /// The take-outs that named it among their parts: that changed it, or a crate it builds against.
    out: Vec<usize>,
}

/// The newest of these landings, oldest first, that the head at `head_at` holds.
fn newest_in(landings: &[usize], head_at: usize) -> Option<usize> {
    landings[..landings.partition_point(|&at| at <= head_at)].last().copied()
}

/// A change a hunt of one part found guilty, or that went out for its red.
#[derive(Clone)]
struct Guilty {
    /// `branch_of` the change.
    branch: String,
    /// Index in `landed` of the change's own landing.
    at: usize,
}

/// Cap on unlanded commits whose pre-land test proofs are retained in case they land shortly after.
const EARLY_MAX: usize = 1024;

#[derive(Default)]
struct State {
    read_to: u64,
    landed: Vec<(u64, LandedRef)>,
    /// O(1) commit -> index into `landed`.
    landed_at: HashMap<Oid, usize>,
    /// Index in `landed` of the newest take-out commit, if any.
    last_out: Option<usize>,
    /// The take-outs with a file in no crate, or that do not say their parts, oldest first: for the tests that are of no crate.
    last_out_beside: Vec<usize>,
    /// Index in `landed` of the newest cure landing (re-landing of a taken-out/guilty branch, or an `Ending::Cured` hunt).
    last_cure: Option<usize>,
    /// By part, the changes its hunts found guilty or that went out for its reds: a "failed once" red of a head
    /// that still holds one is not asked there again once that change's own cure stands on main past it.
    held_guilty: HashMap<String, Vec<Guilty>>,
    /// By branch, where the log took a change out that names no landing of its own: the landing count when the
    /// row was read, so a head before it still holds what went out.
    taken_outs: HashMap<String, usize>,
    /// By branch, the commits a reading named as the fix of one of its changes.
    fixes: HashMap<String, Vec<Oid>>,
    /// Branches of changes taken out or named guilty by a hunt; their next landing is a cure.
    cure_branches: HashSet<String>,
    /// When the last full round of this program began (None until a round of this program has ended).
    last_began_ms: Option<u64>,
    /// Landings before this index in `landed` had their own test files asked in a pause ([State::own_tests]).
    own_asked: usize,
    past: HashMap<TestId, Past>,
    /// Tests that a change was ever taken out for: left unread for [Conf::guard_ms] at most, and never where they read the tree.
    caught: HashSet<TestId>,
    /// By name, each crate the landings' parts named.
    crates: HashMap<String, Crate>,
    /// Single-test answers that came before the row of their commit, keyed by commit for O(1) drain.
    early: HashMap<Oid, Vec<Proof>>,
    early_order: VecDeque<Oid>,
    clocks: Clocks,
    builds: Builds,
    due: BTreeMap<TestId, Due>,
    /// The tests of the listed head. One that is gone from main is red no more.
    names: HashSet<TestId>,
    /// The passes that count on the listed head: until when, and whether the test guards a danger.
    kept: HashMap<TestId, (u64, bool, u64)>,
    /// The head the listing is of.
    listed: Option<Oid>,
    /// The head of the last listing in the log, whoever made it.
    was_listed: Option<Oid>,
    /// By test: in how many rounds in a row that asked it its job said nothing of it.
    missed: HashMap<TestId, u32>,
    /// Trees whose door type check passed, with the parts it covered: a marked test of a covered part stands there.
    /// An empty set covers every part.
    doors: HashMap<Oid, Names>,
}

/// The name in its beats.
pub const PART: &str = "behind";
/// How the beat of a round begins that got no answer at all.
pub const SILENT: &str = "NO ANSWER";
/// Where a round's beat begins to name the tests it got no answer of.
pub const NO_ANSWER_FROM: &str = "; no answer from ";
/// The beat of a project whose tests are its own, and what `fleet land heads` says of it.
pub const OWN: &str = "its tests are not run here: this project runs them itself after each landing";
pub(crate) const OWN_BEFORE: &str = "tests: the project's own";
/// How the beat of a round begins that could not be done.
pub const NO_ROUND: &str = "no round";
/// How a beat begins while the runner waits out `apart_ms` between full rounds.
pub const WAIT: &str = "next round at the earliest ";
/// How the beat of a round whose parts listing did not come whole begins, before the commit it ran on.
pub const INCOMPLETE: &str = "parts listing incomplete on ";

/// Formats the beat for waiting out `apart_ms` until `earliest_ms`.
pub fn say_wait(earliest_ms: u64) -> String {
    let sec = earliest_ms.div_ceil(1000);
    format!("{WAIT}{}, nothing is red", fleetd_infra::time::epoch_ts(sec as i64))
}

/// Reads back the earliest start timestamp (in ms) from a [`WAIT`] beat.
pub fn wait_until(did: &str) -> Option<u64> {
    let rest = did.strip_prefix(WAIT)?;
    let ts = rest.split_once(',').map_or(rest, |(ts, _)| ts).trim();
    let parsed = fleetd_infra::time::UtcTimestamp::parse_utc_seconds(ts)?;
    u64::try_from(parsed.unix_parts().0).ok().map(|s| s.saturating_mul(1000))
}
/// From so many tests on, none answered is a fault of the place and not of the tests.
const SILENT_FROM: usize = 20;
/// So many jobs look at reds again at once, however many rounds they come from.
const CONFIRM_WORKERS: usize = 3;

/// Reds of one head that are asked once more, on another box than this one.
struct Look {
    not_on: String,
    place: Place,
    tests: Vec<TestId>,
    /// Not asked here yet, and no red: one red in it is asked once more.
    first: bool,
}

#[derive(Default)]
struct Out {
    /// In the order they came.
    pending: VecDeque<Look>,
    /// Every test that waits for a second look or is at one.
    tests: HashSet<TestId>,
    /// Answers of looks that the next round counts.
    back: Vec<Proof>,
    fault: Option<Fault>,
    closed: bool,
}

impl Out {
    /// Puts one test with those that wait and are to be asked alike.
    fn wait(&mut self, place: &Place, test: TestId, not_on: String, first: bool) {
        match self.pending.iter_mut().find(|l| l.first == first && l.not_on == not_on && l.place == *place) {
            Some(look) => look.tests.push(test),
            None => self.pending.push_back(Look { not_on, place: place.clone(), tests: vec![test], first }),
        }
    }
}

/// The second looks, which no round waits for, and what a round in parts left without an answer.
#[derive(Default)]
struct Looks {
    out: Mutex<Out>,
    changed: Condvar,
    off: AtomicBool,
}

impl Looks {
    fn held(&self) -> MutexGuard<'_, Out> {
        self.out.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes in those that are not out already.
    fn push(&self, place: &Place, reds: impl IntoIterator<Item = (TestId, String)>) {
        let mut out = self.held();
        for (test, not_on) in reds {
            if !out.closed && out.tests.insert(test.clone()) {
                out.wait(place, test, not_on, false);
            }
        }
        self.changed.notify_all();
    }

    /// Takes in what a round in parts left without an answer: its first ask, which no round waits for.
    fn ask(&self, place: &Place, tests: impl IntoIterator<Item = TestId>) {
        let mut out = self.held();
        for test in tests {
            if !out.closed && out.tests.insert(test.clone()) {
                out.wait(place, test, String::new(), true);
            }
        }
        self.changed.notify_all();
    }

    /// The reds of a first ask are asked once more; they stay out meanwhile.
    fn again(&self, place: &Place, reds: impl IntoIterator<Item = (TestId, String)>) {
        let mut out = self.held();
        for (test, not_on) in reds {
            if !out.closed {
                out.wait(place, test, not_on, false);
            }
        }
        self.changed.notify_all();
    }

    /// Calls off what waits and what runs.
    fn close(&self) {
        self.off.store(true, Ordering::SeqCst);
        let mut out = self.held();
        out.closed = true;
        out.pending.clear();
        self.changed.notify_all();
    }

    /// Until nothing is out.
    fn idle(&self) {
        let out = self.held();
        drop(self.changed.wait_while(out, |o| !o.tests.is_empty() && !o.closed).unwrap_or_else(PoisonError::into_inner));
    }
}

/// Ends the hands with the work they stand beside, also with one that panics.
struct Closes<'a>(&'a Looks);

impl Drop for Closes<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A look is over, however it went.
struct Back<'a>(&'a Looks, Vec<TestId>);

impl Drop for Back<'_> {
    fn drop(&mut self) {
        let mut out = self.0.held();
        for t in &self.1 {
            out.tests.remove(t);
        }
        self.0.changed.notify_all();
    }
}

pub struct Standing<S> {
    conf: Conf,
    shop: S,
    rounds: AtomicU64,
    /// The last beat: when, and its words.
    said: Mutex<(u64, String)>,
    state: Mutex<State>,
    looks: Looks,
}

impl Conf {
    /// How long a pass counts where nothing the test reads has changed.
    fn keep(&self, danger: bool) -> u64 {
        if danger { self.guard_ms.min(self.keep_ms) } else { self.keep_ms }
    }
}

impl Past {
    fn read(&mut self, p: &Proof, reruns: u32) {
        self.skips = p.answer.is_skipped() || self.skips && matches!(p.answer, Answer::NotAnswered(_));
        self.core_ms = if p.core_ms > 0 { p.core_ms } else { self.core_ms };
        self.tests_ms = if p.tests_ms > 0 { p.tests_ms } else { self.tests_ms };
        let mut here = self.here.take().filter(|h| h.0 == p.place.commit).unwrap_or((p.place.commit.clone(), 0, 0, 0));
        match p.answer {
            Answer::Passed => here.1 += 1,
            Answer::Failed => {
                here.2 += 1;
                self.greens_after_fail = Some(0);
                if self.failed.as_ref().is_none_or(|f| f.1 != here.0) {
                    self.failed = Some((p.inputs.clone(), here.0.clone()));
                }
            }
            Answer::NotAnswered(_) => here.3 += 1,
        }
        match (here.1, here.2) {
            // Red and green on one commit: unsteady. Neither a pass nor a red stands on it.
            (1.., 1..) => {
                self.pass.take_if(|q| q.commit == here.0);
                self.red.take_if(|r| r.1 == here.0);
                self.confirmed_reds.remove(&here.0);
                self.greens_after_fail = Some(0);
            }
            // A previous pass on this head does not make an unanswered retry another pass.
            (1.., 0) if p.answer == Answer::Passed => {
                if self.failed.as_ref().is_some_and(|(fi, _)| fi.is_some() && *fi == p.inputs) {
                    self.greens_after_fail = Some(self.greens_after_fail.unwrap_or(0).saturating_add(1));
                } else {
                    self.greens_after_fail = None;
                }
                self.pass = Some(PassMark { commit: p.place.commit.clone(), tree: p.place.tree.clone(), inputs: p.inputs.clone(), ended_ms: p.ended_ms });
                self.red = None;
            }
            (0, reds) if reds > reruns => {
                self.red = self.failed.clone();
                self.confirmed_reds.insert(here.0.clone());
            }
            _ => {}
        }
        self.here = Some(here);
    }

    fn read_passed(&mut self, place: &Place, inputs: &Option<Digest>, ended_ms: u64, core_ms: u64) {
        self.skips = false;
        if core_ms > 0 {
            self.core_ms = core_ms;
        }
        let mut here = self.here.take().filter(|h| h.0 == place.commit).unwrap_or((place.commit.clone(), 0, 0, 0));
        here.1 += 1;
        match (here.1, here.2) {
            (1.., 1..) => {
                self.pass.take_if(|q| q.commit == here.0);
                self.red.take_if(|r| r.1 == here.0);
                self.confirmed_reds.remove(&here.0);
                self.greens_after_fail = Some(0);
            }
            (1.., 0) => {
                if self.failed.as_ref().is_some_and(|(fi, _)| fi.is_some() && *fi == *inputs) {
                    self.greens_after_fail = Some(self.greens_after_fail.unwrap_or(0).saturating_add(1));
                } else {
                    self.greens_after_fail = None;
                }
                self.pass = Some(PassMark { commit: place.commit.clone(), tree: place.tree.clone(), inputs: inputs.clone(), ended_ms });
                self.red = None;
            }
            _ => {}
        }
        self.here = Some(here);
    }
    /// Distinct commits on main where this test had a confirmed non-unsteady red.
    fn real_reds(&self) -> usize {
        self.confirmed_reds.len()
    }
    /// Its last word is a red that does not count yet, on whichever commit.
    fn half_red(&self, reruns: u32) -> bool {
        self.red.is_none() && self.here.as_ref().is_some_and(|h| h.1 == 0 && (1..=reruns).contains(&h.2))
    }
    /// Its last commit on main answered both red and green: unsteady, never carried.
    fn unsteady(&self) -> bool {
        self.here.as_ref().is_some_and(|h| h.1 > 0 && h.2 > 0)
    }
    /// Failed on this exact digest and has fewer than two consecutive greens since (`answered::History` stays red until 2).
    fn needs_second_green(&self, digest: &str) -> bool {
        self.failed.as_ref().is_some_and(|(fi, _)| fi.as_deref() == Some(digest)) && self.greens_after_fail.is_some_and(|g| g < 2)
    }
    /// Said both red and green on this commit.
    fn unsteady_at(&self, commit: &Oid) -> bool {
        self.here.as_ref().is_some_and(|h| &h.0 == commit && h.1 > 0 && h.2 > 0)
    }
    /// Asked often enough on this commit: another look there says nothing new.
    fn done_at(&self, commit: &Oid, reruns: u32) -> bool {
        self.here.as_ref().is_some_and(|h| &h.0 == commit && (h.1 + h.2 > 0 || h.3 > reruns))
    }
    /// Red on this commit and not yet asked again often enough to count. One that counts since an older head is that red still.
    fn in_doubt(&self, commit: &Oid, reruns: u32) -> bool {
        self.red.is_none() && self.here.as_ref().is_some_and(|h| &h.0 == commit && h.1 == 0 && (1..=reruns).contains(&h.2) && h.3 <= reruns)
    }
    /// Red on this commit, not yet asked again often enough to count or clear: a newer head may answer it instead.
    fn failed_once(&self, commit: &Oid, reruns: u32) -> bool {
        self.red.is_none() && self.here.as_ref().is_some_and(|h| &h.0 == commit && h.1 == 0 && (1..=reruns).contains(&h.2))
    }
}

impl State {
    fn answer_at(&mut self, at: usize, p: &Proof, reruns: u32) {
        if let Check::Test(t) = &p.check {
            let past = self.past.entry(t.clone()).or_default();
            if at >= past.at {
                past.at = at;
                past.read(p, reruns);
            } else if p.answer == Answer::Passed {
                past.confirmed_reds.remove(&p.place.commit);
            }
        }
    }

    fn answer_passed_at(&mut self, at: usize, test: &TestId, place: &Place, inputs: &Option<Digest>, ended_ms: u64, core_ms: u64) {
        let past = self.past.entry(test.clone()).or_default();
        if at >= past.at {
            past.at = at;
            past.read_passed(place, inputs, ended_ms, core_ms);
        } else {
            past.confirmed_reds.remove(&place.commit);
        }
    }

    fn push_early(&mut self, commit: &Oid, proofs: impl IntoIterator<Item = Proof>) {
        if !self.early.contains_key(commit) {
            if self.early_order.len() >= EARLY_MAX {
                if let Some(old) = self.early_order.pop_front() {
                    self.early.remove(&old);
                }
            }
            self.early_order.push_back(commit.clone());
        }
        self.early.entry(commit.clone()).or_default().extend(proofs);
    }

    fn read(&mut self, entries: &[Entry], reruns: u32) {
        self.clocks.read(entries);
        self.builds.read(entries);
        for e in entries {
            if e.seq <= self.read_to {
                continue;
            }
            self.read_to = e.seq;
            match &e.event {
                // Older logs name a landing again for each change that was in it already.
                Event::Landed(l) if self.landed_at.contains_key(&l.place.commit) => {}
                Event::Landed(l) => {
                    let at = self.landed.len();
                    self.landed_at.insert(l.place.commit.clone(), at);
                    if let Some(undone) = &l.undoes {
                        self.last_out = Some(at);
                        self.cure_branches.insert(crate::desk::branch_of(undone).to_owned());
                    } else if self.cure_branches.remove(crate::desk::branch_of(&l.change)) {
                        self.last_cure = Some(at);
                    }
                    self.landed.push((e.at_ms, LandedRef::from_entry(e).expect("Event::Landed")));
                    self.touch(at, &l.touched, l.undoes.is_some());
                    if let Some(here) = self.early.remove(&l.place.commit) {
                        if let Some(pos) = self.early_order.iter().position(|c| c == &l.place.commit) {
                            self.early_order.remove(pos);
                        }
                        for p in &here {
                            if !matches!(p.answer, Answer::NotAnswered(_)) {
                                self.answer_at(at, p, reruns);
                            }
                        }
                    }
                }
                Event::TakenOut { change, because, reds, .. } => {
                    if let Because::Test(test) = because {
                        self.caught.insert(test.clone());
                    }
                    let branch = crate::desk::branch_of(change).to_owned();
                    self.cure_branches.insert(branch.clone());
                    self.taken_outs.insert(branch.clone(), self.landed.len());
                    // A change that went out for a red is that red's cure: its part's "failed once" reds of a head
                    // that still holds it are not asked there again.
                    if !reds.is_empty() {
                        if let Some(g) = self.guilty_at(change) {
                            for t in reds {
                                self.held_guilty.entry(t.part().to_owned()).or_default().push(g.clone());
                            }
                        }
                    }
                }
                Event::Hunted { test, end, guilty, why, .. } => {
                    if let Some(change) = guilty {
                        self.cure_branches.insert(crate::desk::branch_of(change).to_owned());
                        // A hunt that held and said all there is names the change its part's "failed once"
                        // reds may be excused by once that change's own cure stands on main past their head.
                        let said_all = crate::take_out::has_said_all(*end, why.as_deref())
                            && !why.as_deref().is_some_and(|w| w.starts_with(crate::take_out::BORN_RED));
                        if said_all && self.clocks.red(test).is_some() {
                            if let Some(g) = self.guilty_at(change) {
                                self.held_guilty.entry(test.part().to_owned()).or_default().push(g);
                            }
                        }
                    }
                    if *end == crate::log::Ending::Cured && !self.landed.is_empty() {
                        self.last_cure = Some(self.landed.len() - 1);
                    }
                }
                Event::Stays { change, by, why, .. } if !crate::bad::is_withdrawal(by, why) => {
                    self.cure_branches.insert(crate::desk::branch_of(change).to_owned());
                }
                Event::ReadAfter { change: of, commits, fix: Some(commit), .. } => {
                    // A commit named as the fix of a change on main may be the cure of that change's reds.
                    for oid in std::iter::once(of).chain(commits.iter()) {
                        if let Some(&li) = self.landed_at.get(oid) {
                            let branch = crate::desk::branch_of(&self.landed[li].1.change).to_owned();
                            self.fixes.entry(branch).or_default().push(commit.clone());
                        }
                    }
                }
                Event::Listed { place, .. } => self.was_listed = Some(place.commit.clone()),
                Event::Answered(p) if matches!(p.check, Check::Test(_)) => {
                    if let Some(&at) = self.landed_at.get(&p.place.commit) {
                        self.answer_at(at, p, reruns);
                    } else {
                        // Not on main, or not yet. Until it is, it says nothing about main.
                        self.push_early(&p.place.commit, [p.clone()]);
                    }
                }
                // The door's type check on a tree stands for the marked tests of the parts it covered.
                // A later type check on the same tree that is red ends the note: the marked tests are due again.
                Event::Answered(p) if matches!(p.check, Check::Types(_)) => {
                    if p.answer == Answer::Passed {
                        if let Check::Types(parts) = &p.check {
                            self.doors.insert(p.place.tree.clone(), parts.clone());
                        }
                    } else if p.answer == Answer::Failed {
                        self.doors.remove(&p.place.tree);
                    }
                }
                Event::PassedBatch(b) => {
                    if let Some(&at) = self.landed_at.get(&b.place.commit) {
                        for item in &b.tests {
                            self.answer_passed_at(at, &item.test, &b.place, &item.inputs, b.ended_ms, item.core_ms.unwrap_or(b.core_ms));
                        }
                    } else {
                        self.push_early(&b.place.commit, b.proofs());
                    }
                }
                _ => {}
            }
        }
    }

    /// Notes which crates a landing changed. One that does not say its paths may have changed any.
    fn touch(&mut self, at: usize, touched: &Touched, out: bool) {
        for folder in touched.parts.iter().filter(|p| p.contains('/')) {
            let name = folder.rsplit('/').next().unwrap_or(folder);
            if !self.crates.contains_key(name) {
                self.crates.insert(name.into(), Crate { folder: folder.clone(), changed: Vec::new(), out: self.last_out_beside.clone() });
            }
        }
        if out && (touched.parts.is_empty() || touched.paths.is_empty() || touched.paths.iter().any(|p| !self.crates.values().any(|c| under(p, &c.folder)))) {
            self.last_out_beside.push(at);
        }
        let has_crate_manifest = touched.paths.iter().any(|p| self.crates.values().any(|c| p.strip_prefix(&c.folder) == Some("/Cargo.toml")));
        for c in self.crates.values_mut() {
            if touched.paths.is_empty()
                || touched.paths.iter().any(|p| !(has_crate_manifest && is_workspace_lock(p, &c.folder)) && changes(p, &c.folder))
            {
                c.changed.push(at);
            }
            if out && (touched.parts.is_empty() || touched.parts.contains(&c.folder)) {
                c.out.push(at);
            }
        }
    }

    /// Whether a pass may stand although what its test reads has changed ([Conf::whole_ms]).
    fn untouched(&self, test: &TestId, pass: &PassMark, conf: &Conf, now_ms: u64, head_at: usize) -> bool {
        let span = if self.caught.contains(test) { conf.whole_ms.min(conf.guard_ms) } else { conf.whole_ms };
        now_ms < pass.ended_ms.saturating_add(span) && span > 0
            // A pass further down main can match a digest, but cannot vouch for an earlier head sight unseen.
            && self.crates.get(test.part()).zip(self.landed_at.get(&pass.commit)).is_some_and(|(c, &at)| at <= head_at && newest_in(&c.changed, head_at).is_none_or(|l| l <= at))
    }

    /// Reads a new listing: which tests are due there, and since when.
    fn list(&mut self, head: &Landed, listing: Vec<Listed>, conf: &Conf, now_ms: u64) {
        let before = self.listed.replace(head.place.commit.clone());
        let new: Vec<&(u64, LandedRef)> = match &before {
            Some(b) => self.landed.iter().rev().take_while(|(_, l)| &l.place.commit != b).collect(),
            None => self.landed.iter().rev().take(1).collect(),
        };
        let landed_ms = new.last().map_or(now_ms, |(at, _)| *at);
        let mut chosen: HashMap<&TestId, usize> = HashMap::new();
        for (rank, t) in new.iter().flat_map(|(_, l)| l.chosen.iter().enumerate()) {
            chosen.entry(t).and_modify(|r| *r = rank.min(*r)).or_insert(rank);
        }
        let last_out = self.last_out;
        let was = std::mem::take(&mut self.due);
        self.kept.clear();
        // After a start there is no listing before, and nothing is new.
        let old = before.as_ref().map(|_| std::mem::take(&mut self.names));
        let brought = |t: &TestId| {
            let part = |p: &String| p == t.part() || p.rsplit('/').next() == Some(t.part());
            old.as_ref().is_some_and(|old| !old.contains(t)) && new.iter().any(|(_, l)| l.touched.parts.is_empty() || l.touched.parts.iter().any(part))
        };
        self.names = listing.iter().map(|l| l.test.clone()).collect();
        for l in listing {
            if let Some(p) = self.past.get_mut(&l.test) {
                // It reads again what it read when it passed, and not what it read when it failed: the red is over.
                let back = p.pass.as_ref().is_some_and(|q| q.inputs.is_some() && q.inputs == l.reads);
                p.red.take_if(|r| back && r.0.is_some() && r.0 != l.reads);
            }
            let past = self.past.get(&l.test);
            let pass = past.and_then(|p| p.pass.as_ref());
            let same = |i: &Option<Digest>| i.is_some() && *i == l.reads;
            // A red whose reads did not change is still that red, until a change has gone out: what it reads need not say all.
            // One that a listing without the test has ended stands on no list any more: it is asked again.
            if self.clocks.red_tests().contains(&l.test) && past.and_then(|p| p.red.as_ref()).is_some_and(|(i, at)| same(i) && last_out.is_none_or(|out| self.landed_at.get(at).is_some_and(|&red| red >= out))) {
                continue;
            }
            let mut by_clock = false;
            // The runner left it out: its crate was not touched (YOUNG: tree reader, capped at guard_ms).
            let young = l.reads.as_deref() == Some(UNTOUCHED_YOUNG);
            let untold = young || l.reads.as_deref() == Some(UNTOUCHED);
            // A red still open here needs a retry, even on a return to the inputs of an earlier pass.
            let retry = past.is_some_and(|p| p.red.is_some() || p.half_red(conf.reruns));
            // The door's type check passed on this very tree and covered this test's part: the marked test stands there.
            let door = l.door && !retry && self.doors.get(&head.place.tree).is_some_and(|parts| parts.is_none() || parts.contains(l.test.part()));
            let since_ms = match pass {
                Some(p) if !retry && (untold || p.tree == head.place.tree || same(&p.inputs)) => {
                    let keep = conf.keep(l.danger);
                    let span = if young || untold && self.caught.contains(&l.test) { keep.min(conf.whole_ms).min(conf.guard_ms) } else if untold { keep.min(conf.whole_ms) } else { keep };
                    let until = p.ended_ms.saturating_add(span);
                    if until > now_ms {
                        self.kept.insert(l.test, (until, l.danger, span));
                        continue;
                    }
                    by_clock = l.danger;
                    until
                }
                // After a restart the last pass is the only thing known: the age is counted from there.
                Some(p) if before.is_none() => p.ended_ms,
                _ => landed_ms,
            };
            if door {
                let keep = conf.keep(l.danger);
                let until = now_ms.saturating_add(keep);
                self.kept.insert(l.test, (until, l.danger, keep));
                continue;
            }
            let was = was.get(&l.test);
            let since_ms = was.map_or(since_ms, |d| d.since_ms.min(since_ms));
            let chosen = chosen.get(&l.test).copied().into_iter().chain(was.and_then(|d| d.chosen)).min();
            let born = was.is_some_and(|d| d.born) || brought(&l.test);
            self.due.insert(l.test, Due { since_ms, danger: l.danger, by_clock, chosen, reads: l.reads, born });
        }
    }

    /// The due tests of the listed head, best first: those that are red, or were at their last look; then those a landing just brought; then the late ones by age; then the guards whose
    /// hour is over; then those with a confirmed red record, the most red first; then the chosen
    /// ones, every change's first before any change's second (also breaking ties within the same
    /// red count); then the rest by risk times age for each unit of cost.
    fn order(&self, conf: &Conf, now_ms: u64) -> Vec<(TestId, u64)> {
        let mut rows = Vec::new();
        for (test, d) in &self.due {
            let past = self.past.get(test);
            let age = now_ms.saturating_sub(d.since_ms);
            if self.skips(test) || self.answered_further(test) {
                continue;
            }
            // A "failed once" red of the listed head is not asked there again where its part's guilty
            // change still holds it and that change's own cure stands on main past it.
            if self.listed.as_ref().is_some_and(|c| past.is_some_and(|p| p.failed_once(c, conf.reruns)) && self.cured_past(test, c)) {
                continue;
            }
            let asked = self.listed.as_ref().is_some_and(|c| past.is_some_and(|p| p.done_at(c, conf.reruns)));
            // One that said both here says nothing new here, however old the question is.
            let both = self.listed.as_ref().is_some_and(|c| past.is_some_and(|p| p.unsteady_at(c)));
            if both || (asked && !d.by_clock && age <= conf.longest_age_ms) {
                continue;
            }
            let cost = past.map_or(0, |p| p.core_ms);
            let cost = if cost == 0 { conf.guess_core_ms.max(1) } else { cost };
            let risk = if d.danger { conf.danger_weight.max(1) } else { 1 };
            let worth = age.max(1).saturating_mul(risk).saturating_mul(1000) / cost;
            let late = age > conf.longest_age_ms;
            let red = past.is_some_and(|p| p.red.is_some() || p.half_red(conf.reruns));
            let reds = past.map_or(0, Past::real_reds);
            rows.push((Reverse((red, d.born, late, if late { age } else { 0 }, d.by_clock, reds, d.chosen.map(Reverse), worth)), test, cost));
        }
        rows.sort_unstable();
        rows.into_iter().map(|(_, t, c)| (t.clone(), c)).collect()
    }
    /// Why a guarded danger (`guard_ms`) or late test (`longest_age_ms`) is already due at `now_ms`; None where none is.
    /// `out`: the tests that are out for a second look.
    fn guard_or_late_due(&self, conf: &Conf, now_ms: u64, listed_at: Option<usize>, out: &HashSet<TestId>) -> Option<&'static str> {
        if self.kept.values().any(|&(until, danger, _)| danger && until <= now_ms) {
            return Some("a danger test's kept green ran out");
        }
        if self.due.values().any(|d| d.danger && (d.by_clock || now_ms.saturating_sub(d.since_ms) >= conf.guard_ms)) {
            return Some("a danger test is due");
        }
        // Late, or not asked yet on the listed head, as after a round without an answer: the wait would leave it so. One
        // that skipped itself when last asked has no answer to wait for: the next round asks it.
        if self.order(conf, now_ms).iter().any(|(t, _)| !out.contains(t) && !self.past.get(t).is_some_and(|p| p.skips)) {
            return Some("a test has no answer on the last head");
        }
        if self.kept.values().any(|&(until, _, _)| until <= now_ms && now_ms.saturating_sub(until) > conf.longest_age_ms) {
            return Some("a kept green is too old");
        }
        if let Some(first_new) = listed_at.and_then(|l| self.landed.get(l + 1)) {
            if now_ms.saturating_sub(first_new.0) > conf.longest_age_ms {
                return Some("a landing waited too long");
            }
        }
        None
    }

    /// The tests whose own file a landing behind the listed head changed, and that nobody answered since: asked beside the
    /// pause, as the round that has them first in line may be `apart_ms` away. Each landing names its own once.
    fn own_tests(&mut self, at: usize) -> Vec<TestId> {
        let listed = self.listed.as_ref().and_then(|c| self.landed_at.get(c)).map_or(at, |l| *l);
        let from = self.own_asked.max(listed + 1);
        self.own_asked = self.own_asked.max(at + 1);
        let answered = |t: &TestId, n: usize| self.past.get(t).is_some_and(|p| p.at >= n);
        (from..=at)
            .flat_map(|n| {
                let l = &self.landed[n].1;
                l.chosen.iter().filter(move |t| !answered(t, n) && crate::choose::own_file_in(t, &l.touched.paths)).cloned()
            })
            .collect()
    }

    /// Earliest start time (ms) if this new head must wait out `conf.apart_ms`; `Err` with the reason to begin at once.
    /// `at`: the landing the round would begin on.
    fn pause_until(&self, conf: &Conf, now_ms: u64, hurry: bool, out: &HashSet<TestId>, at: usize) -> Result<u64, &'static str> {
        if conf.apart_ms == 0 {
            return Err("no pause is set");
        }
        if hurry {
            return Err(HURRIED);
        }
        // (c) Engine just started and no round of this program ended yet.
        let began = self.last_began_ms.ok_or("the first round of this program")?;
        let earliest = began.saturating_add(conf.apart_ms);
        // Before it began: the clock was set back, and the wait would be as much longer.
        if !(began..earliest).contains(&now_ms) {
            return Err(if now_ms < began { "the clock was set back" } else { "the pause is over" });
        }
        let listed_at = self.listed.as_ref().and_then(|c| self.landed_at.get(c).copied());
        // (a) Red is open, half red, or main moved by a take-out or a cure since the last listed head.
        let open = |red: fn(&Past, u32) -> bool| self.past.iter().any(|(t, p)| red(p, conf.reruns) && (self.names.contains(t) || listed_at.is_none_or(|l| p.at > l)));
        if !self.clocks.red_tests().is_empty() || open(|p, _| p.red.is_some()) {
            return Err("a test is red");
        }
        if open(Past::half_red) {
            return Err("a test failed once");
        }
        let since_listed = |n: Option<usize>| n.is_some_and(|n| listed_at.is_none_or(|l| n > l));
        if since_listed(self.last_out) {
            return Err("a change was taken out");
        }
        if since_listed(self.last_cure) {
            return Err("a cure landed");
        }
        if conf.apart_landings > 0 && listed_at.is_some_and(|l| at.saturating_sub(l) as u64 >= conf.apart_landings) {
            return Err("enough landings wait");
        }
        // (d) Guarded danger or late test is due (`guard_ms`, `longest_age_ms`).
        self.guard_or_late_due(conf, now_ms, listed_at, out).map_or(Ok(earliest), Err)
    }
}

impl<S: Shop> Standing<S> {
    pub fn new(conf: Conf, shop: S) -> Self {
        Self { conf, shop, rounds: AtomicU64::new(0), said: Mutex::default(), state: Mutex::default(), looks: Looks::default() }
    }

    fn held(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The tests the rounds' clocks still call red: a hunt or a kept finding hurries a round only while its own is among them.
    pub(crate) fn red_tests(&self) -> HashSet<TestId> {
        self.held().clocks.red_tests().clone()
    }

    /// One round on the newest head: list it if it is new, ask the best due tests, ask the reds again, write it all
    /// down, and wait for all of it. A round says in the log what it did, one that did nothing or failed too.
    pub fn round(&self, log: &dyn Log, time: &dyn Time) -> Result<Round, Fault> {
        self.beside(log, time, || self.tell(log, time, |_, _, _| {}, true, false))
    }

    /// Runs `work` with the hands that look at reds again beside it. With its end, what still waits or runs is called off.
    pub fn beside<R>(&self, log: &dyn Log, time: &dyn Time, work: impl FnOnce() -> R) -> R {
        *self.looks.held() = Out::default();
        self.looks.off.store(false, Ordering::SeqCst);
        std::thread::scope(|scope| {
            for _ in 0..CONFIRM_WORKERS {
                scope.spawn(|| self.look(log, time));
            }
            let _closes = Closes(&self.looks);
            work()
        })
    }

    /// One round of the standing runner, which calls it again and again inside [Self::beside]: it ends when its tests have
    /// their first answer and waits for no second look. `on_each` is told right after that, with the clocks from before the
    /// round, the head it ran on, and the proofs it got. With `hurry` true when an outside caller asked for a round now or
    /// a hunt is active.
    pub fn pass_with(&self, log: &dyn Log, time: &dyn Time, hurry: bool, on_each: impl FnOnce(&Clocks, &Landed, &[Proof])) -> Result<Round, Fault> {
        self.tell(log, time, on_each, false, hurry)
    }

    fn tell(&self, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof]), wait: bool, hurry: bool) -> Result<Round, Fault> {
        let n = self.rounds.fetch_add(1, Ordering::SeqCst) + 1;
        let went = self.go(n, log, time, on_each, wait, hurry);
        let did = match &went {
            Ok(r) => r.to_string(),
            Err(Fault(why)) => format!("{NO_ROUND}: {why}"),
        };
        let now_ms = time.now_ms();
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        // The same word again is written once in beat_ms, so that a quiet night does not fill the log.
        if said.1 != did || now_ms.saturating_sub(said.0) >= self.conf.beat_ms {
            log.append(now_ms, Event::Beat { part: PART.into(), round: n, did: did.clone(), ended: went.as_ref().ok().and_then(|r| r.ended), tally: went.as_ref().ok().and_then(|r| r.tally()) })?;
            *said = (now_ms, did);
        }
        drop(said);
        went
    }

    fn ask(&self, test: &TestId, place: &Place) -> Ask {
        Ask { check: Check::Test(test.clone()), place: place.clone(), why: For::Behind, change: None, wall_ms: self.conf.wall_ms }
    }

    /// One pair of hands: takes the looks as they come, until [Looks::close].
    fn look(&self, log: &dyn Log, time: &dyn Time) {
        loop {
            let look = {
                let mut out = self.looks.held();
                loop {
                    if out.closed {
                        return;
                    }
                    if let Some(look) = out.pending.pop_front() {
                        break look;
                    }
                    out = self.looks.changed.wait(out).unwrap_or_else(PoisonError::into_inner);
                }
            };
            let asks: Vec<Ask> = look.tests.iter().map(|t| self.ask(t, &look.place)).collect();
            let mut back = Back(&self.looks, look.tests);
            let not_on: BTreeSet<String> = [look.not_on].into_iter().filter(|r| !r.is_empty()).collect();
            let mut got = self.shop.run_until(&asks, &not_on, &self.looks.off);
            got.retain(|p| p.place == look.place && asks.iter().any(|a| a.check == p.check));
            if got.is_empty() || self.looks.off.load(Ordering::SeqCst) {
                continue;
            }
            let wrote = log.append_all(time.now_ms(), got.iter().cloned().map(Event::Answered).collect());
            match wrote {
                Ok(_) => {
                    let reds: Vec<(TestId, String)> = if look.first && self.conf.reruns > 0 {
                        got.iter().filter(|p| p.answer == Answer::Failed).filter_map(|p| match &p.check {
                            Check::Test(t) => Some((t.clone(), p.runner.clone())),
                            _ => None,
                        }).collect()
                    } else {
                        Vec::new()
                    };
                    back.1.retain(|t| reds.iter().all(|(red, _)| red != t));
                    let mut out = self.looks.held();
                    out.back.extend(got);
                    drop(out);
                    self.looks.again(&look.place, reds);
                }
                // A log that takes nothing: what runs beside is called off.
                Err(why) => {
                    self.looks.held().fault = Some(why);
                    self.looks.close();
                }
            }
        }
    }

    /// Does one long step and says meanwhile that it is still at it.
    fn at<R>(&self, round: u64, log: &dyn Log, time: &dyn Time, step: impl Fn() -> String + Sync, work: impl FnOnce() -> R) -> R {
        Busy { part: PART, round, log, time, beat_ms: self.conf.beat_ms, longest_ms: self.conf.longest_age_ms }.at(step, work)
    }

    fn go(&self, n: u64, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof]), wait: bool, hurry: bool) -> Result<Round, Fault> {
        let conf = &self.conf;
        let mut s = self.held();
        s.catch_up(log, conf.reruns)?;
        // Red often enough on one commit and never green since: red here it is that red still, and nobody asks it a second time.
        let counts: HashSet<TestId> = s.past.iter().filter(|(_, p)| p.red.is_some()).map(|(t, _)| t.clone()).collect();
        // One that has not built as it stands is no place to run a test.
        let Some(at) = s.landed.iter().rposition(|(_, l)| s.builds.good(&l.place.commit)) else { return Ok(Round::default()) };
        // Newer heads are being built, as after a restart: going back to an older one than was listed last answers nothing.
        if s.was_listed.as_ref().is_some_and(|c| s.landed_at.get(c).is_some_and(|&last| last > at)) {
            return Ok(Round::default());
        }
        let head = (*s.landed[at].1).clone();
        let place = &head.place;
        let answered = |p: &Proof| !matches!(p.answer, Answer::NotAnswered(_)) || p.answer.is_skipped();
        let test_of = |check: &Check| if let Check::Test(t) = check { Some(t.clone()) } else { None };
        let began = time.now_ms();
        let new_head = s.listed.as_ref() != Some(&head.place.commit);
        let newest = at + 1 == s.landed.len();
        let pause = new_head.then(|| s.pause_until(conf, began, hurry, &self.looks.held().tests, at));
        let (waiting_until, why_now) = (pause.and_then(Result::ok), pause.and_then(Result::err));
        if waiting_until.is_some() {
            if let Some(fault) = self.looks.held().fault.take() {
                return Err(fault);
            }
            self.looks.ask(place, s.own_tests(at));
            return Ok(Round { head: Some(head), waiting_until, ..Round::default() });
        }
        let until = began.saturating_add(conf.round_ms);
        let mut part_proofs: Vec<Proof> = Vec::new();
        let mut answered_in_parts: HashSet<TestId> = HashSet::new();
        let mut used_parts = false;
        let mut held_in_parts: Vec<Proof> = Vec::new();
        let asked_here = || s.past.values().any(|p| p.pass.as_ref().is_some_and(|q| q.commit == head.place.commit));
        if s.listed.is_none() && s.was_listed.as_ref() == Some(&head.place.commit) && asked_here() {
            let listing = s.clocks.listed().map(|t| Listed { test: t.clone(), reads: s.clocks.reads(t).cloned().flatten(), danger: s.clocks.guards(t), door: false }).collect();
            s.list(&head, listing, conf, began);
        }
        if s.listed.as_ref() != Some(&head.place.commit) {
            let carried = s.carried(at, conf, began, &self.looks.held().tests);
            struct PartState {
                proofs: Vec<Proof>,
                seen: HashSet<TestId>,
                held: Vec<Proof>,
                fault: Option<Fault>,
                seen_here: HashMap<TestId, (u32, u32)>,
            }
            let part_done = Mutex::new(PartState { proofs: Vec::new(), seen: HashSet::new(), held: Vec::new(), fault: None, seen_here: HashMap::new() });
            let part_so_far = || {
                let st = part_done.lock().unwrap_or_else(PoisonError::into_inner);
                format!("listing and asking {} in parts, {} answered so far", head.place.commit, st.proofs.len())
            };
            let said_parts = |some: Vec<Proof>| {
                let mut again = Vec::new();
                // One that is out for a second look: an answer on this head would take the word from that look. It is held until the look is back.
                let looked_at = self.looks.held().tests.clone();
                let (keep, faulted) = {
                    let mut st = part_done.lock().unwrap_or_else(PoisonError::into_inner);
                    let mut fresh = Vec::new();
                    for p in some {
                        if !answered(&p) {
                            continue;
                        }
                        if let Some(t) = test_of(&p.check) {
                            if looked_at.contains(&t) {
                                if st.held.iter().all(|h| h.check != p.check) {
                                    st.held.push(p);
                                }
                                continue;
                            }
                            if !st.seen.insert(t) {
                                continue;
                            }
                        }
                        fresh.push(p);
                    }
                    if st.fault.is_none() && !fresh.is_empty() {
                        st.fault = log.append_all(time.now_ms(), fresh.iter().cloned().map(Event::Answered).collect()).err();
                        if st.fault.is_none() && conf.reruns > 0 && time.now_ms() < until {
                            for p in &fresh {
                                if p.place.commit != place.commit {
                                    continue;
                                }
                                let Some(test) = test_of(&p.check) else { continue };
                                let entry = st.seen_here.entry(test.clone()).or_insert((0, 0));
                                match p.answer {
                                    Answer::Passed => entry.0 += 1,
                                    Answer::Failed => entry.1 += 1,
                                    Answer::NotAnswered(_) => {}
                                }
                                if p.answer == Answer::Failed && !counts.contains(&test) && entry.0 == 0 && (1..=conf.reruns).contains(&entry.1) {
                                    again.push((test, p.runner.clone()));
                                }
                            }
                        }
                        st.proofs.extend(fresh);
                    }
                    (st.fault.is_none(), st.fault.is_some())
                };
                if faulted {
                    self.looks.close();
                }
                self.looks.push(place, again);
                keep
            };
            let ran = self.at(n, log, time, part_so_far, || self.shop.round_parts(&head.place, conf.wall_ms, conf.round_ms, &carried, &said_parts));
            let PartState { proofs: p_proofs, seen: p_seen, held: p_held, fault: p_fault, .. } = part_done.into_inner().unwrap_or_else(PoisonError::into_inner);
            p_fault.map_or(Ok(()), Err)?;
            part_proofs = p_proofs;
            answered_in_parts = p_seen;
            held_in_parts = p_held;
            match ran {
                None => {}
                Some(Err(Fault(why))) => {
                    log.append(
                        time.now_ms(),
                        Event::Beat {
                            part: PART.into(),
                            round: n,
                            did: format!("{INCOMPLETE}{} ({why}); falling back to list then ask", head.place.commit),
                            ended: None,
                            tally: None,
                        },
                    )?;
                }
                Some(Ok(raw_listing)) => {
                    let mut seen_listed: HashSet<TestId> = HashSet::with_capacity(raw_listing.len());
                    let listing: Vec<Listed> = raw_listing.into_iter().filter(|l| seen_listed.insert(l.test.clone())).collect();
                    let log_reads = |r: &Option<Digest>| if r.as_deref() == Some(UNTOUCHED_YOUNG) { Some(UNTOUCHED.into()) } else { r.clone() };
                    let reads: Vec<_> = listing
                        .iter()
                        .filter_map(|l| {
                            let r = log_reads(&l.reads);
                            (s.clocks.reads(&l.test) != Some(&r)).then(|| (l.test.clone(), r))
                        })
                        .collect();
                    let guards = listing.iter().filter(|l| s.clocks.guards(&l.test) != l.danger).map(|l| (l.test.clone(), l.danger)).collect();
                    let here: HashSet<&TestId> = listing.iter().map(|l| &l.test).collect();
                    let mut gone: Vec<TestId> = s.clocks.listed().filter(|t| !here.contains(*t)).cloned().collect();
                    gone.sort();
                    log.append(time.now_ms(), Event::Listed { place: head.place.clone(), reads, guards, gone })?;
                    // By the clock its parts were sent with: they left out what held then, and what ran out since runs with the next round.
                    s.list(&head, listing, conf, began);
                    used_parts = true;
                }
            }
        }
        if s.listed.as_ref() != Some(&head.place.commit) {
            let listing = self.at(n, log, time, || format!("building and listing {}", head.place.commit), || Shop::list(&self.shop, &head.place))?;
            let new = |l: &&Listed| s.clocks.reads(&l.test) != Some(&l.reads);
            let reads: Vec<_> = listing.iter().filter(new).map(|l| (l.test.clone(), l.reads.clone())).collect();
            let guards = listing.iter().filter(|l| s.clocks.guards(&l.test) != l.danger).map(|l| (l.test.clone(), l.danger)).collect();
            let here: HashSet<&TestId> = listing.iter().map(|l| &l.test).collect();
            let mut gone: Vec<TestId> = s.clocks.listed().filter(|t| !here.contains(*t)).cloned().collect();
            gone.sort();
            log.append(time.now_ms(), Event::Listed { place: head.place.clone(), reads, guards, gone })?;
            // The clocks stay as they were before what the parts answered: who hears of this round tells its new reds by them.
            if answered_in_parts.is_empty() {
                s.catch_up(log, conf.reruns)?;
            }
            s.list(&head, listing, conf, time.now_ms());
        }
        // Parts that came to no listing took none of the time of the old way.
        let until = if used_parts { until } else { time.now_ms().saturating_add(conf.round_ms) };
        s.expire(if used_parts { began } else { time.now_ms() });
        let kept_from_prior: HashSet<TestId> = s.kept.keys().cloned().collect();
        s.doubt(conf.reruns, time.now_ms());
        let mut room = u64::from(conf.cores).saturating_mul(conf.round_ms);
        let mut asks = Vec::new();
        // One that is out for a second look is asked again when it is back: an answer on a newer head would make that look say
        // nothing, and a red that outlasts a round would never count.
        let out = self.looks.held().tests.clone();
        // A look that came back has its word in the log, so what a part said of that test comes after it and counts, and nobody asks it
        // a second time. One that is still out: the round ends without it, and it is asked with the next.
        let held: HashSet<TestId> = held_in_parts.iter().filter_map(|p| test_of(&p.check)).collect();
        held_in_parts.retain(|p| test_of(&p.check).is_some_and(|t| !out.contains(&t) && answered_in_parts.insert(t)));
        if !held_in_parts.is_empty() {
            log.append_all(time.now_ms(), held_in_parts.iter().cloned().map(Event::Answered).collect())?;
            if conf.reruns > 0 {
                let reds = held_in_parts.iter().filter(|p| p.answer == Answer::Failed && p.place == *place);
                self.looks.push(place, reds.filter_map(|p| Some((test_of(&p.check).filter(|t| !counts.contains(t))?, p.runner.clone()))));
            }
            part_proofs.append(&mut held_in_parts);
        }
        // Of a round in parts: what no part answered and was asked beside before, and is out for it still.
        let mut still_out = Vec::new();
        for (test, cost) in s.order(conf, time.now_ms()) {
            if room == 0 {
                break;
            }
            if out.contains(&test) || answered_in_parts.contains(&test) {
                if used_parts && !answered_in_parts.contains(&test) && !held.contains(&test) && s.missed.contains_key(&test) {
                    still_out.push(test);
                }
                continue;
            }
            room = room.saturating_sub(cost);
            asks.push(self.ask(&test, place));
        }
        // Each answer is written down as it comes, so that a restart loses only what was running. Where the box gives less
        // than was counted on, the round ends all the same and the rest is asked on the newest head then.
        // While a multi-test round runs, any streamed red still in doubt is looked at again on another box beside it, so a real
        // red is confirmed and reported before the remaining tests finish, while a flake passes and stops nothing.
        let concurrent_confirm = asks.len() > 1 && conf.reruns > 0;
        let seen_here: HashMap<TestId, (u32, u32)> = if concurrent_confirm {
            asks.iter()
                .filter_map(|a| {
                    let Check::Test(t) = &a.check else { return None };
                    let counts = s.past.get(t).and_then(|p| p.here.as_ref()).filter(|h| h.0 == place.commit).map_or((0, 0), |h| (h.1, h.2));
                    Some((t.clone(), counts))
                })
                .collect()
        } else {
            HashMap::new()
        };
        struct EachState {
            proofs: Vec<Proof>,
            fault: Option<Fault>,
            wrote: usize,
            seen_here: HashMap<TestId, (u32, u32)>,
        }
        let done = Mutex::new(EachState { proofs: Vec::new(), fault: None, wrote: 0, seen_here });
        // Where the parts gave the listing, what they left unanswered holds no round: it is asked beside, on this head.
        let asked_beside = used_parts && time.now_ms() < until;
        if asked_beside {
            self.looks.ask(place, asks.iter().filter_map(|a| test_of(&a.check)));
        }
        if !asks.is_empty() && !used_parts {
            let so_far = || {
                let done = done.lock().unwrap_or_else(PoisonError::into_inner);
                format!("asking {} tests on {}, {} answered so far", asks.len(), place.commit, done.proofs.iter().filter(|p| answered(p)).count())
            };
            // A program that says what a test reads only in its listing: the pass was on that listing's own commit, so it read
            // that. Without it no pass of such a project outlives its commit, and every landing asks all its tests again.
            let read_here = |t: &TestId| s.due.get(t).and_then(|d| d.reads.clone()).filter(|r| r != UNTOUCHED && r != UNTOUCHED_YOUNG);
            self.at(n, log, time, so_far, || {
                let said = |mut some: Vec<Proof>| {
                    for p in some.iter_mut().filter(|p| p.answer == Answer::Passed && p.inputs.is_none() && p.place.commit == place.commit) {
                        p.inputs = test_of(&p.check).and_then(|t| read_here(&t));
                    }
                    let mut again = Vec::new();
                    let (keep, faulted) = {
                        let mut st = done.lock().unwrap_or_else(PoisonError::into_inner);
                        st.proofs.extend(some);
                        // One without an answer is written only beside one that has: a round nobody answered is one line, not one a test.
                        if st.fault.is_none() && st.proofs.iter().any(answered) {
                            let wrote = st.wrote;
                            let new = log.append_all(time.now_ms(), st.proofs[wrote..].iter().cloned().map(Event::Answered).collect());
                            st.wrote = st.proofs.len();
                            st.fault = new.err();
                            if st.fault.is_none() && concurrent_confirm && time.now_ms() < until {
                                let newly_written: Vec<(TestId, Answer, String)> = st.proofs[wrote..]
                                    .iter()
                                    .filter(|p| p.place.commit == place.commit)
                                    .filter_map(|p| match &p.check {
                                        Check::Test(t) => Some((t.clone(), p.answer.clone(), p.runner.clone())),
                                        _ => None,
                                    })
                                    .collect();
                                for (test, ans, runner) in newly_written {
                                    let entry = st.seen_here.entry(test.clone()).or_insert((0, 0));
                                    match ans {
                                        Answer::Passed => entry.0 += 1,
                                        Answer::Failed => entry.1 += 1,
                                        Answer::NotAnswered(_) => {}
                                    }
                                    if ans == Answer::Failed && !counts.contains(&test) && entry.0 == 0 && (1..=conf.reruns).contains(&entry.1) {
                                        again.push((test, runner));
                                    }
                                }
                            }
                        }
                        (st.fault.is_none() && time.now_ms() < until, st.fault.is_some())
                    };
                    if faulted {
                        self.looks.close();
                    }
                    self.looks.push(place, again);
                    keep
                };
                self.shop.each(&asks, &said);
            });
        }
        let EachState { proofs: each_proofs, fault, wrote, .. } = done.into_inner().unwrap_or_else(PoisonError::into_inner);
        fault.map_or(Ok(()), Err)?;
        let mut proofs = part_proofs;
        let part_wrote = proofs.len();
        proofs.extend(each_proofs);
        let total_wrote = part_wrote + wrote;
        // NO VERDICT is a red, not a silence: a round that answered none of what it asked says so with the number of
        // tests without an answer, whether or not some of its answers reached the log before the run was cut.
        let answered_n = proofs.iter().filter(|p| answered(p)).count();
        let no_verdict = proofs.len() >= SILENT_FROM && answered_n == 0;
        if !no_verdict {
            log.append_all(time.now_ms(), proofs.iter().skip(total_wrote).cloned().map(Event::Answered).collect())?;
        } else if let Some(Proof { answer: Answer::NotAnswered(why), .. }) = proofs.first() {
            return Ok(Round { ended: Some(Ended { asked: asks.len(), answered: 0 }), silent: Some((proofs.len(), why.clone())), due: s.due.len(), head: Some(head), ..Round::default() });
        }
        let asked_n = answered_in_parts.len() + asks.len();
        let ended = (asked_n > 0).then(|| Ended { asked: asked_n, answered: proofs.iter().filter(|p| answered(p)).count() });
        let heard: HashSet<TestId> = proofs.iter().filter(|p| answered(p)).filter_map(|p| test_of(&p.check)).collect();
        let no_answer: Vec<TestId> = asks.iter().filter_map(|a| test_of(&a.check)).filter(|t| !heard.contains(t)).collect();
        for t in &heard {
            s.missed.remove(t);
        }
        // Only a job that ran has last words: a test the round had no time for has none, and counts for nothing here.
        let said_nothing: BTreeMap<TestId, &Proof> = proofs.iter().filter_map(|p| Some((test_of(&p.check).filter(|t| !heard.contains(t))?, p))).collect();
        // What the parts left over and nothing beside has answered since counts like a job that said nothing of it.
        for p in self.looks.held().back.iter().filter(|p| answered(p)) {
            if let Some(t) = test_of(&p.check) {
                s.missed.remove(&t);
            }
        }
        let left: Vec<Proof> = match proofs.first() {
            Some(part) if asked_beside => asks.iter().filter_map(|a| test_of(&a.check)).chain(still_out).filter(|t| !heard.contains(t)).map(|t| Proof {
                check: Check::Test(t),
                answer: Answer::NotAnswered("no part of the tests answered it; it is asked beside the rounds".into()),
                core_ms: 0,
                ..part.clone()
            }).collect(),
            _ => Vec::new(),
        };
        let said_nothing: BTreeMap<TestId, &Proof> = said_nothing.into_iter().chain(left.iter().filter_map(|p| Some((test_of(&p.check)?, p)))).collect();
        let mut again = Vec::new();
        for (test, proof) in said_nothing {
            let rounds = s.missed.entry(test.clone()).or_default();
            *rounds += 1;
            if *rounds == 2 {
                again.push((test, proof));
            }
        }
        let twice = again.first().map(|(_, p)| words::no_answer_of(again.iter().map(|(t, _)| t), again.len(), p));
        on_each(&s.clocks, &head, &proofs);
        // The reds once more, on the side. Who does not wait gets their answers in a later round.
        let until = time.now_ms().saturating_add(conf.round_ms);
        loop {
            s.catch_up(log, conf.reruns)?;
            self.looks.push(place, s.doubts(&place.commit, conf.reruns).into_iter().map(|t| (t, String::new())));
            if wait {
                self.at(n, log, time, || "asking reds once more".into(), || self.looks.idle());
            }
            let (back, fault) = {
                let mut out = self.looks.held();
                (std::mem::take(&mut out.back), out.fault.take())
            };
            fault.map_or(Ok(()), Err)?;
            let more = wait && !back.is_empty() && time.now_ms() < until;
            proofs.extend(back);
            if !more {
                break;
            }
        }
        s.catch_up(log, conf.reruns)?;
        s.settle(&head, &proofs, conf);
        let now_ms = time.now_ms();
        let ran_here: HashSet<&TestId> = proofs
            .iter()
            .filter(|p| answered(p))
            .filter_map(|p| match &p.check {
                Check::Test(t) => Some(t),
                _ => None,
            })
            .collect();
        let carried = kept_from_prior.iter().filter(|t| !ran_here.contains(*t)).count();
        let unread = s.clocks.listed().filter(|t| s.clocks.reads(t).is_some_and(|r| r.as_deref() == Some(UNTOUCHED))).filter(|t| s.past.get(*t).and_then(|p| p.pass.as_ref()).is_none_or(|q| q.commit != place.commit)).count();
        let late = s.open(&place.commit).map(|(t, d)| Late { test: t.clone(), age_ms: now_ms.saturating_sub(d.since_ms) }).filter(|l| l.age_ms > conf.longest_age_ms).collect();
        if new_head {
            s.last_began_ms = Some(began);
        }
        Ok(Round { proofs, reds: s.reds(), late, carried, unread, due: s.open(&place.commit).count(), skipped: s.due.keys().filter(|t| s.skips(t)).count(), unbuilt: s.landed.len() - 1 - at, head: Some(head), ended, silent: None, no_answer, twice, waiting_until: None, listed_new: new_head && newest, why_now })
    }
}

impl State {
    fn catch_up(&mut self, log: &dyn Log, reruns: u32) -> Result<(), Fault> {
        loop {
            let rows = log.after(self.read_to, PAGE)?;
            if rows.is_empty() {
                return Ok(());
            }
            self.read(&rows, reruns);
        }
    }

    /// Passes that still hold on `now_ms` and need not be re-run when a part lists the same digest.
    /// Uses the same rules as [`Self::list`] plus strict guards so reds, half-reds, unsteady tests,
    /// tests without a digest, guards past `guard_ms`, passes before a take-out of their part, skipping tests, and
    /// tests still awaiting a second green after a failure on the same digest are never carried.
    fn carried(&self, head_at: usize, conf: &Conf, now_ms: u64, out: &HashSet<TestId>) -> Carried {
        let has_listing = self.was_listed.is_some();
        let mut tests = BTreeMap::new();
        for (test, past) in &self.past {
            if has_listing && self.clocks.reads(test).is_none() {
                continue;
            }
            if out.contains(test) || past.red.is_some() || past.half_red(conf.reruns) || past.unsteady() || past.skips {
                continue;
            }
            let Some(pass) = &past.pass else { continue };
            let Some(digest) = pass.inputs.as_deref().filter(|d| !d.is_empty()) else { continue };
            if past.needs_second_green(digest) {
                continue;
            }
            // Without [Conf::whole_ms] a take-out ends every pass before it.
            let taken = if conf.whole_ms > 0 { newest_in(self.crates.get(test.part()).map_or(&self.last_out_beside, |c| &c.out), head_at) } else { self.last_out };
            if let Some(out_at) = taken {
                if !self.landed_at.get(&pass.commit).is_some_and(|&at| at >= out_at) {
                    continue;
                }
            }
            let danger = self.clocks.guards(test)
                || self.kept.get(test).is_some_and(|k| k.1)
                || self.due.get(test).is_some_and(|d| d.danger);
            if pass.ended_ms.saturating_add(conf.keep(danger)) <= now_ms {
                continue;
            }
            let sent = match self.untouched(test, pass, conf, now_ms, head_at) {
                // One that reads the tree and took a change out is asked at every head: 13 of 13 second catches from afar were such.
                true if now_ms < pass.ended_ms.saturating_add(conf.guard_ms) && !self.caught.contains(test) => UNTOUCHED_YOUNG,
                true => UNTOUCHED,
                false => digest,
            };
            tests.insert(test.clone(), sent.to_owned());
        }
        let mut complete_programs = BTreeMap::new();
        let mut complete_crates = BTreeMap::new();
        if has_listing && !tests.is_empty() {
            let mut by_prog: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();
            let mut by_crate: BTreeMap<String, (usize, usize)> = BTreeMap::new();
            for t in self.clocks.listed() {
                let hit = usize::from(tests.contains_key(t));
                let p = by_prog.entry((t.part().to_owned(), t.program()[1].clone())).or_default();
                p.0 += 1;
                p.1 += hit;
                let c = by_crate.entry(t.part().to_owned()).or_default();
                c.0 += 1;
                c.1 += hit;
            }
            for (prog, (total, hit)) in by_prog {
                if total > 0 && hit == total {
                    complete_programs.insert(prog, total);
                }
            }
            for (part, (total, hit)) in by_crate {
                if total > 0 && hit == total {
                    complete_crates.insert(part, total);
                }
            }
        }
        Carried { tests, complete_programs, complete_crates }
    }

    /// Passes whose time is over are due again; with the first of them go those whose time ends soon, so that one asking
    /// serves them all.
    fn expire(&mut self, now_ms: u64) {
        for guards in [true, false] {
            let Some(min_span) = self.kept.values().filter(|&&(until, danger, _)| danger == guards && until <= now_ms).map(|&(_, _, s)| s).min() else {
                continue;
            };
            let soon = now_ms.saturating_add(min_span / 10);
            let over: Vec<(TestId, u64)> = self.kept.iter().filter(|(_, k)| k.1 == guards && k.0 <= soon).map(|(t, k)| (t.clone(), k.0)).collect();
            for (test, until) in over {
                self.kept.remove(&test);
                self.due.insert(test, Due { since_ms: until.min(now_ms), danger: guards, by_clock: guards, chosen: None, reads: None, born: false });
            }
        }
    }

    /// A red seen once by another part, on a test that was not due here, is due now.
    fn doubt(&mut self, reruns: u32, now_ms: u64) {
        for (t, _) in self.past.iter().filter(|(t, p)| p.half_red(reruns) && self.names.contains(*t)) {
            self.due.entry(t.clone()).or_insert(Due { since_ms: now_ms, danger: false, by_clock: false, chosen: Some(0), reads: None, born: false });
        }
    }

    fn doubts(&self, commit: &Oid, reruns: u32) -> Vec<TestId> {
        self.due
            .keys()
            .filter(|t| self.past.get(*t).is_some_and(|p| p.in_doubt(commit, reruns)) && !self.cured_past(t, commit))
            .cloned()
            .collect()
    }

    /// It skipped itself, and nothing has landed in its part (or chosen it) since. A landing that does not say its parts may be in any.
    fn skips(&self, test: &TestId) -> bool {
        let Some(past) = self.past.get(test).filter(|p| p.skips) else { return false };
        let part = test.part();
        let is = |p: &String| p == part || p.rsplit('/').next() == Some(part);
        self.landed[past.at + 1..]
            .iter()
            .all(|(_, l)| !l.chosen.contains(test) && !l.touched.parts.is_empty() && !l.touched.parts.iter().any(is))
    }

    /// It answered further down main than the listed head: what that head says of it changes nothing, so it is not asked there.
    /// It stays due: this head has no answer of it, and what a cure down main mended may be red here.
    fn answered_further(&self, test: &TestId) -> bool {
        let Some(&at) = self.listed.as_ref().and_then(|c| self.landed_at.get(c)) else { return false };
        self.past.get(test).is_some_and(|p| p.at > at)
    }

    /// Whether `test`'s "failed once" red on `commit` waits for the next head: a hunt of its part found a change guilty (or it went out for its red), this head still holds that change, and the change's own cure — it went out, its branch landed again, or a commit named as its fix — stands on main past it.
    fn cured_past(&self, test: &TestId, commit: &Oid) -> bool {
        let Some(&at) = self.landed_at.get(commit) else { return false };
        self.held_guilty.get(test.part()).is_some_and(|xs| xs.iter().any(|x| self.guilty_cured(x, at)))
    }

    /// The landing of `change` as a [Guilty]: its own landing's index in `landed`, by exact change first
    /// and then by branch.
    fn guilty_at(&self, change: &ChangeId) -> Option<Guilty> {
        let branch = crate::desk::branch_of(change);
        let at = self
            .landed
            .iter()
            .rposition(|(_, l)| l.change == *change)
            .or_else(|| self.landed.iter().rposition(|(_, l)| l.undoes.is_none() && crate::desk::branch_of(&l.change) == branch))?;
        Some(Guilty { branch: branch.to_owned(), at })
    }

    /// Whether the head at landing index `at` still holds [Guilty] `x` — its landing is in the head's past
    /// and no take-out of its branch or later landing of its branch came between — and `x`'s own cure
    /// stands on main past it.
    fn guilty_cured(&self, x: &Guilty, at: usize) -> bool {
        if x.at > at || (x.at < at && self.landed[x.at + 1..=at].iter().any(|(_, l)| touches_branch(l, &x.branch))) {
            return false;
        }
        self.landed[at + 1..].iter().any(|(_, l)| touches_branch(l, &x.branch))
            || self.taken_outs.get(&x.branch).is_some_and(|&pos| pos > at)
            || self.fixes.get(&x.branch).is_some_and(|fixes| fixes.iter().any(|f| self.landed_at.get(f).is_some_and(|&i| i > at)))
    }

    /// The due tests that have not answered on this head.
    fn open<'a>(&'a self, commit: &'a Oid) -> impl Iterator<Item = (&'a TestId, &'a Due)> {
        self.due.iter().filter(move |(t, _)| !self.skips(t) && !self.past.get(*t).is_some_and(|p| p.unsteady_at(commit)))
    }

    /// Takes the answered tests off the due list: a pass on this head, or a red that counts.
    fn settle(&mut self, head: &Landed, proofs: &[Proof], conf: &Conf) {
        for p in proofs {
            let Check::Test(t) = &p.check else { continue };
            let Some(past) = self.past.get(t) else { continue };
            if p.place.commit != head.place.commit { continue; }
            if p.answer == Answer::Passed && past.pass.as_ref().is_some_and(|q| q.commit == head.place.commit) {
                let danger = self.due.remove(t).is_some_and(|d| d.danger);
                let span = conf.keep(danger);
                self.kept.insert(t.clone(), (p.ended_ms.saturating_add(span), danger, span));
            } else if past.red.as_ref().is_some_and(|r| r.1 == head.place.commit) {
                self.due.remove(t);
            } else if let Some(d) = self.due.get_mut(t) {
                // An old pass on this head would otherwise suppress the clock's retry in order().
                // After the usual retry budget it stays due, without asking on every round.
                d.by_clock &= matches!(p.answer, Answer::NotAnswered(_)) && self.missed.get(t).is_some_and(|&n| n <= conf.reruns);
            }
        }
    }

    /// Every red that counts and is not green again, with what landed after the last pass up to it.
    fn reds(&self) -> Vec<Red> {
        let open = self.past.iter().filter(|(t, p)| p.red.is_some() && self.names.contains(*t));
        let mut reds: Vec<Red> = open.filter_map(|(t, _)| self.clocks.red(t)).collect();
        reds.sort_by(|a, b| a.test.cmp(&b.test));
        reds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Touched};
    use crate::log::{PassedBatch, PassedTest};

    /// danger: revert: a listing without a red test ends its red, and the test that came back unchanged was asked by nobody: main read green
    #[test]
    fn a_red_test_that_left_and_came_back_unchanged_is_asked_again() {
        let conf: Conf = serde_json::from_value(serde_json::json!({
            "cores": 2, "round_ms": 100, "longest_age_ms": 500, "keep_ms": 1000, "guard_ms": 1000, "reruns": 1, "wall_ms": 100,
            "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 10
        }))
        .unwrap();
        let (t, mut s) = (test_id(1), State::default());
        let reads: Option<Digest> = Some("same".into());
        let failed = |seq| Entry::new(seq, seq, Event::Answered(Proof { check: Check::Test(t.clone()), place: place(1), answer: Answer::Failed, inputs: reads.clone(), runner: "b".into(), job: format!("j{seq}"), started_ms: seq, ended_ms: seq, core_ms: 1, tests_ms: 0 }));
        let listed = |seq, n, tests: Vec<TestId>, gone| Entry::new(seq, seq, Event::Listed { place: place(n), reads: tests.into_iter().map(|t| (t, reads.clone())).collect(), guards: vec![], gone });
        let named = || vec![Listed { test: t.clone(), reads: reads.clone(), danger: false, door: false }];
        let head = |n| landed_entry(1, n, None);
        let asked = |s: &mut State, n, tests| {
            let Event::Landed(l) = head(n).event.clone() else { unreachable!() };
            s.list(&l, tests, &conf, 100);
            s.due.contains_key(&t)
        };
        s.read(&[landed_entry(1, 1, None), listed(2, 1, vec![t.clone()], vec![]), failed(3), failed(4)], 1);
        assert!(!asked(&mut s, 1, named()), "a red that counts is not asked again on the same reads");
        s.read(&[landed_entry(5, 2, None), listed(6, 2, vec![], vec![t.clone()])], 1);
        assert!(!asked(&mut s, 2, vec![]) && s.reds().is_empty());
        s.read(&[landed_entry(7, 3, None), listed(8, 3, vec![t.clone()], vec![])], 1);
        assert!(asked(&mut s, 3, named()) || !s.reds().is_empty(), "red before it left, back unchanged: neither red nor asked");
    }

    /// A door-marked test stands on a tree whose door type check passed; an unmarked test is due as today.
    #[test]
    fn a_door_marked_test_stands_on_a_tree_the_door_passed() {
        let conf: Conf = serde_json::from_value(serde_json::json!({
            "cores": 2, "round_ms": 100, "longest_age_ms": 500, "keep_ms": 1000, "guard_ms": 1000, "reruns": 1, "wall_ms": 100,
            "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 10
        }))
        .unwrap();
        let (t, mut s) = (test_id(1), State::default());
        let reads: Option<Digest> = Some("same".into());
        let listed = |seq, n, tests: Vec<TestId>, gone| Entry::new(seq, seq, Event::Listed { place: place(n), reads: tests.into_iter().map(|t| (t, reads.clone())).collect(), guards: vec![], gone });
        let types = |seq, n, answer: Answer| Entry::new(seq, seq, Event::Answered(Proof { check: Check::Types(Default::default()), place: place(n), answer, inputs: None, runner: "fab".into(), job: "door-job".into(), started_ms: seq, ended_ms: seq, core_ms: 1, tests_ms: 0 }));
        let named = |door: bool| vec![Listed { test: t.clone(), reads: reads.clone(), danger: false, door }];
        let head = |n| landed_entry(1, n, None);
        let due = |s: &mut State, n, tests| {
            let Event::Landed(l) = head(n).event.clone() else { unreachable!() };
            s.list(&l, tests, &conf, 100);
            s.due.contains_key(&t)
        };
        // Tree 1 has a door pass. A marked test there is not due.
        s.read(&[landed_entry(1, 1, None), listed(2, 1, vec![t.clone()], vec![]), types(3, 1, Answer::Passed)], 1);
        assert!(!due(&mut s, 1, named(true)), "marked test on a door-passed tree is not due");
        // An unmarked test on the same tree is due as today.
        assert!(due(&mut s, 1, named(false)), "unmarked test is due as today");
        // A later type check on the same tree that is red ends the door pass: the marked test is due again.
        s.read(&[types(4, 1, Answer::Failed)], 1);
        assert!(due(&mut s, 1, named(true)), "marked test is due again when the type check on its tree is red");
        // A type check that covered only part "app" does not vouch for a marked test of part "web" on the same tree.
        let web = TestId::try_from(["web".to_string(), "suite".to_string(), "t9".to_string()]).unwrap();
        let types_part = |seq, n, parts: BTreeSet<String>, answer: Answer| Entry::new(seq, seq, Event::Answered(Proof { check: Check::Types(parts.into()), place: place(n), answer, inputs: None, runner: "fab".into(), job: "door-job".into(), started_ms: seq, ended_ms: seq, core_ms: 1, tests_ms: 0 }));
        let mut s2 = State::default();
        s2.read(&[landed_entry(1, 1, None), listed(2, 1, vec![web.clone()], vec![]), types_part(3, 1, ["app".to_string()].into_iter().collect(), Answer::Passed)], 1);
        let Event::Landed(l) = landed_entry(1, 1, None).event.clone() else { unreachable!() };
        s2.list(&l, vec![Listed { test: web.clone(), reads: reads.clone(), danger: false, door: true }], &conf, 100);
        assert!(s2.due.contains_key(&web), "a marked test of a part the type check did not cover is due");
        // A marked test on a tree without a door pass is due.
        let mut s4 = State::default();
        s4.read(&[landed_entry(1, 1, None), listed(2, 1, vec![t.clone()], vec![]), types(3, 1, Answer::Passed)], 1);
        s4.read(&[landed_entry(4, 2, None), listed(5, 2, vec![t.clone()], vec![])], 1);
        assert!(due(&mut s4, 2, named(true)), "marked test on a tree without a door pass is due");
    }

    /// danger: reached-people: on a new head the cure of a red waits behind every test that merely came due
    #[test]
    fn a_red_test_is_asked_first_on_a_new_head() {
        let conf: Conf = serde_json::from_value(serde_json::json!({
            "cores": 2, "round_ms": 100, "longest_age_ms": 500, "keep_ms": 1000, "guard_ms": 1000, "reruns": 1, "wall_ms": 100,
            "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 10
        }))
        .unwrap();
        let mut s = State::default();
        let due = |since_ms| Due { since_ms, danger: false, by_clock: false, chosen: None, reads: None, born: false };
        s.due.insert(test_id(1), due(0));
        s.due.insert(test_id(2), due(900));
        s.past.insert(test_id(2), Past { here: Some((oid(1), 0, 1, 0)), ..Past::default() });
        assert_eq!(s.order(&conf, 1000)[0].0, test_id(2), "before the late one");
    }

    fn oid(n: usize) -> Oid {
        Oid::try_from(format!("{:040x}", n + 1)).unwrap()
    }

    fn place(n: usize) -> Place {
        Place { commit: oid(n), tree: oid(n + 100_000), parent: oid(n.saturating_sub(1)) }
    }

    fn test_id(n: usize) -> TestId {
        TestId::try_from(["app".to_string(), "suite".to_string(), format!("t{n}")]).unwrap()
    }

    fn landed_entry(seq: u64, n: usize, undoes: Option<ChangeId>) -> Entry {
        Entry::new(
            seq,
            seq * 10,
            Event::Landed(Landed {
                change: ChangeId(format!("c{n}")),
                author: "ann".into(),
                place: place(n),
                touched: Touched::default(),
                chosen: vec![],
                asked_at_ms: seq * 10,
                waited: vec![],
                undoes,
                unread: false,
                none_owed: None,
                reader_ms: 0,
                lines: None,
                looked_at: None,
            }),
        )
    }

    #[test]
    fn behind_state_indexes_landings_in_o1_bounds_early_and_folds_passed_batch() {
        let mut state = State::default();
        let mut seq = 1u64;
        let mut entries = Vec::new();
        let t0 = test_id(0);
        let t1 = test_id(1);

        // Non-test proofs (Secrets/Types) for unlanded commits must never accumulate in `early`.
        for i in 0..2_000usize {
            entries.push(Entry::new(
                seq,
                seq,
                Event::Answered(Proof {
                    check: Check::Secrets,
                    place: place(50_000 + i),
                    answer: Answer::Passed,
                    inputs: None,
                    runner: "b".into(),
                    job: "j".into(),
                    started_ms: seq,
                    ended_ms: seq,
                    core_ms: 1, tests_ms: 0 }),
            ));
            seq += 1;
        }
        state.read(&entries, 1);
        assert!(state.early.is_empty(), "non-test proofs must not sit in behind::State::early");

        // Unlanded single-test proofs stay strictly bounded by EARLY_MAX.
        entries.clear();
        for i in 0..(EARLY_MAX + 200) {
            entries.push(Entry::new(
                seq,
                seq,
                Event::Answered(Proof {
                    check: Check::Test(t0.clone()),
                    place: place(80_000 + i),
                    answer: Answer::Passed,
                    inputs: Some("d0".into()),
                    runner: "b".into(),
                    job: "j".into(),
                    started_ms: seq,
                    ended_ms: seq,
                    core_ms: 50, tests_ms: 0 }),
            ));
            seq += 1;
        }
        state.read(&entries, 1);
        assert!(state.early.len() <= EARLY_MAX, "early map exceeded cap: {}", state.early.len());
        assert_eq!(state.early.len(), state.early_order.len());

        // Out-of-order test proof arriving before its Landed row is promoted on landing, duplicate Landed is ignored,
        // PassedBatch updates Past directly, and undoes updates last_out.
        entries.clear();
        entries.push(Entry::new(
            seq,
            seq * 10,
            Event::Answered(Proof {
                check: Check::Test(t0.clone()),
                place: place(1),
                answer: Answer::Passed,
                inputs: Some("d1".into()),
                runner: "b".into(),
                job: "j1".into(),
                started_ms: 100,
                ended_ms: 150,
                core_ms: 50, tests_ms: 0 }),
        ));
        seq += 1;
        entries.push(landed_entry(seq, 1, None));
        seq += 1;
        // Duplicate Landed for commit 1 must be ignored by O(1) landed_at lookup.
        entries.push(landed_entry(seq, 1, None));
        seq += 1;
        entries.push(landed_entry(seq, 2, Some(ChangeId("c1".into()))));
        seq += 1;
        entries.push(Entry::new(
            seq,
            seq * 10,
            Event::PassedBatch(PassedBatch {
                place: place(2),
                runner: "b".into(),
                job: "j2".into(),
                started_ms: 200,
                ended_ms: 250,
                core_ms: 75,
                tests: vec![PassedTest { test: t1.clone(), inputs: Some("d2".into()), core_ms: None }],
            }),
        ));
        state.read(&entries, 1);

        assert_eq!(state.landed.len(), 2);
        assert_eq!(state.landed_at.get(&oid(1)), Some(&0));
        assert_eq!(state.landed_at.get(&oid(2)), Some(&1));
        assert_eq!(state.last_out, Some(1));
        assert_eq!(state.past.get(&t0).and_then(|p| p.pass.as_ref()).map(|m| (&m.commit, m.ended_ms)), Some((&oid(1), 150)));
        assert_eq!(state.past.get(&t1).and_then(|p| p.pass.as_ref()).map(|m| (&m.commit, m.ended_ms)), Some((&oid(2), 250)));
        assert_eq!(state.past.get(&t1).map(|p| p.core_ms), Some(75));
    }

    /// danger: reached-people: `fleet land heads --whole-green` hands a script the sha it may take as
    /// proven; a tally that reads a partial or red round as whole names a head nobody proved.
    #[test]
    fn a_rounds_beat_word_reads_back_as_its_tally() {
        let head = Landed {
            change: ChangeId("c3".into()),
            author: "ann".into(),
            place: place(3),
            touched: Touched::default(),
            chosen: vec![],
            asked_at_ms: 1,
            waited: vec![],
            undoes: None,
            unread: false,
            none_owed: None,
            reader_ms: 0,
            lines: None,
            looked_at: None,
        };
        // A round that left tests out is no whole word.
        let round = Round { head: Some(head.clone()), due: 2, skipped: 1, ..Round::default() };
        let said = round.to_string();
        let read = tally(&said).expect(&said);
        assert_eq!(read.head, head.place.commit);
        assert_eq!((read.passed, read.failed, read.unanswered, read.due, read.late, read.red, read.skipped), (0, 0, 0, 2, 0, 0, 1));
        assert!(!read.whole());
        // A round with answers and no red still is not whole while one is due or late.
        let late = Round { head: Some(head.clone()), late: vec![Late { test: test_id(0), age_ms: 9 }], ..Round::default() };
        assert!(!tally(&late.to_string()).unwrap().whole());
        // One that left nothing out is.
        let clean = Round { head: Some(head.clone()), ..Round::default() };
        let whole = tally(&clean.to_string()).unwrap();
        assert!(whole.whole());
        // A red of the round's own never is.
        assert!(!Tally { red: 1, ..whole }.whole());
        // The other words of a beat are no tally.
        assert_eq!(tally(&Round { head: Some(head.clone()), silent: Some((4, "all asked, none answered".into())), ..Round::default() }.to_string()), None);
        assert_eq!(tally(&Round::default().to_string()), None);
        assert_eq!(tally("still asking 3 of 9"), None);
        assert_eq!(tally("no round: main is not built yet"), None);
        assert_eq!(tally("NO ANSWER: 9 tests without an answer at 0000000000000000000000000000000000000001: the door said no"), None);
        assert_eq!(tally("head nothex: 0 passed, 0 failed, 0 not answered in 0 core s; 0 due, 0 late, 0 red"), None);
    }

    #[test]
    fn a_rounds_tally_is_its_words_as_numbers() {
        let head = Landed {
            change: ChangeId("c3".into()),
            author: "ann".into(),
            place: place(3),
            touched: Touched::default(),
            chosen: vec![],
            asked_at_ms: 1,
            waited: vec![],
            undoes: None,
            unread: false,
            none_owed: None,
            reader_ms: 0,
            lines: None,
            looked_at: None,
        };
        let proof = |answer: Answer| Proof {
            check: Check::Test(test_id(0)),
            place: place(3),
            answer,
            inputs: None,
            runner: "b".into(),
            job: "j".into(),
            started_ms: 1,
            ended_ms: 2,
            core_ms: 5,
            tests_ms: 0,
        };
        let red = |n: usize| Red {
            old_words: None,
            test: test_id(n),
            last_green: None,
            first_red: crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 },
            between: vec![],
        };
        // Every shape the words take: carried or not, a skipped answer, due, late, red, skipped, unread,
        // unbuilt and names after NO ANSWER — and the three words that are no tally at all.
        let rounds = [
            Round { head: Some(head.clone()), proofs: vec![proof(Answer::Passed), proof(Answer::Passed)], carried: 2, ..Round::default() },
            Round {
                head: Some(head.clone()),
                proofs: vec![
                    proof(Answer::Passed),
                    proof(Answer::Failed),
                    proof(Answer::NotAnswered("the job said nothing".into())),
                    proof(Answer::skipped("no such test here")),
                ],
                reds: vec![red(1), red(2)],
                late: vec![Late { test: test_id(1), age_ms: 9 }],
                due: 3,
                skipped: 1,
                unread: 4,
                unbuilt: 2,
                no_answer: vec![test_id(2), test_id(3)],
                ended: Some(Ended { asked: 6, answered: 4 }),
                ..Round::default()
            },
            Round { head: Some(head.clone()), waiting_until: Some(9), ..Round::default() },
            Round { head: Some(head.clone()), silent: Some((4, "all asked, none answered".into())), ..Round::default() },
            Round { head: None, ..Round::default() },
        ];
        for round in &rounds {
            assert_eq!(round.tally(), tally(&round.to_string()), "{}", round);
        }
        // And the numbers are the round's own, not a parse's: a full round reads whole, a cut one does not.
        let clean = &rounds[0];
        assert!(clean.tally().unwrap().whole());
        assert!(!rounds[1].tally().unwrap().whole());
    }

    #[test]
    fn a_beats_words_from_before_the_tally_field_still_read() {
        // Two real rows of the fleet-dev log, which predate the field.
        for (line, head, asked, answered, passed, carried, failed, due, skipped, unread) in [
            (
                r#"{"seq":196084,"at_ms":1798513816533,"event":{"beat":{"part":"behind","round":7,"did":"head 50faaca02e9a4e67457a5ca9ca4d3720c4f8f9b3: 11703 passed, 7609 carried, 2 failed, 0 not answered in 3843 core s; 4 due, 0 late, 1 red twice, 0 failed once, 7585 not read at this head; landed after it and not built: 2","ended":{"asked":11707,"answered":11707}}}}"#,
                "50faaca02e9a4e67457a5ca9ca4d3720c4f8f9b3",
                11707, 11707, 11703, 7609, 2, 4, 0, 7585,
            ),
            (
                r#"{"seq":196294,"at_ms":1798514224259,"event":{"beat":{"part":"behind","round":1,"did":"head 0595a9932b2df33403217f1e7a4687e393048dba: 14803 passed, 4508 carried, 1 failed, 0 not answered in 2316 core s; 3 due, 0 late, 1 red twice, 0 failed once, 1 skipped by themselves, 4484 not read at this head; landed after it and not built: 6","ended":{"asked":14808,"answered":14808}}}}"#,
                "0595a9932b2df33403217f1e7a4687e393048dba",
                14808, 14808, 14803, 4508, 1, 3, 1, 4484,
            ),
        ] {
            let entry: Entry = serde_json::from_str(line).unwrap();
            let Event::Beat { did, ended, tally: typed, .. } = &entry.event else { panic!("{entry:?}") };
            assert_eq!(typed, &None, "a row from before the field carries no tally");
            assert_eq!(ended.map(|e| (e.asked, e.answered)), Some((asked, answered)));
            let t = tally(did).expect(did);
            assert_eq!(t.head, Oid::try_from(head.to_owned()).unwrap());
            assert_eq!((t.passed, t.carried, t.failed, t.unanswered, t.due, t.late, t.red, t.skipped, t.unread), (passed, carried, failed, 0, due, 0, 1, skipped, unread));
        }
    }

    // danger: revert: treating a listing as an answer hides a chosen retry after restart, missing a failure that should take a change out.
    #[test]
    fn folded_replay_retries_a_skipped_test_chosen_by_another_part() {
        let test = TestId::try_from(["b".to_string(), "suite".into(), "widget".into()]).unwrap();
        let skipped = Proof {
            check: Check::Test(test.clone()), place: place(1), answer: Answer::skipped("not available"), inputs: None,
            runner: "box".into(), job: "j".into(), started_ms: 15, ended_ms: 20, core_ms: 1, tests_ms: 0,
        };
        let Event::Landed(mut head) = landed_entry(3, 2, None).event.clone() else { unreachable!() };
        head.touched.parts = ["a".to_string()].into_iter().collect();
        head.chosen = vec![test_id(1), test.clone(), test_id(2)];
        let Event::Landed(mut next) = landed_entry(5, 3, None).event.clone() else { unreachable!() };
        next.touched.parts = head.touched.parts.clone();
        next.chosen.clear();
        let passed = Proof { check: Check::Test(test_id(2)), place: place(3), answer: Answer::Passed, ..skipped.clone() };
        let rows = [
            landed_entry(1, 1, None),
            Entry::new(2, 20, Event::Answered(skipped)),
            Entry::new(3, 30, Event::Landed(head)),
            Entry::new(4, 40, Event::Listed { place: place(2), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] }),
            Entry::new(5, 50, Event::Landed(next.clone())),
            Entry::new(6, 60, Event::Answered(passed)),
        ];
        let now = crate::fold::YOUNG_MS + 100;
        let conf = Conf { cores: 1, round_ms: 1, longest_age_ms: 1_000_000, keep_ms: 1, guard_ms: 1, reruns: 1, wall_ms: 1, guess_core_ms: 1, danger_weight: 1, beat_ms: 1, apart_ms: 0, apart_landings: 0, whole_ms: 0 };
        let retries = |log: &[Entry]| {
            let mut state = State::default();
            state.read(log, conf.reruns);
            state.list(&next, vec![Listed { test: test.clone(), reads: None, danger: false, door: false }], &conf, now);
            state.order(&conf, now).into_iter().any(|(t, _)| t == test)
        };
        assert!(retries(&rows));
        let folded = crate::fold::fold(&rows, now);
        assert!(retries(&folded));
        let Event::Landed(kept) = &folded[2].event else { unreachable!() };
        assert_eq!(kept.chosen, [test_id(1), test]);
        assert_eq!(kept.chosen_count(), 3);
    }

    #[test]
    fn a_row_that_names_the_first_of_its_chosen_ranks_those_as_the_whole_list_did() {
        let all = crate::kinds::NAMED_CHOSEN + 5;
        let conf = Conf { cores: 1, round_ms: 1, longest_age_ms: 1_000_000, keep_ms: 1, guard_ms: 1, reruns: 1, wall_ms: 1, guess_core_ms: 1, danger_weight: 1, beat_ms: 1, apart_ms: 0, apart_landings: 0, whole_ms: 0 };
        let Event::Landed(mut long) = landed_entry(1, 1, None).event.clone() else { unreachable!() };
        long.chosen = (0..all).rev().map(test_id).collect();
        let due = |row: Landed| {
            let mut state = State::default();
            state.read(&[Entry::new(1, 10, Event::Landed(row.clone()))], 1);
            state.list(&row, (0..all).map(|n| Listed { test: test_id(n), reads: None, danger: false, door: false }).collect(), &conf, 20);
            state.order(&conf, 20)
        };
        let (before, after) = (due(long.clone()), due(long.kept()));
        assert_eq!(after.len(), all, "all wait, named or not");
        assert_eq!(after[..crate::kinds::NAMED_CHOSEN], before[..crate::kinds::NAMED_CHOSEN]);
    }

    #[derive(Default)]
    struct MemLog(Mutex<Vec<Entry>>);

    impl Log for MemLog {
        fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
            let mut rows = self.0.lock().unwrap();
            let seq = rows.len() as u64 + 1;
            rows.push(Entry::new(seq, at_ms, event));
            Ok(seq)
        }
        fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
            let rows = self.0.lock().unwrap();
            Ok(rows.iter().filter(|e| e.seq > seq).take(limit).cloned().collect())
        }
    }

    struct FixedClock(u64);
    impl Time for FixedClock {
        fn now_ms(&self) -> u64 {
            self.0
        }
    }

    fn parts_conf() -> Conf {
        Conf {
            cores: 4,
            round_ms: 60_000,
            longest_age_ms: 300_000,
            keep_ms: 600_000,
            guard_ms: 600_000,
            reruns: 1,
            wall_ms: 60_000,
            guess_core_ms: 100,
            danger_weight: 4,
            beat_ms: 10_000,
            apart_ms: 0,
            apart_landings: 0,
            whole_ms: 0,
        }
    }

    fn seed_head(log: &MemLog, n: usize) -> Place {
        let Event::Landed(l) = landed_entry(n as u64, n, None).event.clone() else { unreachable!() };
        let place = l.place.clone();
        log.append((n as u64) * 10, Event::Landed(l)).unwrap();
        log.append(
            (n as u64) * 10 + 1,
            Event::Answered(Proof {
                check: Check::Types(Default::default()),
                place: place.clone(),
                answer: Answer::Passed,
                inputs: None,
                runner: "box-a".into(),
                job: format!("build-{n}"),
                started_ms: 1,
                ended_ms: 2,
                core_ms: 10, tests_ms: 0 }),
        )
        .unwrap();
        place
    }

    fn test_proof(test: &TestId, place: &Place, answer: Answer, reads: &str, runner: &str) -> Proof {
        Proof {
            check: Check::Test(test.clone()),
            place: place.clone(),
            answer,
            inputs: Some(reads.into()),
            runner: runner.into(),
            job: format!("job-{runner}"),
            started_ms: 900,
            ended_ms: 1000,
            core_ms: 50,
            tests_ms: 0,
        }
    }

    type PartsOutcome = Result<(Vec<Listed>, Vec<Proof>), Fault>;

    struct PartsShop {
        parts_result: Mutex<Option<PartsOutcome>>,
        fallback_list: Mutex<Vec<Listed>>,
        list_calls: AtomicU64,
        each_asked: Mutex<Vec<TestId>>,
        confirm_answer: Answer,
    }

    impl crate::seams::Run for PartsShop {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> {
            asks.iter()
                .map(|a| Proof {
                    check: a.check.clone(),
                    place: a.place.clone(),
                    answer: self.confirm_answer.clone(),
                    inputs: Some("r1".into()),
                    runner: "box-b".into(),
                    job: "job-confirm".into(),
                    started_ms: 950,
                    ended_ms: 1000,
                    core_ms: 50, tests_ms: 0 })
                .collect()
        }
    }

    impl Shop for PartsShop {
        fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.fallback_list.lock().unwrap().clone())
        }
        fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
            let mut asked = self.each_asked.lock().unwrap();
            let mut out = Vec::new();
            for a in asks {
                if let Check::Test(t) = &a.check {
                    asked.push(t.clone());
                    out.push(test_proof(t, &a.place, Answer::Passed, "r1", "box-fallback"));
                }
            }
            drop(asked);
            said(out);
        }
        fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
            match self.parts_result.lock().unwrap().take()? {
                Ok((listed, proofs)) => {
                    if !proofs.is_empty() {
                        said(proofs);
                    }
                    Some(Ok(listed))
                }
                Err(why) => Some(Err(why)),
            }
        }
    }

    /// danger: reached-people: a part dying before its whole-line must never write a partial listing; the round must say so and fall back to list then ask
    #[test]
    fn part_dying_before_whole_line_makes_no_listing_and_falls_back_to_list_then_ask() {
        let log = MemLog::default();
        seed_head(&log, 1);
        let listed = vec![
            Listed { test: test_id(1), reads: Some("r1".into()), danger: false, door: false },
            Listed { test: test_id(2), reads: Some("r1".into()), danger: false, door: false },
        ];
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Err(Fault("part 1 ended before its whole listing".into())))),
            fallback_list: Mutex::new(listed),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            confirm_answer: Answer::Passed,
        };
        let standing = Standing::new(parts_conf(), &shop);
        let round = standing.round(&log, &FixedClock(1000)).unwrap();

        assert_eq!(shop.list_calls.load(Ordering::SeqCst), 1, "must fall back to Shop::list");
        assert_eq!(shop.each_asked.lock().unwrap().len(), 2, "fallback must ask both tests via Shop::each");
        assert_eq!(round.due, 0);
        let rows = log.after(0, usize::MAX).unwrap();
        let listed_rows: Vec<_> = rows.iter().filter(|e| matches!(e.event, Event::Listed { .. })).collect();
        assert_eq!(listed_rows.len(), 1, "only the complete fallback listing may be written");
        let fell_back = rows.iter().any(|e| matches!(&e.event, Event::Beat { did, .. } if did.contains("falling back") && did.contains("whole listing")));
        assert!(fell_back, "log beat must say it fell back to list then ask: {rows:#?}");
    }

    /// danger: lost-data: a test listed by a part that gave no answer must be asked again, never silently dropped
    #[test]
    fn listed_test_without_answer_in_parts_round_is_asked_again() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let listed = vec![
            Listed { test: t1.clone(), reads: Some("r1".into()), danger: false, door: false },
            Listed { test: t2.clone(), reads: Some("r1".into()), danger: false, door: false },
        ];
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((listed, vec![test_proof(&t1, &p1, Answer::Passed, "r1", "box-a")])))),
            fallback_list: Mutex::default(),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            confirm_answer: Answer::Passed,
        };
        let standing = Standing::new(parts_conf(), &shop);
        let round = standing.round(&log, &FixedClock(1000)).unwrap();

        assert_eq!(shop.list_calls.load(Ordering::SeqCst), 0, "whole listing succeeded; Shop::list must not run");
        assert!(shop.each_asked.lock().unwrap().is_empty(), "a round in parts asks nothing that it waits for by itself");
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(t2.clone()) && p.job == "job-confirm")), "the unanswered test is asked again");
        assert_eq!(round.due, 0);
    }

    /// danger: revert: a red that a start forgets is taken out by nobody.
    #[test]
    fn a_start_on_the_listed_commit_asks_only_what_has_no_answer_there() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (green, silent, red) = (test_id(1), test_id(2), test_id(3));
        // One says what it reads: a runner may name that and take no kept passes all the same.
        let listed: Vec<Listed> = [(&green, Some("r1")), (&silent, None), (&red, None)].map(|(t, reads)| Listed { test: t.clone(), reads: reads.map(Into::into), danger: false, door: false }).into();
        let said = |t: &TestId, answer: Answer| Proof { inputs: None, ..test_proof(t, &p1, answer, "", "box-a") };
        let shop = |confirm_answer: Answer| PartsShop {
            parts_result: Mutex::new(Some(Ok((listed.clone(), vec![said(&green, Answer::Passed), said(&red, Answer::Failed)])))),
            fallback_list: Mutex::default(),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            confirm_answer,
        };
        let first = shop(Answer::NotAnswered("the box went away".into()));
        Standing::new(parts_conf(), &first).round(&log, &FixedClock(1000)).unwrap();

        let next = shop(Answer::Failed);
        let standing = Standing::new(parts_conf(), &next);
        standing.round(&log, &FixedClock(1100)).unwrap();
        assert!(next.parts_result.lock().unwrap().is_some(), "the parts would ask all three again");
        assert_eq!(next.list_calls.load(Ordering::SeqCst), 0, "the log holds the listing");
        let asked = next.each_asked.lock().unwrap().clone();
        assert!(asked.contains(&silent) && !asked.contains(&green), "{asked:?}");
        assert!(standing.held().clocks.red_tests().contains(&red), "a start makes no red green");

        // Another commit is asked whole, as ever.
        seed_head(&log, 2);
        standing.round(&log, &FixedClock(1200)).unwrap();
        assert!(next.parts_result.lock().unwrap().is_none(), "a new commit goes in parts");
    }

    /// Parts that list two tests and answer the first; the second is asked, and `run` is what answers it.
    struct OneLeft {
        head: Mutex<Vec<Proof>>,
        run: Box<dyn Fn(&Ask) -> Proof + Send + Sync>,
    }

    impl crate::seams::Run for OneLeft {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> {
            asks.iter().map(|a| (self.run)(a)).collect()
        }
    }

    impl Shop for OneLeft {
        fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
            unreachable!("the parts list")
        }
        fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
            said(self.head.lock().unwrap().clone());
            Some(Ok([1, 2].map(|n| Listed { test: test_id(n), reads: Some("r1".into()), danger: false, door: false }).to_vec()))
        }
    }

    /// danger: reached-people: one test that no part answered, built from cold in a job of its own, held the whole round for minutes
    #[test]
    fn a_test_left_over_by_the_parts_holds_no_round_and_is_still_answered() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let shop = OneLeft {
            head: Mutex::new(vec![test_proof(&test_id(1), &p1, Answer::Passed, "r1", "box-a")]),
            run: Box::new(move |a| {
                let held = held.lock().unwrap();
                crate::testwait::until("the round has ended", || held.try_recv().is_ok());
                let Check::Test(t) = &a.check else { unreachable!() };
                test_proof(t, &a.place, Answer::Passed, "r1", "box-b")
            }),
        };
        let standing = Standing::new(parts_conf(), &shop);
        standing.beside(&log, &FixedClock(1000), || {
            let round = standing.pass_with(&log, &FixedClock(1000), false, |_, _, _| {}).unwrap();
            assert_eq!(round.ended.map(|e| (e.asked, e.answered)), Some((2, 1)), "it was asked and has no answer yet");
            assert_eq!(round.due, 1);
            release.send(()).unwrap();
            standing.looks.idle();
        });
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(test_id(2)) && p.answer == Answer::Passed)), "answered later");
    }

    #[test]
    fn a_landings_own_test_files_are_asked_in_the_pause() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let shop = OneLeft {
            head: Mutex::new([1, 2].map(|n| test_proof(&test_id(n), &p1, Answer::Passed, "r1", "box-a")).to_vec()),
            run: Box::new(move |a| {
                let Check::Test(t) = &a.check else { unreachable!() };
                seen.lock().unwrap().push((t.clone(), a.place.commit.clone()));
                test_proof(t, &a.place, Answer::Failed, "r1", "box-b")
            }),
        };
        let standing = Standing::new(Conf { apart_ms: 100_000, ..parts_conf() }, &shop);
        standing.round(&log, &FixedClock(1000)).unwrap();

        let own = TestId::try_from(["workers/room".to_string(), "vitest".into(), "test/inbox.test.ts".into()]).unwrap();
        let Event::Landed(mut l) = landed_entry(2, 2, None).event.clone() else { unreachable!() };
        l.touched.paths = ["workers/room/test/inbox.test.ts".to_string(), "workers/room/src/inbox.ts".into()].into();
        l.chosen = vec![test_id(1), own.clone()];
        let p2 = l.place.clone();
        log.append(1010, Event::Landed(l)).unwrap();
        log.append(1011, Event::Answered(Proof { check: Check::Types(Default::default()), ..test_proof(&own, &p2, Answer::Passed, "r1", "fab") })).unwrap();
        standing.beside(&log, &FixedClock(1100), || {
            let round = standing.pass_with(&log, &FixedClock(1100), false, |_, _, _| {}).unwrap();
            assert_eq!(round.waiting_until, Some(101_000), "the round waits all the same");
            standing.looks.idle();
        });
        let first = asked.lock().unwrap().clone();
        assert!(!first.is_empty() && first.iter().all(|a| *a == (own.clone(), p2.commit.clone())), "only its own file, on the new head: {first:?}");
        let mut s = standing.held();
        s.catch_up(&log, 1).unwrap();
        assert!(s.own_tests(1).is_empty(), "named once");
        assert!(s.pause_until(&standing.conf, 1200, false, &HashSet::new(), s.landed.len() - 1).is_err(), "its red ends the pause");
    }

    /// danger: reached-people: a test that the parts leave over round after round, and that its own job does not answer either, is named
    #[test]
    fn a_test_left_over_in_two_rounds_in_a_row_is_named() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let shop = OneLeft {
            head: Mutex::new(vec![test_proof(&test_id(1), &p1, Answer::Passed, "r1", "box-a")]),
            run: Box::new(|a| {
                let Check::Test(t) = &a.check else { unreachable!() };
                test_proof(t, &a.place, Answer::NotAnswered("the box went away".into()), "r1", "box-b")
            }),
        };
        let standing = Standing::new(parts_conf(), &shop);
        assert!(standing.round(&log, &FixedClock(1000)).unwrap().twice.is_none());
        let p2 = seed_head(&log, 2);
        *shop.head.lock().unwrap() = vec![test_proof(&test_id(1), &p2, Answer::Passed, "r1", "box-a")];
        let twice = standing.round(&log, &FixedClock(2000)).unwrap().twice.expect("named at the second round");
        assert_eq!(twice.tests, vec![test_id(2)]);
    }

    /// danger: reached-people: a test that disappeared from every part must be told as gone in Event::Listed, never forgotten in silence
    #[test]
    fn test_absent_from_all_parts_is_told_as_gone_in_listed_event() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2, t_gone) = (test_id(1), test_id(2), test_id(3));
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((
                vec![
                    Listed { test: t1.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: t2.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: t_gone.clone(), reads: Some("r1".into()), danger: false, door: false },
                ],
                vec![
                    test_proof(&t1, &p1, Answer::Passed, "r1", "box-a"),
                    test_proof(&t2, &p1, Answer::Passed, "r1", "box-a"),
                    test_proof(&t_gone, &p1, Answer::Passed, "r1", "box-a"),
                ],
            )))),
            fallback_list: Mutex::default(),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            confirm_answer: Answer::Passed,
        };
        let standing = Standing::new(parts_conf(), &shop);
        standing.round(&log, &FixedClock(1000)).unwrap();

        let p2 = seed_head(&log, 2);
        *shop.parts_result.lock().unwrap() = Some(Ok((
            vec![
                Listed { test: t1.clone(), reads: Some("r2".into()), danger: false, door: false },
                Listed { test: t2.clone(), reads: Some("r2".into()), danger: false, door: false },
            ],
            vec![
                test_proof(&t1, &p2, Answer::Passed, "r2", "box-a"),
                test_proof(&t2, &p2, Answer::Passed, "r2", "box-a"),
            ],
        )));
        standing.round(&log, &FixedClock(2000)).unwrap();

        let rows = log.after(0, usize::MAX).unwrap();
        let gone = rows.iter().rev().find_map(|e| match &e.event {
            Event::Listed { place, gone, .. } if *place == p2 => Some(gone.clone()),
            _ => None,
        });
        assert_eq!(gone, Some(vec![t_gone]), "absent test must be told in Event::Listed::gone");
    }

    /// danger: reached-people: the same test appearing in two parts must be counted once in both listing and answers
    #[test]
    fn same_test_in_two_parts_is_counted_once() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t_dup, t_a, t_b) = (test_id(1), test_id(2), test_id(3));
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((
                vec![
                    Listed { test: t_dup.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: t_a.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: t_dup.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: t_b.clone(), reads: Some("r1".into()), danger: false, door: false },
                ],
                vec![
                    test_proof(&t_dup, &p1, Answer::Failed, "r1", "box-a"),
                    test_proof(&t_a, &p1, Answer::Passed, "r1", "box-a"),
                    test_proof(&t_dup, &p1, Answer::Failed, "r1", "box-b"),
                    test_proof(&t_b, &p1, Answer::Passed, "r1", "box-b"),
                ],
            )))),
            fallback_list: Mutex::default(),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            // Second look passes -> if duplicate part failures were counted twice, it would confirm red instead of unsteady!
            confirm_answer: Answer::Passed,
        };
        let standing = Standing::new(parts_conf(), &shop);
        let round = standing.round(&log, &FixedClock(1000)).unwrap();

        let rows = log.after(0, usize::MAX).unwrap();
        let listed_n = rows.iter().find_map(|e| match &e.event {
            Event::Listed { reads, .. } => Some(reads.len()),
            _ => None,
        });
        assert_eq!(listed_n, Some(3), "duplicate test across parts must be listed once");
        let dup_fails = rows
            .iter()
            .filter(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(t_dup.clone()) && p.answer == Answer::Failed))
            .count();
        assert_eq!(dup_fails, 1, "duplicate failure across parts must be counted once");
        assert!(round.reds.is_empty(), "single failure + passing second look must be unsteady, not a confirmed red");
    }

    /// One part answered `told` and another then died: the listing of the old way has both tests, and the second job answers nothing.
    struct CutParts {
        told: Vec<Proof>,
        list: Vec<Listed>,
    }

    impl crate::seams::Run for CutParts {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> {
            asks.iter()
                .map(|a| {
                    let Check::Test(t) = &a.check else { unreachable!() };
                    test_proof(t, &a.place, Answer::NotAnswered("the box went away".into()), "r1", "box-b")
                })
                .collect()
        }
    }

    impl Shop for CutParts {
        fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
            Ok(self.list.clone())
        }
        fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
            said(self.told.clone());
            Some(Err(Fault("a part ended before its whole listing".into())))
        }
    }

    /// danger: reached-people: answers of a part that lived must not stand in for the tests the old way asked and got nothing of, nor hide its reds as known ones
    #[test]
    fn answers_of_a_part_beside_a_dead_one_hide_no_unanswered_test_and_no_new_red() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let listed = |t: &TestId| Listed { test: t.clone(), reads: Some("r1".into()), danger: false, door: false };
        let shop = CutParts { told: vec![test_proof(&t1, &p1, Answer::Failed, "r1", "box-a")], list: vec![listed(&t1), listed(&t2)] };
        let standing = Standing::new(parts_conf(), &shop);
        let mut known_red = None;
        let round = standing.pass_with(&log, &FixedClock(1000), false, |before, _, _| known_red = Some(before.red(&t1).is_some())).unwrap();
        let ended = round.ended.unwrap();
        assert_eq!((ended.asked, ended.answered), (2, 1), "one of two tests has no answer, and the round says so");
        assert_eq!(known_red, Some(false), "the clocks from before the round do not hold its own reds");
    }

    /// danger: reached-people: a red told while its part still runs is asked again at once, beside it, not when the part ends
    #[test]
    fn a_red_of_a_running_part_has_its_second_look_beside_it() {
        struct Slow {
            red: Proof,
            asked: Mutex<std::sync::mpsc::Sender<()>>,
            was_asked: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl crate::seams::Run for Slow {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                self.asked.lock().unwrap().send(()).unwrap();
                asks.iter().map(|a| Proof { place: a.place.clone(), runner: "box-b".into(), job: "look".into(), ..self.red.clone() }).collect()
            }
        }
        impl Shop for Slow {
            fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
                Ok(vec![Listed { test: test_id(1), reads: Some("r1".into()), danger: false, door: false }])
            }
            fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                said(vec![self.red.clone()]);
                let was_asked = self.was_asked.lock().unwrap();
                crate::testwait::until("the second look begins while the part runs", || was_asked.try_recv().is_ok());
                Some(Err(Fault("the part broke after its red".into())))
            }
        }
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let t1 = test_id(1);
        let (asked, was_asked) = std::sync::mpsc::channel();
        let shop = Slow { red: test_proof(&t1, &p1, Answer::Failed, "r1", "box-a"), asked: Mutex::new(asked), was_asked: Mutex::new(was_asked) };
        let standing = Standing::new(parts_conf(), &shop);
        let round = standing.round(&log, &FixedClock(1000)).unwrap();
        assert_eq!(round.reds.len(), 1, "red twice, so it counts: {:?}", round.reds);
    }

    /// danger: reached-people: a red that waits for its second look on the head before is not asked on a newer one, or that look says nothing and it never counts
    #[test]
    fn a_part_answers_nothing_for_a_test_that_is_out_for_a_second_look() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let listed = |t: &TestId| Listed { test: t.clone(), reads: Some("r1".into()), danger: false, door: false };
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((
                vec![listed(&t1), listed(&t2)],
                vec![test_proof(&t1, &p1, Answer::Failed, "r1", "box-a"), test_proof(&t2, &p1, Answer::Passed, "r1", "box-a")],
            )))),
            fallback_list: Mutex::default(),
            list_calls: AtomicU64::new(0),
            each_asked: Mutex::default(),
            confirm_answer: Answer::Passed,
        };
        let standing = Standing::new(parts_conf(), &shop);
        standing.looks.held().tests.insert(t1.clone());
        let round = standing.pass_with(&log, &FixedClock(1000), false, |_, _, _| {}).unwrap();
        let rows = log.after(0, usize::MAX).unwrap();
        let told = |t: &TestId| {
            rows.iter().any(|e| match &e.event {
                Event::Answered(p) => p.check == Check::Test(t.clone()),
                Event::PassedBatch(b) => b.tests.iter().any(|i| i.test == *t),
                _ => false,
            })
        };
        assert!(!told(&t1), "the look that is out has the word");
        assert!(told(&t2));
        assert_eq!(round.due, 1, "it stays due on this head");
    }

    /// danger: reached-people: what a part said of a test that was out for a second look is dropped, and the round asks it again as a job of its own that builds for minutes
    #[test]
    fn a_part_word_held_for_a_look_counts_when_the_look_is_back() {
        struct Waits {
            shop: PartsShop,
            told: Mutex<std::sync::mpsc::Sender<()>>,
            back: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl crate::seams::Run for Waits {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                self.shop.run(asks)
            }
        }
        impl Shop for Waits {
            fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
                self.shop.list(place)
            }
            fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
                self.shop.each(asks, said);
            }
            fn round_parts(&self, place: &Place, wall_ms: u64, round_ms: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                let listed = self.shop.round_parts(place, wall_ms, round_ms, carried, said);
                self.told.lock().unwrap().send(()).unwrap();
                self.back.lock().unwrap().recv().unwrap();
                listed
            }
        }

        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let t1 = test_id(1);
        let (told, hears) = std::sync::mpsc::channel();
        let (answers, back) = std::sync::mpsc::channel();
        let shop = Waits {
            shop: PartsShop {
                parts_result: Mutex::new(Some(Ok((vec![Listed { test: t1.clone(), reads: Some("r1".into()), danger: false, door: false }], vec![test_proof(&t1, &p1, Answer::Failed, "r1", "box-a")])))),
                fallback_list: Mutex::default(),
                list_calls: AtomicU64::new(0),
                each_asked: Mutex::default(),
                confirm_answer: Answer::Failed,
            },
            told: Mutex::new(told),
            back: Mutex::new(back),
        };
        let standing = Standing::new(parts_conf(), &shop);
        standing.looks.held().tests.insert(t1.clone());
        let round = std::thread::scope(|s| {
            let (standing, t1) = (&standing, &t1);
            s.spawn(move || {
                hears.recv().unwrap();
                standing.looks.held().tests.remove(t1);
                answers.send(()).unwrap();
            });
            standing.pass_with(&log, &FixedClock(1000), false, |_, _, _| {}).unwrap()
        });
        assert!(shop.shop.each_asked.lock().unwrap().is_empty(), "the part answered it: no job of its own");
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(t1.clone()) && p.answer == Answer::Failed)), "the red is in the log");
        assert_eq!(round.ended.map(|e| (e.asked, e.answered)), Some((1, 1)));
    }

    /// danger: reached-people: a pass that says nothing of what it read stands for no other commit, so every landing
    /// asked all tests of Good Times again and its reds came late.
    #[test]
    fn a_pass_without_its_reads_stands_for_what_its_listing_said() {
        struct Quiet {
            reads: Mutex<[&'static str; 2]>,
            answer: Mutex<Answer>,
            asked: Mutex<Vec<TestId>>,
        }
        impl crate::seams::Run for Quiet {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                self.run_but(asks, &BTreeSet::new())
            }
            fn run_but(&self, asks: &[Ask], _: &BTreeSet<String>) -> Vec<Proof> {
                let answer = self.answer.lock().unwrap().clone();
                asks.iter().map(|a| {
                    let Check::Test(t) = &a.check else { unreachable!("only tests are asked") };
                    self.asked.lock().unwrap().push(t.clone());
                    Proof { inputs: None, ..test_proof(t, &a.place, answer.clone(), "", "box-a") }
                }).collect()
            }
        }
        impl Shop for Quiet {
            fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
                let reads = *self.reads.lock().unwrap();
                Ok(reads.iter().zip(1..).map(|(r, n)| Listed { test: test_id(n), reads: Some((*r).into()), danger: false, door: false }).collect())
            }
        }
        let shop = Quiet { reads: Mutex::new(["a1", "b1"]), answer: Mutex::new(Answer::Passed), asked: Mutex::default() };
        let log = MemLog::default();
        let standing = Standing::new(parts_conf(), &shop);
        let round = |n: usize, reads: [&'static str; 2]| {
            seed_head(&log, n);
            *shop.reads.lock().unwrap() = reads;
            standing.round(&log, &FixedClock(1000 + n as u64)).unwrap();
            let mut asked = std::mem::take(&mut *shop.asked.lock().unwrap());
            asked.sort();
            asked.dedup();
            asked
        };
        assert_eq!(round(1, ["a1", "b1"]), [test_id(1), test_id(2)]);
        assert_eq!(round(2, ["a1", "b2"]), [test_id(2)], "only the test whose reads changed is asked on the next head");
        // A red says nothing of what it read here, and is asked again on the next head although its reads stand.
        *shop.answer.lock().unwrap() = Answer::Failed;
        assert_eq!(round(3, ["a2", "b2"]), [test_id(1)]);
        *shop.answer.lock().unwrap() = Answer::Passed;
        assert_eq!(round(4, ["a2", "b2"]), [test_id(1)]);
        assert!(round(5, ["a2", "b2"]).is_empty());
        *shop.answer.lock().unwrap() = Answer::Failed;
        assert_eq!(round(6, ["a3", "b2"]), [test_id(1)]);
        *shop.answer.lock().unwrap() = Answer::Passed;
        assert_eq!(round(7, ["a2", "b2"]), [test_id(1)], "a red with unknown reads needs a real retry even on a return to an older green digest");
    }

    /// danger: reached-people: a red from part "source" must be asked a second time alone on another box before anyone hears it, then name the author
    #[test]
    fn source_part_red_is_confirmed_once_alone_before_naming_author() {
        struct ConfirmRecorder {
            parts: Mutex<Option<PartsOutcome>>,
            confirm_answer: Answer,
            confirm_calls: Mutex<Vec<(Vec<TestId>, BTreeSet<String>)>>,
        }
        impl crate::seams::Run for ConfirmRecorder {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                self.run_but(asks, &BTreeSet::new())
            }
            fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
                let tests: Vec<TestId> = asks
                    .iter()
                    .filter_map(|a| match &a.check {
                        Check::Test(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect();
                self.confirm_calls.lock().unwrap().push((tests, not_on.clone()));
                asks.iter()
                    .map(|a| Proof {
                        check: a.check.clone(),
                        place: a.place.clone(),
                        answer: self.confirm_answer.clone(),
                        inputs: Some("r1".into()),
                        runner: "box-b".into(),
                        job: "job-confirm".into(),
                        started_ms: 950,
                        ended_ms: 1000,
                        core_ms: 50, tests_ms: 0 })
                    .collect()
            }
        }
        impl Shop for ConfirmRecorder {
            fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
                unreachable!("source part listed cleanly")
            }
            fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                match self.parts.lock().unwrap().take()? {
                    Ok((listed, proofs)) => {
                        said(proofs);
                        Some(Ok(listed))
                    }
                    Err(why) => Some(Err(why)),
                }
            }
        }

        let source_test = TestId::try_from(["fleetd-source-checks".to_owned(), "suite".to_owned(), "one_copy::no_reader_takes_the_native_task_record_alone_unsaid".to_owned()]).unwrap();
        let clean_test = TestId::try_from(["checks".to_owned(), "(root)".to_owned(), "TestReachCallersMoveRatchet".to_owned()]).unwrap();

        let log_flake = MemLog::default();
        let p1 = seed_head(&log_flake, 1);
        let shop_flake = ConfirmRecorder {
            parts: Mutex::new(Some(Ok((
                vec![
                    Listed { test: source_test.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: clean_test.clone(), reads: Some("r1".into()), danger: false, door: false },
                ],
                vec![
                    test_proof(&source_test, &p1, Answer::Failed, "r1", "box-a"),
                    test_proof(&clean_test, &p1, Answer::Passed, "r1", "box-a"),
                ],
            )))),
            confirm_answer: Answer::Passed,
            confirm_calls: Mutex::default(),
        };
        let standing_flake = Standing::new(parts_conf(), &shop_flake);
        let round_flake = standing_flake.round(&log_flake, &FixedClock(1000)).unwrap();
        assert!(round_flake.reds.is_empty(), "flake passing its second look must not produce a confirmed red");
        let calls_flake = shop_flake.confirm_calls.lock().unwrap();
        assert_eq!(calls_flake.len(), 1, "red must be asked a second time once: {calls_flake:?}");
        assert_eq!(calls_flake[0].0, vec![source_test.clone()], "only the red test is re-asked alone");
        assert!(calls_flake[0].1.contains("box-a"), "second look must avoid first runner box-a: {calls_flake:?}");

        let log_real = MemLog::default();
        let p1_real = seed_head(&log_real, 1);
        let shop_real = ConfirmRecorder {
            parts: Mutex::new(Some(Ok((
                vec![
                    Listed { test: source_test.clone(), reads: Some("r1".into()), danger: false, door: false },
                    Listed { test: clean_test.clone(), reads: Some("r1".into()), danger: false, door: false },
                ],
                vec![
                    test_proof(&source_test, &p1_real, Answer::Failed, "r1", "box-a"),
                    test_proof(&clean_test, &p1_real, Answer::Passed, "r1", "box-a"),
                ],
            )))),
            confirm_answer: Answer::Failed,
            confirm_calls: Mutex::default(),
        };
        let standing_real = Standing::new(parts_conf(), &shop_real);
        let round_real = standing_real.round(&log_real, &FixedClock(1000)).unwrap();
        assert_eq!(round_real.reds.len(), 1, "confirmed Class A fault must produce one red: {:?}", round_real.reds);
        assert_eq!(round_real.reds[0].test, source_test);
        assert_eq!(round_real.reds[0].between.len(), 1);
        assert_eq!(round_real.reds[0].between[0].author, "ann", "confirmed red must identify the landing author");
        let calls_real = shop_real.confirm_calls.lock().unwrap();
        assert_eq!(calls_real.len(), 1);
        assert_eq!(calls_real[0].0, vec![source_test]);
        assert!(calls_real[0].1.contains("box-a"));
    }

    /// danger: lost-data: a round in parts that runs past `until` must keep every paid-for answer (keep=false only on log fault), leave unanswered tests due without false missed/twice, and stop cleanly on log fault
    #[test]
    fn parts_round_past_until_takes_late_answers_and_only_log_fault_returns_false() {
        struct StepClock(AtomicU64);
        impl Time for StepClock {
            fn now_ms(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        struct TwoWaveParts<'a> {
            clock: &'a StepClock,
            waves: Mutex<(u64, Vec<Proof>, Vec<Proof>)>,
            listed: Vec<Listed>,
            keep1: Mutex<Option<bool>>,
            keep2: Mutex<Option<bool>>,
            seen_round_ms: Mutex<Option<u64>>,
            run_calls: AtomicU64,
        }
        impl crate::seams::Run for TwoWaveParts<'_> {
            fn run(&self, _asks: &[Ask]) -> Vec<Proof> {
                self.run_calls.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }
        }
        impl Shop for TwoWaveParts<'_> {
            fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
                unreachable!("parts listed cleanly")
            }
            fn round_parts(&self, _place: &Place, _wall_ms: u64, round_ms: u64, _carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                *self.seen_round_ms.lock().unwrap() = Some(round_ms);
                let (until_ms, wave1, wave2) = self.waves.lock().unwrap().clone();
                let k1 = said(wave1);
                *self.keep1.lock().unwrap() = Some(k1);
                // Advance past `until` while a part is still printing answers before stopping.
                self.clock.0.store(until_ms + 500, Ordering::SeqCst);
                let k2 = said(wave2);
                *self.keep2.lock().unwrap() = Some(k2);
                Some(Ok(self.listed.clone()))
            }
        }

        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2, t3, t4) = (test_id(1), test_id(2), test_id(3), test_id(4));
        let listed = [&t1, &t2, &t3, &t4].map(|t| Listed { test: t.clone(), reads: Some("r1".into()), danger: false, door: false }).to_vec();
        let clock = StepClock(AtomicU64::new(1_000));
        let mut conf = parts_conf();
        conf.round_ms = 500;
        let shop = TwoWaveParts {
            clock: &clock,
            waves: Mutex::new((
                1_500,
                vec![test_proof(&t1, &p1, Answer::Passed, "r1", "box-a"), test_proof(&t2, &p1, Answer::Passed, "r1", "box-a")],
                vec![test_proof(&t3, &p1, Answer::Passed, "r1", "box-b")],
            )),
            listed: listed.clone(),
            keep1: Mutex::new(None),
            keep2: Mutex::new(None),
            seen_round_ms: Mutex::new(None),
            run_calls: AtomicU64::new(0),
        };
        let standing = Standing::new(conf.clone(), &shop);
        let round = standing.pass_with(&log, &clock, false, |_, _, _| {}).unwrap();

        assert_eq!(*shop.seen_round_ms.lock().unwrap(), Some(500), "round_ms must be passed to round_parts");
        assert_eq!(*shop.keep1.lock().unwrap(), Some(true), "wave before until keeps going");
        assert_eq!(*shop.keep2.lock().unwrap(), Some(true), "keep must stay true past until (false only on log fault)");
        assert_eq!(shop.run_calls.load(Ordering::SeqCst), 0, "past until: unanswered tests stay due, not spawned beside");
        assert_eq!(round.due, 1, "only t4 remains due after t1, t2, t3 answered");
        assert_eq!(round.ended.map(|e| (e.asked, e.answered)), Some((4, 3)));
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(t3.clone()))), "late answer t3 must be logged");

        // Second round on the SAME Standing on a new head also ending at `until` must NOT falsely report t4 as `twice` missed.
        let p2 = seed_head(&log, 2);
        clock.0.store(10_000, Ordering::SeqCst);
        *shop.waves.lock().unwrap() = (
            10_500,
            vec![test_proof(&t1, &p2, Answer::Passed, "r1", "box-a"), test_proof(&t2, &p2, Answer::Passed, "r1", "box-a")],
            vec![test_proof(&t3, &p2, Answer::Passed, "r1", "box-b")],
        );
        let round2 = standing.pass_with(&log, &clock, false, |_, _, _| {}).unwrap();
        assert!(round2.twice.is_none(), "tests left unanswered because the round hit until are not missed-twice faults");
        assert_eq!(round2.due, 1, "t4 remains due after round 2 hits until");

        // Log fault still returns keep=false and propagates the fault cleanly.
        struct FailAppendLog {
            inner: MemLog,
            fail_answers: AtomicBool,
        }
        impl Log for FailAppendLog {
            fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
                if self.fail_answers.load(Ordering::SeqCst) && matches!(event, Event::Answered(_)) {
                    return Err(Fault("disk full".into()));
                }
                self.inner.append(at_ms, event)
            }
            fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
                self.inner.after(seq, limit)
            }
        }
        let bad_log = FailAppendLog { inner: MemLog::default(), fail_answers: AtomicBool::new(false) };
        let pb = seed_head(&bad_log.inner, 1);
        bad_log.fail_answers.store(true, Ordering::SeqCst);
        let clock_b = StepClock(AtomicU64::new(1_000));
        let shop_b = TwoWaveParts {
            clock: &clock_b,
            waves: Mutex::new((
                10_000,
                vec![test_proof(&t1, &pb, Answer::Passed, "r1", "box-a")],
                vec![test_proof(&t2, &pb, Answer::Passed, "r1", "box-a")],
            )),
            listed: vec![Listed { test: t1, reads: Some("r1".into()), danger: false, door: false }],
            keep1: Mutex::new(None),
            keep2: Mutex::new(None),
            seen_round_ms: Mutex::new(None),
            run_calls: AtomicU64::new(0),
        };
        let err = Standing::new(conf, &shop_b).pass_with(&bad_log, &clock_b, false, |_, _, _| {}).unwrap_err();
        assert!(err.0.contains("disk full"), "log fault must propagate: {err:?}");
        assert_eq!(*shop_b.keep1.lock().unwrap(), Some(false), "log fault must return keep=false");
    }

    #[test]
    fn carried_excludes_unsafe_passes() {
        let mut conf = parts_conf();
        (conf.keep_ms, conf.guard_ms, conf.reruns) = (1_000_000, 50_000, 1);
        let [t_ok, t_red, t_half, t_unsteady, t_nodig, t_gold, t_gfresh, t_exp, t_1g, t_pre] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map(test_id);
        let listed = [
            (&t_ok, Some("d_ok"), false), (&t_red, Some("d_red"), false), (&t_half, Some("d_half"), false),
            (&t_unsteady, Some("d_u"), false), (&t_nodig, None, false), (&t_gold, Some("d_go"), true),
            (&t_gfresh, Some("d_gf"), true), (&t_exp, Some("d_exp"), false), (&t_1g, Some("d_1g"), false), (&t_pre, Some("d_pre"), false),
        ];
        let now = 2_000_000u64;
        let mk = |t: &TestId, p: &Place, ans: Answer, inp: Option<&str>, end: u64| Proof {
            check: Check::Test(t.clone()), place: p.clone(), answer: ans, inputs: inp.map(Digest::from),
            runner: "a".into(), job: "j".into(), started_ms: end - 10, ended_ms: end, core_ms: 10, tests_ms: 0 };
        let (mut s, mut seq) = (State::default(), 1u64);
        let mut row = |ev: Event| { let e = Entry::new(seq, seq * 10, ev); seq += 1; e };
        let (p1, p2, p3) = (place(1), place(2), place(3));
        let (Event::Landed(l1), Event::Landed(l2), Event::Landed(l3)) = (landed_entry(1, 1, None).event.clone(), landed_entry(2, 2, None).event.clone(), landed_entry(3, 3, None).event.clone()) else { unreachable!() };
        s.read(&[
            row(Event::Landed(l1)),
            row(Event::Listed {
                place: p1.clone(),
                reads: listed.iter().map(|(t, r, _)| ((*t).clone(), r.map(Digest::from))).collect(),
                guards: listed.iter().filter(|(_, _, g)| *g).map(|(t, _, _)| ((*t).clone(), true)).collect(),
                gone: vec![],
            }),
            row(Event::Answered(mk(&t_ok, &p1, Answer::Passed, Some("d_ok"), now - 10_000))),
            row(Event::Answered(mk(&t_red, &p1, Answer::Failed, Some("d_red"), now - 10_000))),
            row(Event::Answered(mk(&t_red, &p1, Answer::Failed, Some("d_red"), now - 9_000))),
            row(Event::Answered(mk(&t_half, &p1, Answer::Failed, Some("d_half"), now - 10_000))),
            row(Event::Answered(mk(&t_unsteady, &p1, Answer::Passed, Some("d_u"), now - 20_000))),
            row(Event::Answered(mk(&t_nodig, &p1, Answer::Passed, None, now - 10_000))),
            row(Event::Answered(mk(&t_gold, &p1, Answer::Passed, Some("d_go"), now - 60_000))),
            row(Event::Answered(mk(&t_gfresh, &p1, Answer::Passed, Some("d_gf"), now - 10_000))),
            row(Event::Answered(mk(&t_exp, &p1, Answer::Passed, Some("d_exp"), now - 1_500_000))),
            row(Event::Answered(mk(&t_1g, &p1, Answer::Failed, Some("d_1g"), now - 20_000))),
            row(Event::Answered(mk(&t_pre, &p1, Answer::Passed, Some("d_pre"), now - 10_000))),
            row(Event::Landed(l2)),
            row(Event::Answered(mk(&t_unsteady, &p2, Answer::Failed, Some("d_u"), now - 15_000))),
            row(Event::Answered(mk(&t_unsteady, &p2, Answer::Passed, Some("d_u"), now - 14_000))),
            row(Event::Answered(mk(&t_1g, &p2, Answer::Passed, Some("d_1g"), now - 10_000))),
        ], conf.reruns);
        let c = s.carried(s.landed.len() - 1, &conf, now, &HashSet::new());
        assert_eq!(c.tests.keys().cloned().collect::<BTreeSet<_>>(), [t_ok.clone(), t_gfresh.clone(), t_pre.clone()].into());
        assert!(c.complete_programs.is_empty());

        s.read(&[row(Event::Landed(l3)), row(Event::Answered(mk(&t_1g, &p3, Answer::Passed, Some("d_1g"), now - 5_000)))], conf.reruns);
        assert_eq!(s.carried(s.landed.len() - 1, &conf, now, &HashSet::new()).tests.get(&t_1g).map(String::as_str), Some("d_1g"));

        let Event::Landed(l_out) = landed_entry(4, 4, Some(ChangeId("c3".into()))).event.clone() else { unreachable!() };
        let p4 = l_out.place.clone();
        s.read(&[row(Event::Landed(l_out))], conf.reruns);
        assert!(s.carried(s.landed.len() - 1, &conf, now, &HashSet::new()).tests.is_empty(), "passes before last_out must not be carried");
        s.read(&[row(Event::Answered(mk(&t_ok, &p4, Answer::Passed, Some("d_ok"), now - 1_000)))], conf.reruns);
        let post = s.carried(s.landed.len() - 1, &conf, now, &HashSet::new());
        assert_eq!(post.tests.keys().cloned().collect::<Vec<_>>(), vec![t_ok]);
    }

    /// danger: reached-people: carried round skips unchanged tests, counts "N passed, M carried", and parses whole green in tally
    #[test]
    fn round_parts_carries_green_and_reports_tally() {
        struct CarryShop { listing: Mutex<Vec<Listed>>, seen: Mutex<Vec<Carried>>, ran: Mutex<Vec<TestId>> }
        impl crate::seams::Run for CarryShop { fn run(&self, _: &[Ask]) -> Vec<Proof> { vec![] } }
        impl Shop for CarryShop {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { unreachable!() }
            fn round_parts(&self, place: &Place, _: u64, _: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                self.seen.lock().unwrap().push(carried.clone());
                let list = self.listing.lock().unwrap().clone();
                let proofs: Vec<Proof> = list.iter().filter(|l| l.reads.as_deref() != carried.tests.get(&l.test).map(String::as_str))
                    .map(|l| { self.ran.lock().unwrap().push(l.test.clone()); test_proof(&l.test, place, Answer::Passed, l.reads.as_deref().unwrap_or(""), "a") }).collect();
                if !proofs.is_empty() { said(proofs); }
                Some(Ok(list))
            }
        }
        let log = MemLog::default();
        seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let shop = CarryShop {
            listing: Mutex::new(vec![Listed { test: t1.clone(), reads: Some("d1".into()), danger: false, door: false }, Listed { test: t2.clone(), reads: Some("d2".into()), danger: false, door: false }]),
            seen: Mutex::default(), ran: Mutex::default(),
        };
        let standing = Standing::new(parts_conf(), &shop);
        assert_eq!(standing.round(&log, &FixedClock(1_000)).unwrap().carried, 0);

        seed_head(&log, 2);
        *shop.listing.lock().unwrap() = vec![Listed { test: t1.clone(), reads: Some("d1".into()), danger: false, door: false }, Listed { test: t2.clone(), reads: Some("d2_new".into()), danger: false, door: false }];
        shop.ran.lock().unwrap().clear();
        let r2 = standing.round(&log, &FixedClock(2_000)).unwrap();
        assert_eq!(*shop.ran.lock().unwrap(), vec![t2]);
        assert_eq!((r2.carried, r2.due), (1, 0));
        let seen = shop.seen.lock().unwrap();
        assert_eq!(seen[1].complete_programs.get(&("app".into(), "suite".into())), Some(&2));
        assert_eq!(seen[1].complete_crates.get("app"), Some(&2));
        let beat = r2.to_string();
        assert!(beat.contains("1 passed, 1 carried, 0 failed"), "{beat}");
        let t = tally(&beat).expect(&beat);
        assert_eq!((t.passed, t.carried, t.failed, t.due, t.whole()), (1, 1, 0, 0, true));
    }

    /// danger: revert: an unanswered retry that renews an expired pass can hide a red that should take a change out.
    #[test]
    fn unanswered_retry_on_same_head_does_not_renew_a_guard() {
        struct Mixed(AtomicU64);
        impl crate::seams::Run for Mixed {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                let now = self.0.load(Ordering::SeqCst);
                asks.iter().map(|a| {
                    let Check::Test(t) = &a.check else { unreachable!() };
                    let mut p = test_proof(t, &a.place, Answer::Passed, "r1", "a");
                    p.ended_ms = now;
                    if (now == 2_000 || now >= 3_001) && *t == test_id(1) {
                        p.answer = Answer::NotAnswered("runner omitted this test".into());
                        p.inputs = None;
                    }
                    p
                }).collect()
            }
        }
        impl Shop for Mixed {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
                Ok([1, 2].map(|n| Listed { test: test_id(n), reads: Some("r1".into()), danger: true, door: false }).to_vec())
            }
        }
        let log = MemLog::default();
        seed_head(&log, 1);
        let shop = Mixed(AtomicU64::new(1_000));
        let standing = Standing::new(Conf { guard_ms: 1_000, ..parts_conf() }, &shop);
        let round = |now| {
            shop.0.store(now, Ordering::SeqCst);
            standing.round(&log, &FixedClock(now)).unwrap()
        };
        assert_eq!(round(1_000).proofs.len(), 2);
        let mixed = round(2_000);
        assert_eq!((mixed.proofs.len(), mixed.no_answer, mixed.due), (2, vec![test_id(1)], 1));
        assert_eq!(standing.held().past[&test_id(1)].pass.as_ref().unwrap().ended_ms, 1_000);
        let retry = round(2_001);
        assert_eq!((retry.proofs.len(), retry.due), (1, 0));
        assert_eq!(retry.proofs[0].check, Check::Test(test_id(1)));

        // Next expiry: a runner that keeps missing gets just one retry, not a busy loop.
        assert_eq!(round(3_001).no_answer, vec![test_id(1)]);
        assert!(round(3_002).twice.is_some());
        let waiting = round(3_003);
        assert_eq!((waiting.proofs.len(), waiting.due), (0, 1));
    }

    /// danger: reached-people: a pass that runs out while the parts run was asked once more in a job of its own, and the head was not whole.
    #[test]
    fn a_pass_that_runs_out_during_the_parts_runs_with_the_next_round() {
        struct Late<'a> { now: &'a AtomicU64, ran: Mutex<usize> }
        impl Time for Late<'_> { fn now_ms(&self) -> u64 { self.now.load(Ordering::SeqCst) } }
        impl crate::seams::Run for Late<'_> { fn run(&self, _: &[Ask]) -> Vec<Proof> { vec![] } }
        impl Shop for Late<'_> {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { unreachable!() }
            fn round_parts(&self, place: &Place, _: u64, _: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                if carried.tests.is_empty() {
                    *self.ran.lock().unwrap() += 1;
                    said(vec![test_proof(&test_id(1), place, Answer::Passed, "d1", "a")]);
                }
                self.now.fetch_add(20_000, Ordering::SeqCst);
                Some(Ok(vec![Listed { test: test_id(1), reads: Some("d1".into()), danger: false, door: false }]))
            }
        }
        let (log, now) = (MemLog::default(), AtomicU64::new(1_000));
        let shop = Late { now: &now, ran: Mutex::default() };
        let standing = Standing::new(parts_conf(), &shop);
        seed_head(&log, 1);
        standing.round(&log, &shop).unwrap();
        // The pass holds until 601 s; the parts of the next head run from 590 s to 610 s.
        now.store(590_000, Ordering::SeqCst);
        seed_head(&log, 2);
        let r = standing.round(&log, &shop).unwrap();
        assert_eq!((r.carried, r.due, *shop.ran.lock().unwrap()), (1, 0, 1));
        seed_head(&log, 3);
        standing.round(&log, &shop).unwrap();
        assert_eq!(*shop.ran.lock().unwrap(), 2, "it held no more when these parts were sent");
    }

    /// danger: reached-people: a test outside the touched crates is left out for ever, or a red found late is searched for over too few landings
    #[test]
    fn a_test_of_an_untouched_crate_waits_for_the_whole_round_and_keeps_its_old_green() {
        // It runs what the runner would: all it was not sent the digest of, and what was sent UNTOUCHED it lists as that.
        struct ByCrate { reads: Mutex<String>, answer: Mutex<Answer>, ran: Mutex<usize>, danger: AtomicBool }
        impl crate::seams::Run for ByCrate {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                asks.iter().map(|a| test_proof(&test_id(1), &a.place, self.answer.lock().unwrap().clone(), &self.reads.lock().unwrap(), "b")).collect()
            }
        }
        impl Shop for ByCrate {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { unreachable!() }
            fn round_parts(&self, place: &Place, _: u64, _: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                let mut reads = self.reads.lock().unwrap().clone();
                match carried.tests.get(&test_id(1)) {
                    Some(sent) if sent == UNTOUCHED || sent == UNTOUCHED_YOUNG => reads = sent.clone(),
                    Some(sent) if *sent == reads => {}
                    _ => {
                        *self.ran.lock().unwrap() += 1;
                        said(vec![test_proof(&test_id(1), place, self.answer.lock().unwrap().clone(), &reads, "a")]);
                    }
                }
                Some(Ok(vec![Listed { test: test_id(1), reads: Some(reads.into()), danger: self.danger.load(Ordering::SeqCst), door: false }]))
            }
        }
        let log = MemLog::default();
        let changed = |n: usize, path: &str, out: Option<&[&str]>| {
            let Event::Landed(mut l) = landed_entry(n as u64, n, out.map(|_| ChangeId("c0".into()))).event.clone() else { unreachable!() };
            l.touched.parts = out.unwrap_or(&["rust", "rust/crates/app", "rust/crates/other"]).iter().map(|p| (*p).to_owned()).collect();
            l.touched.paths = [path.to_string()].into();
            let (place, parts) = (l.place.clone(), l.touched.parts.clone());
            log.append((n as u64) * 10, Event::Landed(l)).unwrap();
            let built = Proof { check: Check::Types(parts), ..test_proof(&test_id(1), &place, Answer::Passed, "r1", "fab") };
            log.append((n as u64) * 10 + 1, Event::Answered(built)).unwrap();
        };
        let shop = ByCrate { reads: Mutex::new("d1".into()), answer: Mutex::new(Answer::Passed), ran: Mutex::default(), danger: AtomicBool::new(false) };
        // H2 passed but did not build. Its digest cannot stand for H1's different one.
        {
            let held = MemLog::default();
            let p1 = seed_head(&held, 1);
            let p2 = land(&held, 2, &["rust/crates/app"]);
            held.append(1000, Event::Answered(test_proof(&test_id(1), &p2, Answer::Passed, "d2", "box-a"))).unwrap();
            let back = Standing::new(Conf { whole_ms: 100_000, ..parts_conf() }, &shop);
            let r = back.round(&held, &FixedClock(1100)).unwrap();
            assert_eq!(r.head.as_ref().unwrap().place.commit, p1.commit);
            assert_eq!((r.unread, r.due), (0, 1), "{r}");
            let again = back.round(&held, &FixedClock(1200)).unwrap();
            assert!(again.ended.is_none());
            assert_eq!(again.due, 1);
            *shop.ran.lock().unwrap() = 0;
        }
        let standing = Standing::new(Conf { whole_ms: 100_000, guard_ms: 50_000, ..parts_conf() }, &shop);
        let listed = |n: usize, at: u64| {
            *shop.reads.lock().unwrap() = format!("d{n}");
            let r = standing.round(&log, &FixedClock(at)).unwrap();
            (*shop.ran.lock().unwrap(), r)
        };
        let round = |n: usize, path: &str, at: u64| {
            changed(n, path, None);
            listed(n, at)
        };
        assert_eq!(round(1, "rust/crates/app/src/lib.rs", 1_000).0, 1);
        // Its crate and then the workspace around the crates: both change it.
        assert_eq!(round(2, "rust/crates/app/src/lib.rs", 2_000).0, 2);
        assert_eq!(round(3, "rust/Cargo.lock", 3_000).0, 3);
        for n in [4, 5] {
            let (ran, r) = round(n, "rust/crates/other/src/lib.rs", n as u64 * 1_000);
            assert_eq!((ran, r.carried, r.unread, r.due), (3, 1, 1, 0));
            let t = tally(&r.to_string()).unwrap();
            assert_eq!((t.unread, t.whole()), (1, false), "{r}");
        }
        *shop.answer.lock().unwrap() = Answer::Failed;
        assert_eq!(round(6, "rust/crates/other/src/lib.rs", 200_000).0, 4, "the whole round");
        let mut clocks = Clocks::default();
        clocks.read(&log.after(0, usize::MAX).unwrap());
        let red = clocks.red(&test_id(1)).unwrap();
        assert_eq!(red.last_green.unwrap().commit, oid(3), "green where it last ran, not where it was left out");
        assert_eq!(red.between.iter().map(|l| l.place.commit.clone()).collect::<Vec<_>>(), [oid(4), oid(5), oid(6)]);
        // One that names a danger is left unread for guard_ms.
        *shop.answer.lock().unwrap() = Answer::Passed;
        shop.danger.store(true, Ordering::SeqCst);
        assert_eq!(round(7, "rust/crates/app/src/lib.rs", 7_000).0, 5);
        for (n, at, want) in [(8, 40_000, (5, 1)), (9, 58_000, (6, 0))] {
            let (ran, r) = round(n, "rust/crates/other/src/lib.rs", at);
            assert_eq!((ran, r.unread), want);
        }

        shop.danger.store(false, Ordering::SeqCst);
        round(10, "rust/crates/app/src/lib.rs", 59_000);
        // After a take-out it is asked where that names its crate, as one that was touched or builds against one, and only there.
        let out = |n: usize, path: &str, parts: &[&str], answer: Answer| {
            *shop.ran.lock().unwrap() = 0;
            *shop.answer.lock().unwrap() = answer;
            changed(n, path, Some(parts));
            let (ran, r) = listed(n, 60_000 + n as u64);
            (ran, r.unread, r.reds.len())
        };
        assert_eq!(out(11, "rust/crates/third/src/lib.rs", &["rust/crates/third"], Answer::Failed), (0, 1, 0));
        for (n, path) in [(12, "rust/crates/other/src/lib.rs"), (14, "rust/crates/app/src/lib.rs")] {
            assert_eq!(out(n, path, &["rust/crates/app"], Answer::Failed), (1, 0, 1), "{path}");
            assert_eq!(out(n + 1, path, &["rust/crates/app"], Answer::Passed), (1, 0, 0), "{path}");
        }

        // Expiry needs no new landing to ask for the missing proof.
        assert_eq!(round(16, "rust/crates/other/src/lib.rs", 61_000).1.unread, 1);
        let quiet = standing.round(&log, &FixedClock(101_000)).unwrap();
        assert_eq!((quiet.unread, quiet.due), (0, 0));
        assert!(quiet.proofs.iter().any(|p| p.place.commit == oid(16) && p.answer == Answer::Passed && p.inputs.as_deref() == Some("d16")));

        // Even if the clock goes back before that pass ended, zero stays off.
        changed(17, "rust/crates/other/src/lib.rs", None);
        *shop.reads.lock().unwrap() = "d17".into();
        let off = Standing::new(parts_conf(), &shop).round(&log, &FixedClock(999)).unwrap();
        assert_eq!(off.unread, 0);
        assert!(off.proofs.iter().any(|p| p.inputs.as_deref() == Some("d17")));
    }

    #[test]
    fn cargo_lock_beside_a_crate_manifest_touches_only_that_crate() {
        struct CountShop { reads: Mutex<String>, ran: Mutex<usize> }
        impl crate::seams::Run for CountShop {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                asks.iter().map(|a| test_proof(&test_id(1), &a.place, Answer::Passed, &self.reads.lock().unwrap(), "b")).collect()
            }
        }
        impl Shop for CountShop {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { unreachable!() }
            fn round_parts(&self, place: &Place, _: u64, _: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                let mut reads = self.reads.lock().unwrap().clone();
                match carried.tests.get(&test_id(1)) {
                    Some(sent) if sent == UNTOUCHED || sent == UNTOUCHED_YOUNG => reads = sent.clone(),
                    Some(sent) if *sent == reads => {}
                    _ => {
                        *self.ran.lock().unwrap() += 1;
                        said(vec![test_proof(&test_id(1), place, Answer::Passed, &reads, "a")]);
                    }
                }
                Some(Ok(vec![Listed { test: test_id(1), reads: Some(reads.into()), danger: false, door: false }]))
            }
        }
        let log = MemLog::default();
        let shop = CountShop { reads: Mutex::new("d1".into()), ran: Mutex::default() };
        let standing = Standing::new(Conf { whole_ms: 100_000, guard_ms: 50_000, ..parts_conf() }, &shop);
        let round = |n: usize, paths: &[&str], at: u64| {
            let Event::Landed(mut l) = landed_entry(n as u64, n, None).event.clone() else { unreachable!() };
            l.touched.parts = ["rust", "rust/crates/app", "rust/crates/other"].iter().map(|p| (*p).to_owned()).collect();
            l.touched.paths = paths.iter().map(|p| (*p).to_owned()).collect();
            let (place, parts) = (l.place.clone(), l.touched.parts.clone());
            log.append((n as u64) * 10, Event::Landed(l)).unwrap();
            let built = Proof { check: Check::Types(parts), ..test_proof(&test_id(1), &place, Answer::Passed, "r1", "fab") };
            log.append((n as u64) * 10 + 1, Event::Answered(built)).unwrap();
            *shop.reads.lock().unwrap() = format!("d{n}");
            let r = standing.round(&log, &FixedClock(at)).unwrap();
            (*shop.ran.lock().unwrap(), r)
        };
        assert_eq!(round(1, &["rust/crates/app/src/lib.rs"], 1_000).0, 1);
        assert_eq!(round(2, &["rust/Cargo.lock", "rust/crates/other/Cargo.toml"], 2_000).0, 1, "lock + other/Cargo.toml must not touch app");
        assert_eq!(round(3, &["rust/Cargo.lock", "rust/crates/app/Cargo.toml"], 3_000).0, 2, "lock + app/Cargo.toml must touch app");
        assert_eq!(round(4, &["rust/Cargo.lock"], 4_000).0, 3, "lock alone still touches all crates");
        assert_eq!(round(5, &["rust/Cargo.lock", "rust/Cargo.toml"], 5_000).0, 4, "lock + workspace Cargo.toml still touches all crates");
    }

    #[test]
    fn tree_reader_left_out_for_young_expires_at_guard_ms_without_sweeping_whole_ms() {
        let t_tree = test_id(1);
        let t_plain = test_id(2);
        struct Two {
            reads: Mutex<String>,
            tree: TestId,
            plain: TestId,
        }
        impl crate::seams::Run for Two {
            fn run(&self, asks: &[Ask]) -> Vec<Proof> {
                let reads = self.reads.lock().unwrap().clone();
                asks.iter()
                    .map(|a| {
                        let Check::Test(t) = &a.check else { unreachable!() };
                        test_proof(t, &a.place, Answer::Passed, &reads, "b")
                    })
                    .collect()
            }
        }
        impl Shop for Two {
            fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { unreachable!() }
            fn round_parts(&self, place: &Place, _: u64, _: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                let reads = self.reads.lock().unwrap().clone();
                let mut out = Vec::new();
                for (t, is_tree) in [(&self.tree, true), (&self.plain, false)] {
                    let sent = carried.tests.get(t).map(String::as_str);
                    let listed_reads = match (is_tree, sent) {
                        (true, Some(UNTOUCHED_YOUNG)) => UNTOUCHED_YOUNG.to_owned(),
                        (false, Some(UNTOUCHED | UNTOUCHED_YOUNG)) => UNTOUCHED.to_owned(),
                        (_, Some(s)) if s == reads => reads.clone(),
                        _ => {
                            said(vec![test_proof(t, place, Answer::Passed, &reads, "a")]);
                            reads.clone()
                        }
                    };
                    out.push(Listed { test: t.clone(), reads: Some(listed_reads.into()), danger: false, door: false });
                }
                Some(Ok(out))
            }
        }
        let log = MemLog::default();
        let land_path = |n: usize, path: &str| {
            let Event::Landed(mut l) = landed_entry(n as u64, n, None).event.clone() else { unreachable!() };
            l.touched.parts = ["rust", "rust/crates/app", "rust/crates/other"].map(String::from).into();
            l.touched.paths = [path.to_string()].into();
            let (place, parts) = (l.place.clone(), l.touched.parts.clone());
            log.append((n as u64) * 10, Event::Landed(l)).unwrap();
            let built = Proof { check: Check::Types(parts), ..test_proof(&t_tree, &place, Answer::Passed, "r1", "fab") };
            log.append((n as u64) * 10 + 1, Event::Answered(built)).unwrap();
        };
        let shop = Two { reads: Mutex::new("d1".into()), tree: t_tree.clone(), plain: t_plain.clone() };
        let standing = Standing::new(Conf { whole_ms: 100_000, guard_ms: 50_000, ..parts_conf() }, &shop);
        land_path(1, "rust/crates/app/src/lib.rs");
        standing.round(&log, &FixedClock(1_000)).unwrap();

        // Untouched landing while both passes are younger than guard_ms (ended_ms=1_000): both left out, log records "*".
        land_path(2, "rust/crates/other/src/lib.rs");
        *shop.reads.lock().unwrap() = "d2".into();
        let r2 = standing.round(&log, &FixedClock(10_000)).unwrap();
        assert_eq!((r2.unread, r2.due), (2, 0));
        let listed_reads: Vec<_> = log
            .after(0, usize::MAX)
            .unwrap()
            .into_iter()
            .filter_map(|e| match &e.event { Event::Listed { reads, .. } => Some(reads.clone()), _ => None })
            .flatten()
            .collect();
        assert!(!listed_reads.iter().any(|(_, r)| r.as_deref() == Some(UNTOUCHED_YOUNG)), "log must record UNTOUCHED, not UNTOUCHED_YOUNG");

        // Quiet main past guard_ms (51_000) but before whole_ms (101_000): tree reader expires and runs, plain stays kept.
        let at_guard = standing.round(&log, &FixedClock(52_000)).unwrap();
        assert!(at_guard.proofs.iter().any(|p| p.check == Check::Test(t_tree.clone()) && p.place.commit == oid(2)));
        assert!(!at_guard.proofs.iter().any(|p| p.check == Check::Test(t_plain.clone())));
        assert_eq!((at_guard.unread, at_guard.due), (1, 0));

        // Quiet main at whole_ms (101_000): plain test now expires and runs too.
        let at_whole = standing.round(&log, &FixedClock(101_000)).unwrap();
        assert!(at_whole.proofs.iter().any(|p| p.check == Check::Test(t_plain.clone()) && p.place.commit == oid(2)));
        assert_eq!((at_whole.unread, at_whole.due), (0, 0));

        // Both once took a change out: the tree reader is asked at every head, the plain one rests for guard_ms and no longer.
        for test in [&t_tree, &t_plain] {
            log.append(101_001, Event::Answered(Proof { ended_ms: 101_001, ..test_proof(test, &place(2), Answer::Passed, "d2", "a") })).unwrap();
            log.append(101_001, Event::TakenOut { change: ChangeId("c9".into()), commit: oid(9), because: Because::Test(test.clone()), reds: vec![] }).unwrap();
        }
        land_path(3, "rust/crates/other/src/lib.rs");
        *shop.reads.lock().unwrap() = "d3".into();
        let ran = |at: u64| {
            let r = standing.round(&log, &FixedClock(at)).unwrap();
            [&t_tree, &t_plain].map(|t| r.proofs.iter().any(|p| p.check == Check::Test(t.clone())))
        };
        assert_eq!(ran(102_000), [true, false]);
        assert!(!ran(150_000)[1], "still inside guard_ms");
        assert!(ran(152_000)[1], "past guard_ms, long before whole_ms");
    }

    #[test]
    fn a_take_out_ends_the_passes_of_the_parts_it_names() {
        let left = |whole_ms: u64, path: &str, parts: &[&str]| {
            let mut s = State::default();
            for (n, paths, parts) in [(1, &["rust/crates/dep/a.rs"], &["rust/crates/app", "rust/crates/dep", "rust/crates/far"][..]), (2, &[path], parts)] {
                let Event::Landed(mut l) = landed_entry(n, n as usize, (n == 2).then(|| ChangeId("c1".into()))).event.clone() else { unreachable!() };
                l.touched.parts = parts.iter().map(|p| (*p).to_owned()).collect();
                l.touched.paths = paths.iter().map(|p| (*p).to_owned()).collect();
                s.read(&[Entry::new(n, n, Event::Landed(l))], 1);
                for part in ["app", "dep", "far", "go"].iter().filter(|_| n == 1) {
                    let test = TestId::try_from([part, "suite", "t"].map(String::from)).unwrap();
                    s.answer_at(0, &test_proof(&test, &place(1), Answer::Passed, "d1", "a"), 1);
                }
            }
            let carried = s.carried(1, &Conf { whole_ms, ..parts_conf() }, 1_000, &HashSet::new());
            carried.tests.keys().map(|t| t.part().to_owned()).collect::<Vec<_>>().join(" ")
        };
        let dep = "rust/crates/dep/a.rs";
        assert_eq!(left(100_000, dep, &["rust/crates/app", "rust/crates/dep"]), "far go");
        assert_eq!(left(100_000, "go/main.go", &["go"]), "app dep far", "what is of no crate goes by the files in none");
        assert_eq!(left(100_000, dep, &[]), "", "one that does not say its parts may be in any");
        assert_eq!(left(0, dep, &["rust/crates/dep"]), "");
    }

    /// danger: release: a test wrongly left out hides a bad change that then ships. And a landing after the head is not in the tree the
    /// round tests: it must not make the head ask what nothing up to it touched.
    #[test]
    fn a_landing_after_the_head_touches_nothing_at_the_head() {
        const APP: &str = "rust/crates/app";
        const OTHER: &str = "rust/crates/other";
        let conf = Conf { whole_ms: 100_000, ..parts_conf() };
        let land = |s: &mut State, n: usize, path: Option<&str>, parts: &[&str], take_out: bool| {
            let Event::Landed(mut l) = landed_entry(n as u64, n, take_out.then(|| ChangeId("c1".into()))).event.clone() else { unreachable!() };
            l.touched.parts = parts.iter().map(|p| (*p).to_owned()).collect();
            l.touched.paths = path.map(str::to_owned).into_iter().collect();
            s.read(&[Entry::new(n as u64, n as u64, Event::Landed(l))], 1);
        };
        // What the runner is sent for the one test of app at the head that is landing `head`, after a pass at landing `pass`.
        let sent = |s: &State, head: usize| s.carried(head - 1, &conf, 1_000, &HashSet::new()).tests.get(&test_id(1)).map(|w| if w.starts_with(UNTOUCHED) { UNTOUCHED.to_owned() } else { w.clone() });
        let passed = |s: &mut State, pass: usize| s.answer_at(pass - 1, &test_proof(&test_id(1), &place(pass), Answer::Passed, "d1", "a"), 1);
        let (left, asked) = (Some(UNTOUCHED.to_owned()), Some("d1".to_owned()));
        let start = || {
            let mut s = State::default();
            land(&mut s, 1, Some("rust/crates/app/src/lib.rs"), &[APP, OTHER], false);
            passed(&mut s, 1);
            land(&mut s, 2, Some("rust/crates/other/src/lib.rs"), &[OTHER], false);
            s
        };
        // Changes of the crate after the head, one of them of a landing that does not say its paths.
        for path in [Some("rust/crates/app/src/lib.rs"), None] {
            let mut s = start();
            land(&mut s, 3, path, &[APP], false);
            land(&mut s, 4, path, &[APP], false);
            assert_eq!(sent(&s, 2), left, "{path:?}: not in the tested tree");
            assert_eq!(sent(&s, 3), asked, "{path:?}: the next head holds it");
            assert_eq!(sent(&s, 4), asked, "{path:?}");
        }
        // A take-out after the head ends nothing there; the head that holds it, and every one after, asks.
        let mut s = start();
        land(&mut s, 3, Some("rust/crates/app/src/lib.rs"), &[APP], true);
        assert_eq!(sent(&s, 2), left, "the take-out is not in the tested tree");
        assert_eq!(sent(&s, 3), None, "a take-out ends the pass");
        // One at or before the head still ends it, also with a later one after the head.
        land(&mut s, 4, Some("rust/crates/app/src/lib.rs"), &[APP], true);
        assert_eq!(sent(&s, 3), None);
        // A pass further down main than the head is not left out unseen.
        let mut s = start();
        land(&mut s, 3, Some("rust/crates/other/src/lib.rs"), &[OTHER], false);
        passed(&mut s, 3);
        assert_eq!(sent(&s, 2), asked);
    }

    fn land(log: &MemLog, n: usize, parts: &[&str]) -> Place {
        let Event::Landed(mut l) = landed_entry(n as u64, n, None).event.clone() else { unreachable!() };
        l.touched.parts = parts.iter().map(|p| (*p).to_string()).collect();
        let place = l.place.clone();
        log.append((n as u64) * 10, Event::Landed(l)).unwrap();
        place
    }

    fn types_said(log: &MemLog, place: &Place, answer: Answer) {
        let proof = Proof { check: Check::Types([".".into(), "rule:x".into()].into()), ..test_proof(&test_id(1), place, answer, "r1", "fab") };
        log.append(100, Event::Answered(proof)).unwrap();
    }

    /// danger: reached-people: a project with no type check had one landing with a part of its own, its check answered "no command", and
    /// no landing after it was ever tested behind main
    #[test]
    fn a_type_check_nobody_has_holds_no_head_back() {
        let log = MemLog::default();
        land(&log, 1, &["."]);
        let p2 = land(&log, 2, &[".", "rule:x"]);
        types_said(&log, &p2, Answer::NotAnswered(crate::far::NO_COMMAND.into()));
        let p3 = land(&log, 3, &["."]);
        let shop = CutParts { told: vec![], list: vec![Listed { test: test_id(1), reads: Some("r1".into()), danger: false, door: false }] };
        let round = Standing::new(parts_conf(), &shop).round(&log, &FixedClock(1000)).unwrap();
        assert_eq!(round.head.map(|h| h.place.commit), Some(p3.commit), "the newest landing is the one to test");
        let mut builds = crate::joined::Builds::default();
        builds.follow(&log).unwrap();
        assert!(builds.owes().is_none(), "nobody is asked for a check there is no command for: {:?}", builds.owes());
    }

    /// danger: reached-people: while main does not build, what was answered further down main was asked again on the head before it every round
    #[test]
    fn a_head_held_back_asks_nothing_answered_further_down_and_says_so() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let p2 = land(&log, 2, &["app"]);
        log.append(200, Event::Answered(test_proof(&test_id(1), &p2, Answer::Passed, "r1", "box-a"))).unwrap();
        let listed = |n| Listed { test: test_id(n), reads: Some("r1".into()), danger: false, door: false };
        let shop = CutParts { told: vec![], list: vec![listed(1), listed(2)] };
        let round = Standing::new(parts_conf(), &shop).round(&log, &FixedClock(1000)).unwrap();
        assert_eq!(round.head.as_ref().map(|h| &h.place.commit), Some(&p1.commit));
        assert_eq!(round.ended.map(|e| e.asked), Some(1), "only the one nobody answered further down");
        assert_eq!(round.due, 1, "the other has no answer here: this head is not wholly green");
        let did = round.to_string();
        assert!(did.contains("; landed after it and not built: 1"), "{did}");
        assert_eq!(tally(&did).map(|t| t.head), Some(p1.commit), "and the line still reads back: {did}");
    }
}
