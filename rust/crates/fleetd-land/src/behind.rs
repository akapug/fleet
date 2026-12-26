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
use crate::kinds::{Answer, Check, Fault, Landed, Oid, Place, Proof, TestId};
use crate::log::{Ended, Entry, Event, LandedRef, Log};
use crate::words;
use crate::seams::{Ask, For, Listed, Red, Shop, Time};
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
    /// Tests with no answer on this head when the round ended. One that said both red and green there has answered.
    pub due: usize,
    /// Tests that skip themselves on this head. They are asked again when something lands in their part.
    pub skipped: usize,
    /// How many tests it asked, a second look at a red not counted, and how many of them were answered.
    pub ended: Option<Ended>,
    /// NO VERDICT: so many were asked, not one was answered, and why. Nothing is written of them one by one.
    pub silent: Option<(usize, String)>,
    /// The tests this round asked and got no answer of, in the order asked.
    pub no_answer: Vec<TestId>,
    /// Those whose job said nothing of them for the second round in a row: told like a red, once.
    pub twice: Option<words::NoAnswer>,
    /// Those that passed alone and took far longer than before: told like a red, once. Nothing goes out for them.
    pub slower: Vec<words::Slower>,
}

impl fmt::Display for Round {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
        write!(f, "head {head}: {green} passed, {red} failed, {none} not answered in {} core s; {} due, {} late, {} red twice, {} failed once", core_ms / 1000, self.due, self.late.len(), self.reds.len(), once.len())?;
        if self.skipped > 0 { write!(f, ", {} skipped by themselves", self.skipped)? }
        if self.no_answer.is_empty() { Ok(()) } else { write!(f, "{NO_ANSWER_FROM}{}", words::first_tests(&self.no_answer[..self.no_answer.len().min(words::NAMED_TESTS)], self.no_answer.len())) }
    }
}

/// What a round's beat says of its head, read back from its words ([`Round`]'s own): the commit it ran
/// on and the counts it ended with. None for a beat that is no ended round's word — a step still at it
/// ("still ..."), a round that could not be ("no round: ..."), one that got no answer ("NO ANSWER: ..."),
/// or a round of no head ("head none: ...").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    pub head: Oid,
    pub passed: u64,
    pub failed: u64,
    pub unanswered: u64,
    pub due: u64,
    pub late: u64,
    pub red: u64,
    pub skipped: u64,
}

impl Tally {
    /// Whether the round left nothing out: every test it asked answered, nothing due, late or skipped,
    /// and no red. The word `fleet land heads --whole-green` reads of a head's last round.
    pub fn whole(&self) -> bool {
        self.due == 0 && self.late == 0 && self.unanswered == 0 && self.red == 0 && self.skipped == 0
    }
}

/// The counts of a beat's `did`, when it is an ended round's own word ([`Round`]'s display). Anything
/// else a beat may say — still asking, no round, no answer — is not a tally.
pub fn tally(did: &str) -> Option<Tally> {
    let rest = did.strip_prefix("head ")?;
    let rest = rest.split_once(NO_ANSWER_FROM).map_or(rest, |(counts, _)| counts);
    let (head, counts) = rest.split_once(": ")?;
    let head = Oid::try_from(head.to_owned()).ok()?;
    let (asked, end) = counts.split_once("; ")?;
    let mut asked = asked.split(", ");
    let passed: u64 = asked.next()?.strip_suffix(" passed")?.parse().ok()?;
    let failed: u64 = asked.next()?.strip_suffix(" failed")?.parse().ok()?;
    let (unanswered, core) = asked.next()?.split_once(" not answered in ")?;
    let unanswered: u64 = unanswered.parse().ok()?;
    let _: u64 = core.strip_suffix(" core s")?.parse().ok()?;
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
    let skipped = match end.next() {
        Some(s) => s.strip_suffix(" skipped by themselves")?.parse().ok()?,
        None => 0,
    };
    if end.next().is_some() {
        return None;
    }
    Some(Tally { head, passed, failed, unanswered, due, late, red, skipped })
}

/// Compact record of the last standing pass for one test (avoids retaining a full `Proof` per test).
#[derive(Debug, Clone)]
struct PassMark {
    commit: Oid,
    tree: Oid,
    inputs: Option<String>,
    ended_ms: u64,
}

/// What the log says of one test beyond its clock.
#[derive(Debug, Default)]
struct Past {
    /// The last pass that stands.
    pass: Option<PassMark>,
    /// Where the last red that counts was seen, and what the test read there when it first failed.
    red: Option<(Option<String>, Oid)>,
    failed: Option<(Option<String>, Oid)>,
    /// Distinct commits on main where this test had a confirmed non-unsteady red.
    confirmed_reds: HashSet<Oid>,
    core_ms: u64,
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
    /// The listing before had no such test, and a landing since touched its part: asked before all others, so that one that
    /// was never green is known at once.
    born: bool,
}

/// A test is told as far slower when it takes over SLOWER_MS alone and over SLOWER_TIMES what it took.
const SLOWER_MS: u64 = 60_000;
const SLOWER_TIMES: u64 = 10;

/// What a test last took alone. One slow run can be a box that was full or built cold: it is told when the next is slow too.
enum Timed {
    /// And the landing it passed on.
    Quick { ms: u64, at: usize },
    /// What it took before, and the landing of its last quicker pass.
    Once { was_ms: u64, from: usize },
    Told,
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
    past: HashMap<TestId, Past>,
    /// Single-test answers that came before the row of their commit, keyed by commit for O(1) drain.
    early: HashMap<Oid, Vec<Proof>>,
    early_order: VecDeque<Oid>,
    clocks: Clocks,
    builds: Builds,
    due: BTreeMap<TestId, Due>,
    /// The tests of the listed head. One that is gone from main is red no more.
    names: HashSet<TestId>,
    /// The passes that count on the listed head: until when, and whether the test guards a danger.
    kept: HashMap<TestId, (u64, bool)>,
    /// The head the listing is of.
    listed: Option<Oid>,
    /// The head of the last listing in the log, whoever made it.
    was_listed: Option<Oid>,
    /// By test: in how many rounds in a row that asked it its job said nothing of it.
    missed: HashMap<TestId, u32>,
    /// Of the answers timed alone, as this process heard them: the log does not say which those were.
    timed: HashMap<TestId, Timed>,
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
    /// One test far slower once: it goes in a job of its own, and its answer says how long it takes alone.
    slow: bool,
}

#[derive(Default)]
struct Out {
    /// In the order they came.
    pending: VecDeque<Look>,
    /// Every test that waits for a second look or is at one.
    tests: HashSet<TestId>,
    /// Answers of looks that the next round counts.
    back: Vec<Proof>,
    /// Those of the tests that were asked alone because they were slow.
    timed: Vec<Proof>,
    fault: Option<Fault>,
    closed: bool,
}

impl Out {
    /// Puts one test with those that wait and are to be asked alike.
    fn wait(&mut self, place: &Place, test: TestId, not_on: String, first: bool) {
        match self.pending.iter_mut().find(|l| !l.slow && l.first == first && l.not_on == not_on && l.place == *place) {
            Some(look) => look.tests.push(test),
            None => self.pending.push_back(Look { not_on, place: place.clone(), tests: vec![test], first, slow: false }),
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

    /// Takes in one that was far slower: asked once more by itself and elsewhere, as a red is.
    fn alone(&self, place: &Place, test: TestId, not_on: String) {
        let mut out = self.held();
        if !out.closed && out.tests.insert(test.clone()) {
            out.pending.push_back(Look { not_on, place: place.clone(), tests: vec![test], first: false, slow: true });
            self.changed.notify_all();
        }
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
        let mut here = self.here.take().filter(|h| h.0 == p.place.commit).unwrap_or((p.place.commit.clone(), 0, 0, 0));
        match p.answer {
            Answer::Passed => here.1 += 1,
            Answer::Failed => {
                here.2 += 1;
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
            }
            (1.., 0) => {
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

    fn read_passed(&mut self, place: &Place, inputs: &Option<String>, ended_ms: u64, core_ms: u64) {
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
            }
            (1.., 0) => {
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

    fn answer_passed_at(&mut self, at: usize, test: &TestId, place: &Place, inputs: &Option<String>, ended_ms: u64, core_ms: u64) {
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
                    if l.undoes.is_some() {
                        self.last_out = Some(at);
                    }
                    self.landed.push((e.at_ms, LandedRef::from_entry(e).expect("Event::Landed")));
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
                Event::Listed { place, .. } => self.was_listed = Some(place.commit.clone()),
                Event::Answered(p) if matches!(p.check, Check::Test(_)) => {
                    if let Some(&at) = self.landed_at.get(&p.place.commit) {
                        self.answer_at(at, p, reruns);
                    } else {
                        // Not on main, or not yet. Until it is, it says nothing about main.
                        self.push_early(&p.place.commit, [p.clone()]);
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
            let same = |i: &Option<String>| i.is_some() && *i == l.reads;
            // A red whose reads did not change is still that red, until a change has gone out: what it reads need not say all.
            if past.and_then(|p| p.red.as_ref()).is_some_and(|(i, at)| same(i) && last_out.is_none_or(|out| self.landed_at.get(at).is_some_and(|&red| red >= out))) {
                continue;
            }
            let mut by_clock = false;
            let since_ms = match pass {
                Some(p) if !past.is_some_and(|p| p.half_red(conf.reruns)) && (p.tree == head.place.tree || same(&p.inputs)) => {
                    let until = p.ended_ms.saturating_add(conf.keep(l.danger));
                    if until > now_ms {
                        self.kept.insert(l.test, (until, l.danger));
                        continue;
                    }
                    by_clock = l.danger;
                    until
                }
                // After a restart the last pass is the only thing known: the age is counted from there.
                Some(p) if before.is_none() => p.ended_ms,
                _ => landed_ms,
            };
            let was = was.get(&l.test);
            let since_ms = was.map_or(since_ms, |d| d.since_ms.min(since_ms));
            let chosen = chosen.get(&l.test).copied().into_iter().chain(was.and_then(|d| d.chosen)).min();
            let born = was.is_some_and(|d| d.born) || brought(&l.test);
            self.due.insert(l.test, Due { since_ms, danger: l.danger, by_clock, chosen, born });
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
            if self.skips(test) {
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
}

impl<S: Shop> Standing<S> {
    pub fn new(conf: Conf, shop: S) -> Self {
        Self { conf, shop, rounds: AtomicU64::new(0), said: Mutex::default(), state: Mutex::default(), looks: Looks::default() }
    }

    fn held(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One round on the newest head: list it if it is new, ask the best due tests, ask the reds again, write it all
    /// down, and wait for all of it. A round says in the log what it did, one that did nothing or failed too.
    pub fn round(&self, log: &dyn Log, time: &dyn Time) -> Result<Round, Fault> {
        self.beside(log, time, || self.tell(log, time, |_, _, _| {}, true))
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
    /// round, the head it ran on, and the proofs it got.
    pub fn pass(&self, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof])) -> Result<Round, Fault> {
        self.tell(log, time, on_each, false)
    }

    fn tell(&self, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof]), wait: bool) -> Result<Round, Fault> {
        let n = self.rounds.fetch_add(1, Ordering::SeqCst) + 1;
        let went = self.go(n, log, time, on_each, wait);
        let did = match &went {
            Ok(r) => r.to_string(),
            Err(Fault(why)) => format!("{NO_ROUND}: {why}"),
        };
        let now_ms = time.now_ms();
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        // The same word again is written once in beat_ms, so that a quiet night does not fill the log.
        if said.1 != did || now_ms.saturating_sub(said.0) >= self.conf.beat_ms {
            log.append(now_ms, Event::Beat { part: PART.into(), round: n, did: did.clone(), ended: went.as_ref().ok().and_then(|r| r.ended) })?;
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
                    if look.slow { out.timed.extend(got) } else { out.back.extend(got) }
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

    fn go(&self, n: u64, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof]), wait: bool) -> Result<Round, Fault> {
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
        let until = time.now_ms().saturating_add(conf.round_ms);
        let mut part_proofs: Vec<Proof> = Vec::new();
        let mut answered_in_parts: HashSet<TestId> = HashSet::new();
        let mut used_parts = false;
        let mut held_in_parts: Vec<Proof> = Vec::new();
        if s.listed.as_ref() != Some(&head.place.commit) {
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
                    (st.fault.is_none() && time.now_ms() < until, st.fault.is_some())
                };
                if faulted {
                    self.looks.close();
                }
                self.looks.push(place, again);
                keep
            };
            let ran = self.at(n, log, time, part_so_far, || self.shop.round_parts(&head.place, conf.wall_ms, &said_parts));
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
                            did: format!("parts listing incomplete on {} ({why}); falling back to list then ask", head.place.commit),
                            ended: None,
                        },
                    )?;
                }
                Some(Ok(raw_listing)) => {
                    let mut seen_listed: HashSet<TestId> = HashSet::with_capacity(raw_listing.len());
                    let listing: Vec<Listed> = raw_listing.into_iter().filter(|l| seen_listed.insert(l.test.clone())).collect();
                    let new = |l: &&Listed| s.clocks.reads(&l.test) != Some(&l.reads);
                    let reads: Vec<_> = listing.iter().filter(new).map(|l| (l.test.clone(), l.reads.clone())).collect();
                    let guards = listing.iter().filter(|l| s.clocks.guards(&l.test) != l.danger).map(|l| (l.test.clone(), l.danger)).collect();
                    let here: HashSet<&TestId> = listing.iter().map(|l| &l.test).collect();
                    let mut gone: Vec<TestId> = s.clocks.listed().filter(|t| !here.contains(*t)).cloned().collect();
                    gone.sort();
                    log.append(time.now_ms(), Event::Listed { place: head.place.clone(), reads, guards, gone })?;
                    s.list(&head, listing, conf, time.now_ms());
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
        s.expire(conf, time.now_ms());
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
        if used_parts && time.now_ms() < until {
            self.looks.ask(place, asks.iter().filter_map(|a| test_of(&a.check)));
        }
        if !asks.is_empty() && !used_parts {
            let so_far = || {
                let done = done.lock().unwrap_or_else(PoisonError::into_inner);
                format!("asking {} tests on {}, {} answered so far", asks.len(), place.commit, done.proofs.iter().filter(|p| answered(p)).count())
            };
            self.at(n, log, time, so_far, || {
                let said = |some: Vec<Proof>| {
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
            Some(part) if used_parts => asks.iter().filter_map(|a| test_of(&a.check)).chain(still_out).filter(|t| !heard.contains(t)).map(|t| Proof {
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
        // Before the log is read again: what each test took before is still what stands here.
        let alone = |p: &Proof| self.shop.timed_alone(p);
        let (mut slower, once) = s.slower(&proofs, alone, false);
        once.into_iter().for_each(|(test, on)| self.looks.alone(place, test, on));
        on_each(&s.clocks, &head, &proofs);
        // The reds once more, on the side. Who does not wait gets their answers in a later round.
        let until = time.now_ms().saturating_add(conf.round_ms);
        loop {
            s.catch_up(log, conf.reruns)?;
            self.looks.push(place, s.doubts(&place.commit, conf.reruns).into_iter().map(|t| (t, String::new())));
            if wait {
                self.at(n, log, time, || "asking reds once more".into(), || self.looks.idle());
            }
            let (back, timed, fault) = {
                let mut out = self.looks.held();
                (std::mem::take(&mut out.back), std::mem::take(&mut out.timed), out.fault.take())
            };
            fault.map_or(Ok(()), Err)?;
            slower.extend(s.slower(&timed, alone, true).0);
            proofs.extend(timed);
            let more = wait && !back.is_empty() && time.now_ms() < until;
            proofs.extend(back);
            if !more {
                break;
            }
        }
        s.catch_up(log, conf.reruns)?;
        s.settle(&head, &proofs, conf);
        let now_ms = time.now_ms();
        let late = s.open(&place.commit).map(|(t, d)| Late { test: t.clone(), age_ms: now_ms.saturating_sub(d.since_ms) }).filter(|l| l.age_ms > conf.longest_age_ms).collect();
        Ok(Round { proofs, reds: s.reds(), late, due: s.open(&place.commit).count(), skipped: s.due.keys().filter(|t| s.skips(t)).count(), head: Some(head), ended, silent: None, no_answer, twice, slower })
    }
}

impl State {
    /// Whom to name, and whom to ask alone, each with the box not to ask it on. Only an answer asked so (`by_itself`) names one.
    fn slower(&mut self, proofs: &[Proof], alone: impl Fn(&Proof) -> bool, by_itself: bool) -> (Vec<words::Slower>, Vec<(TestId, String)>) {
        let (mut out, mut ask) = (Vec::new(), Vec::new());
        for p in proofs {
            let Check::Test(test) = &p.check else { continue };
            if p.answer != Answer::Passed || p.core_ms == 0 || !alone(p) {
                continue;
            }
            let Some(&to) = self.landed_at.get(&p.place.commit) else { continue };
            let over = |was_ms: u64| p.core_ms > SLOWER_MS && p.core_ms > was_ms.saturating_mul(SLOWER_TIMES);
            let next = match self.timed.get(test) {
                Some(&Timed::Once { was_ms, from }) if over(was_ms) && by_itself => {
                    let since = self.landed[from + 1..=to].iter().map(|(_, l)| (l.change.clone(), l.author.clone())).collect();
                    let (since, earlier) = words::last_ten(since);
                    out.push(words::Slower { test: test.clone(), was_ms, now_ms: p.core_ms, job: p.job.clone(), since, earlier });
                    Timed::Told
                }
                Some(&Timed::Once { was_ms, .. }) if over(was_ms) => {
                    ask.push((test.clone(), p.runner.clone()));
                    continue;
                }
                // On the commit of the quick pass no landing made it slow.
                Some(&Timed::Quick { ms, at }) if over(ms) => {
                    if at >= to {
                        continue;
                    }
                    ask.push((test.clone(), p.runner.clone()));
                    Timed::Once { was_ms: ms, from: at }
                }
                // A program's average over the minute is no quick answer of a test that was told.
                Some(Timed::Told) if p.core_ms > SLOWER_MS => continue,
                _ => Timed::Quick { ms: p.core_ms, at: to },
            };
            self.timed.insert(test.clone(), next);
        }
        (out, ask)
    }

    fn catch_up(&mut self, log: &dyn Log, reruns: u32) -> Result<(), Fault> {
        loop {
            let rows = log.after(self.read_to, PAGE)?;
            if rows.is_empty() {
                return Ok(());
            }
            self.read(&rows, reruns);
        }
    }

    /// Passes whose time is over are due again; with the first of them go those whose time ends soon, so that one asking
    /// serves them all.
    fn expire(&mut self, conf: &Conf, now_ms: u64) {
        for guards in [true, false] {
            if !self.kept.values().any(|(until, danger)| *danger == guards && *until <= now_ms) {
                continue;
            }
            let soon = now_ms.saturating_add(conf.keep(guards) / 10);
            let over: Vec<(TestId, u64)> = self.kept.iter().filter(|(_, k)| k.1 == guards && k.0 <= soon).map(|(t, k)| (t.clone(), k.0)).collect();
            for (test, until) in over {
                self.kept.remove(&test);
                self.due.insert(test, Due { since_ms: until.min(now_ms), danger: guards, by_clock: guards, chosen: None, born: false });
            }
        }
    }

    /// A red seen once by another part, on a test that was not due here, is due now.
    fn doubt(&mut self, reruns: u32, now_ms: u64) {
        for (t, _) in self.past.iter().filter(|(t, p)| p.half_red(reruns) && self.names.contains(*t)) {
            self.due.entry(t.clone()).or_insert(Due { since_ms: now_ms, danger: false, by_clock: false, chosen: Some(0), born: false });
        }
    }

    fn doubts(&self, commit: &Oid, reruns: u32) -> Vec<TestId> {
        self.due.keys().filter(|t| self.past.get(*t).is_some_and(|p| p.in_doubt(commit, reruns))).cloned().collect()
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

    /// The due tests that have not answered on this head.
    fn open<'a>(&'a self, commit: &'a Oid) -> impl Iterator<Item = (&'a TestId, &'a Due)> {
        self.due.iter().filter(move |(t, _)| !self.skips(t) && !self.past.get(*t).is_some_and(|p| p.unsteady_at(commit)))
    }

    /// Takes the answered tests off the due list: a pass on this head, or a red that counts.
    fn settle(&mut self, head: &Landed, proofs: &[Proof], conf: &Conf) {
        for p in proofs {
            let Check::Test(t) = &p.check else { continue };
            let Some(past) = self.past.get(t) else { continue };
            if past.pass.as_ref().is_some_and(|q| q.commit == head.place.commit) {
                let danger = self.due.remove(t).is_some_and(|d| d.danger);
                self.kept.insert(t.clone(), (p.ended_ms.saturating_add(conf.keep(danger)), danger));
            } else if past.red.as_ref().is_some_and(|r| r.1 == head.place.commit) {
                self.due.remove(t);
            } else if let Some(d) = self.due.get_mut(t) {
                // The clock has asked; from here on it waits like any other.
                d.by_clock = false;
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

    /// danger: stuck: on a new head the cure of a red waits behind every test that merely came due
    #[test]
    fn a_red_test_is_asked_first_on_a_new_head() {
        let conf: Conf = serde_json::from_value(serde_json::json!({
            "cores": 2, "round_ms": 100, "longest_age_ms": 500, "keep_ms": 1000, "guard_ms": 1000, "reruns": 1, "wall_ms": 100,
            "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 10
        }))
        .unwrap();
        let mut s = State::default();
        let due = |since_ms| Due { since_ms, danger: false, by_clock: false, chosen: None, born: false };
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
                    core_ms: 1,
                }),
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
                    core_ms: 50,
                }),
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
                core_ms: 50,
            }),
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

    /// danger: false-green: `fleet land heads --whole-green` hands a script the sha it may take as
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
    fn a_row_that_names_the_first_of_its_chosen_ranks_those_as_the_whole_list_did() {
        let all = crate::kinds::NAMED_CHOSEN + 5;
        let conf = Conf { cores: 1, round_ms: 1, longest_age_ms: 1_000_000, keep_ms: 1, guard_ms: 1, reruns: 1, wall_ms: 1, guess_core_ms: 1, danger_weight: 1, beat_ms: 1 };
        let Event::Landed(mut long) = landed_entry(1, 1, None).event.clone() else { unreachable!() };
        long.chosen = (0..all).rev().map(test_id).collect();
        let due = |row: Landed| {
            let mut state = State::default();
            state.read(&[Entry::new(1, 10, Event::Landed(row.clone()))], 1);
            state.list(&row, (0..all).map(|n| Listed { test: test_id(n), reads: None, danger: false }).collect(), &conf, 20);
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
        }
    }

    fn seed_head(log: &MemLog, n: usize) -> Place {
        let Event::Landed(l) = landed_entry(n as u64, n, None).event.clone() else { unreachable!() };
        let place = l.place.clone();
        log.append((n as u64) * 10, Event::Landed(l)).unwrap();
        log.append(
            (n as u64) * 10 + 1,
            Event::Answered(Proof {
                check: Check::Types(BTreeSet::new()),
                place: place.clone(),
                answer: Answer::Passed,
                inputs: None,
                runner: "box-a".into(),
                job: format!("build-{n}"),
                started_ms: 1,
                ended_ms: 2,
                core_ms: 10,
            }),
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
                    core_ms: 50,
                })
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
        fn round_parts(&self, _place: &Place, _wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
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

    /// danger: false-green: a part dying before its whole-line must never write a partial listing; the round must say so and fall back to list then ask
    #[test]
    fn part_dying_before_whole_line_makes_no_listing_and_falls_back_to_list_then_ask() {
        let log = MemLog::default();
        seed_head(&log, 1);
        let listed = vec![
            Listed { test: test_id(1), reads: Some("r1".into()), danger: false },
            Listed { test: test_id(2), reads: Some("r1".into()), danger: false },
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
            Listed { test: t1.clone(), reads: Some("r1".into()), danger: false },
            Listed { test: t2.clone(), reads: Some("r1".into()), danger: false },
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
        fn round_parts(&self, _place: &Place, _wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
            said(self.head.lock().unwrap().clone());
            Some(Ok([1, 2].map(|n| Listed { test: test_id(n), reads: Some("r1".into()), danger: false }).to_vec()))
        }
    }

    /// danger: stuck: one test that no part answered, built from cold in a job of its own, held the whole round for minutes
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
            let round = standing.pass(&log, &FixedClock(1000), |_, _, _| {}).unwrap();
            assert_eq!(round.ended.map(|e| (e.asked, e.answered)), Some((2, 1)), "it was asked and has no answer yet");
            assert_eq!(round.due, 1);
            release.send(()).unwrap();
            standing.looks.idle();
        });
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(test_id(2)) && p.answer == Answer::Passed)), "answered later");
    }

    /// danger: false-green: a test that the parts leave over round after round, and that its own job does not answer either, is named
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

    /// danger: false-green: a test that disappeared from every part must be told as gone in Event::Listed, never forgotten in silence
    #[test]
    fn test_absent_from_all_parts_is_told_as_gone_in_listed_event() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2, t_gone) = (test_id(1), test_id(2), test_id(3));
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((
                vec![
                    Listed { test: t1.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: t2.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: t_gone.clone(), reads: Some("r1".into()), danger: false },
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
                Listed { test: t1.clone(), reads: Some("r2".into()), danger: false },
                Listed { test: t2.clone(), reads: Some("r2".into()), danger: false },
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

    /// danger: false-green: the same test appearing in two parts must be counted once in both listing and answers
    #[test]
    fn same_test_in_two_parts_is_counted_once() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t_dup, t_a, t_b) = (test_id(1), test_id(2), test_id(3));
        let shop = PartsShop {
            parts_result: Mutex::new(Some(Ok((
                vec![
                    Listed { test: t_dup.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: t_a.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: t_dup.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: t_b.clone(), reads: Some("r1".into()), danger: false },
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
        fn round_parts(&self, _place: &Place, _wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
            said(self.told.clone());
            Some(Err(Fault("a part ended before its whole listing".into())))
        }
    }

    /// danger: false-green: answers of a part that lived must not stand in for the tests the old way asked and got nothing of, nor hide its reds as known ones
    #[test]
    fn answers_of_a_part_beside_a_dead_one_hide_no_unanswered_test_and_no_new_red() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let listed = |t: &TestId| Listed { test: t.clone(), reads: Some("r1".into()), danger: false };
        let shop = CutParts { told: vec![test_proof(&t1, &p1, Answer::Failed, "r1", "box-a")], list: vec![listed(&t1), listed(&t2)] };
        let standing = Standing::new(parts_conf(), &shop);
        let mut known_red = None;
        let round = standing.pass(&log, &FixedClock(1000), |before, _, _| known_red = Some(before.red(&t1).is_some())).unwrap();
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
                Ok(vec![Listed { test: test_id(1), reads: Some("r1".into()), danger: false }])
            }
            fn round_parts(&self, _place: &Place, _wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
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

    /// danger: false-green: a red that waits for its second look on the head before is not asked on a newer one, or that look says nothing and it never counts
    #[test]
    fn a_part_answers_nothing_for_a_test_that_is_out_for_a_second_look() {
        let log = MemLog::default();
        let p1 = seed_head(&log, 1);
        let (t1, t2) = (test_id(1), test_id(2));
        let listed = |t: &TestId| Listed { test: t.clone(), reads: Some("r1".into()), danger: false };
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
        let round = standing.pass(&log, &FixedClock(1000), |_, _, _| {}).unwrap();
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

    /// danger: stuck: what a part said of a test that was out for a second look is dropped, and the round asks it again as a job of its own that builds for minutes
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
            fn round_parts(&self, place: &Place, wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
                let listed = self.shop.round_parts(place, wall_ms, said);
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
                parts_result: Mutex::new(Some(Ok((vec![Listed { test: t1.clone(), reads: Some("r1".into()), danger: false }], vec![test_proof(&t1, &p1, Answer::Failed, "r1", "box-a")])))),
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
            standing.pass(&log, &FixedClock(1000), |_, _, _| {}).unwrap()
        });
        assert!(shop.shop.each_asked.lock().unwrap().is_empty(), "the part answered it: no job of its own");
        let rows = log.after(0, usize::MAX).unwrap();
        assert!(rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.check == Check::Test(t1.clone()) && p.answer == Answer::Failed)), "the red is in the log");
        assert_eq!(round.ended.map(|e| (e.asked, e.answered)), Some((1, 1)));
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
                        core_ms: 50,
                    })
                    .collect()
            }
        }
        impl Shop for ConfirmRecorder {
            fn list(&self, _place: &Place) -> Result<Vec<Listed>, Fault> {
                unreachable!("source part listed cleanly")
            }
            fn round_parts(&self, _place: &Place, _wall_ms: u64, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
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
                    Listed { test: source_test.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: clean_test.clone(), reads: Some("r1".into()), danger: false },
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
                    Listed { test: source_test.clone(), reads: Some("r1".into()), danger: false },
                    Listed { test: clean_test.clone(), reads: Some("r1".into()), danger: false },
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
}
