//! C. The standing runner: every test has its own clock, and a fixed number of cores goes to the tests that stand to say
//! the most, always on the newest head. It holds no change up.
//!
//! A test is DUE when what it reads is not what its last pass read. Otherwise the pass still counts and the test is not run.
//! One listing of the newest head serves every due test; the heads between two listings are never built. A red counts when
//! the same test, once more on the same head with only the other reds beside it, is red again; a red that goes away is unsteady, and no pass. A red
//! without its second look is always due, whoever saw it: on whichever head is newest.
//!
//! Nothing is kept here that the log does not hold: after a restart the first listing finds the same tests due. A `Shop` knows
//! how a project lists its tests and runs one; nothing here does.

use crate::clocks::Clocks;
use crate::joined::Builds;
use crate::kinds::{Answer, Check, Fault, Landed, Oid, Place, Proof, TestId};
use crate::log::{Ended, Entry, Event, LandedRef, Log};
use crate::seams::{Ask, For, Listed, Red, Shop, Time};
use crate::watch::Busy;
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, PoisonError};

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
    /// So many were asked and not one was answered, and why. Nothing is written of them one by one.
    pub silent: Option<(usize, String)>,
}

impl fmt::Display for Round {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some((n, why)) = &self.silent {
            return write!(f, "{SILENT}: asked {n}, answered 0 at {}: {why}", self.head.as_ref().map_or("none", |h| h.place.commit.as_str()));
        }
        let count = |a: fn(&Answer) -> bool| self.proofs.iter().filter(|p| a(&p.answer)).count();
        let core_ms: u64 = self.proofs.iter().map(|p| p.core_ms).sum();
        let head = self.head.as_ref().map_or("none", |h| h.place.commit.as_str());
        let (green, red, none) = (count(|a| *a == Answer::Passed), count(|a| *a == Answer::Failed), count(|a| matches!(a, Answer::NotAnswered(_)) && !a.is_skipped()));
        write!(f, "head {head}: {green} passed, {red} failed, {none} not answered in {} core s; {} due, {} late, {} red", core_ms / 1000, self.due, self.late.len(), self.reds.len())?;
        if self.skipped > 0 { write!(f, ", {} skipped by themselves", self.skipped) } else { Ok(()) }
    }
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
}

/// The name in its beats.
pub const PART: &str = "behind";
/// How the beat of a round begins that got no answer at all.
pub const SILENT: &str = "NO ANSWER";
/// How the beat of a round begins that could not be done.
pub const NO_ROUND: &str = "no round";
/// From so many tests on, none answered is a fault of the place and not of the tests.
const SILENT_FROM: usize = 20;

pub struct Standing<S> {
    conf: Conf,
    shop: S,
    rounds: AtomicU64,
    /// The last beat: when, and its words.
    said: Mutex<(u64, String)>,
    state: Mutex<State>,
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
    /// Red on this commit and not yet asked again often enough to count.
    fn in_doubt(&self, commit: &Oid, reruns: u32) -> bool {
        self.here.as_ref().is_some_and(|h| &h.0 == commit && h.1 == 0 && (1..=reruns).contains(&h.2) && h.3 <= reruns)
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
                            self.answer_at(at, p, reruns);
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
            let old = was.get(&l.test);
            let since_ms = old.map_or(since_ms, |d| d.since_ms.min(since_ms));
            let chosen = chosen.get(&l.test).copied().into_iter().chain(old.and_then(|d| d.chosen)).min();
            self.due.insert(l.test, Due { since_ms, danger: l.danger, by_clock, chosen });
        }
    }

    /// The due tests of the listed head, best first: the late ones by age; then the guards whose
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
            let reds = past.map_or(0, Past::real_reds);
            rows.push((Reverse((late, if late { age } else { 0 }, d.by_clock, reds, d.chosen.map(Reverse), worth)), test, cost));
        }
        rows.sort_unstable();
        rows.into_iter().map(|(_, t, c)| (t.clone(), c)).collect()
    }
}

impl<S: Shop> Standing<S> {
    pub fn new(conf: Conf, shop: S) -> Self {
        Self { conf, shop, rounds: AtomicU64::new(0), said: Mutex::default(), state: Mutex::default() }
    }

    pub fn shop(&self) -> &S {
        &self.shop
    }

    fn held(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One round on the newest head: list it if it is new, ask the best due tests, ask the reds again, write it all
    /// down. The one who calls this again and again is the standing runner; nobody waits for it. A round says in the log
    /// what it did, one that did nothing or failed too.
    pub fn round(&self, log: &dyn Log, time: &dyn Time) -> Result<Round, Fault> {
        self.round_with(log, time, |_, _, _| {})
    }

    /// As [Self::round], calling `on_each` right after the round's first pass finishes (before reruns), with the clocks from
    /// before that pass, the head it ran on, and the proofs it got.
    pub fn round_with(&self, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof])) -> Result<Round, Fault> {
        let n = self.rounds.fetch_add(1, Ordering::SeqCst) + 1;
        let went = self.go(n, log, time, on_each);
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

    /// Does one long step and says meanwhile that it is still at it.
    fn at<R>(&self, round: u64, log: &dyn Log, time: &dyn Time, step: impl Fn() -> String + Sync, work: impl FnOnce() -> R) -> R {
        Busy { part: PART, round, log, time, beat_ms: self.conf.beat_ms, longest_ms: self.conf.longest_age_ms }.at(step, work)
    }

    fn go(&self, n: u64, log: &dyn Log, time: &dyn Time, on_each: impl FnOnce(&Clocks, &Landed, &[Proof])) -> Result<Round, Fault> {
        let conf = &self.conf;
        let mut s = self.held();
        s.catch_up(log, conf.reruns)?;
        // One that has not built as it stands is no place to run a test.
        let Some(at) = s.landed.iter().rposition(|(_, l)| s.builds.good(&l.place.commit)) else { return Ok(Round::default()) };
        // Newer heads are being built, as after a restart: going back to an older one than was listed last answers nothing.
        if s.was_listed.as_ref().is_some_and(|c| s.landed_at.get(c).is_some_and(|&last| last > at)) {
            return Ok(Round::default());
        }
        let head = (*s.landed[at].1).clone();
        if s.listed.as_ref() != Some(&head.place.commit) {
            let listing = self.at(n, log, time, || format!("building and listing {}", head.place.commit), || Shop::list(&self.shop, &head.place))?;
            let new = |l: &&Listed| s.clocks.reads(&l.test) != Some(&l.reads);
            let reads: Vec<_> = listing.iter().filter(new).map(|l| (l.test.clone(), l.reads.clone())).collect();
            let guards = listing.iter().filter(|l| s.clocks.guards(&l.test) != l.danger).map(|l| (l.test.clone(), l.danger)).collect();
            let here: HashSet<&TestId> = listing.iter().map(|l| &l.test).collect();
            let mut gone: Vec<TestId> = s.clocks.listed().filter(|t| !here.contains(*t)).cloned().collect();
            gone.sort();
            log.append(time.now_ms(), Event::Listed { place: head.place.clone(), reads, guards, gone })?;
            s.catch_up(log, conf.reruns)?;
            s.list(&head, listing, conf, time.now_ms());
        }
        s.expire(conf, time.now_ms());
        s.doubt(conf.reruns, time.now_ms());
        let place = &head.place;
        let ask = |t: &TestId| Ask { check: Check::Test(t.clone()), place: place.clone(), why: For::Behind, change: None, wall_ms: conf.wall_ms };
        let mut room = u64::from(conf.cores).saturating_mul(conf.round_ms);
        let mut asks = Vec::new();
        for (test, cost) in s.order(conf, time.now_ms()) {
            if room == 0 {
                break;
            }
            room = room.saturating_sub(cost);
            asks.push(ask(&test));
        }
        // Each answer is written down as it comes, so that a restart loses only what was running. Where the box gives less
        // than was counted on, the round ends all the same and the rest is asked on the newest head then.
        // While a multi-test round runs, any streamed red still in doubt is confirmed alone on another box concurrently so a real
        // red is confirmed and reported before the remaining tests finish, while a flake passes on confirm and stops nothing.
        let until = time.now_ms().saturating_add(conf.round_ms);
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
            queued_confirm: HashSet<TestId>,
        }
        let done = Mutex::new(EachState { proofs: Vec::new(), fault: None, wrote: 0, seen_here, queued_confirm: HashSet::new() });
        let confirm_state: Mutex<(Vec<Proof>, Option<Fault>)> = Mutex::default();
        let answered = |p: &Proof| !matches!(p.answer, Answer::NotAnswered(_)) || p.answer.is_skipped();
        if !asks.is_empty() {
            let so_far = || {
                let done = done.lock().unwrap_or_else(PoisonError::into_inner);
                format!("asking {} tests on {}, {} answered so far", asks.len(), place.commit, done.proofs.iter().filter(|p| answered(p)).count())
            };
            self.at(n, log, time, so_far, || {
                let each_done = AtomicBool::new(false);
                let (tx, rx) = mpsc::channel::<Vec<(TestId, String)>>();
                std::thread::scope(|scope| {
                    if concurrent_confirm {
                        let each_done_ref = &each_done;
                        let confirm_ref = &confirm_state;
                        scope.spawn(move || {
                            'confirm: while let Ok(mut pending) = rx.recv() {
                                while let Ok(more) = rx.try_recv() {
                                    pending.extend(more);
                                }
                                if each_done_ref.load(Ordering::SeqCst) || time.now_ms() >= until {
                                    break;
                                }
                                let mut groups: Vec<(String, Vec<TestId>)> = Vec::new();
                                for (test, first_runner) in pending {
                                    if let Some((_, tests)) = groups.iter_mut().find(|(r, _)| *r == first_runner) {
                                        tests.push(test);
                                    } else {
                                        groups.push((first_runner, vec![test]));
                                    }
                                }
                                for (first_runner, tests) in groups {
                                    if each_done_ref.load(Ordering::SeqCst) || time.now_ms() >= until {
                                        break 'confirm;
                                    }
                                    let confirm_asks: Vec<Ask> = tests.iter().map(ask).collect();
                                    let asked_checks: HashSet<Check> = confirm_asks.iter().map(|a| a.check.clone()).collect();
                                    let mut not_on = BTreeSet::new();
                                    if !first_runner.is_empty() {
                                        not_on.insert(first_runner);
                                    }
                                    let got: Vec<Proof> = self
                                        .shop
                                        .run_but(&confirm_asks, &not_on)
                                        .into_iter()
                                        .filter(|p| asked_checks.contains(&p.check) && p.place == *place && matches!(p.answer, Answer::Passed | Answer::Failed))
                                        .collect();
                                    if got.is_empty() {
                                        continue;
                                    }
                                    let mut cf = confirm_ref.lock().unwrap_or_else(PoisonError::into_inner);
                                    if cf.1.is_none() {
                                        cf.1 = log.append_all(time.now_ms(), got.iter().cloned().map(Event::Answered).collect()).err();
                                    }
                                    if cf.1.is_some() {
                                        break 'confirm;
                                    }
                                    cf.0.extend(got);
                                }
                            }
                        });
                    }
                    let said = |some: Vec<Proof>| {
                        let mut to_confirm = Vec::new();
                        let keep = {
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
                                        if ans == Answer::Failed && entry.0 == 0 && (1..=conf.reruns).contains(&entry.1) && st.queued_confirm.insert(test.clone()) {
                                            to_confirm.push((test, runner));
                                        }
                                    }
                                }
                            }
                            st.fault.is_none() && time.now_ms() < until
                        };
                        if !to_confirm.is_empty() {
                            let _ = tx.send(to_confirm);
                        }
                        keep
                    };
                    self.shop.each(&asks, &said);
                    each_done.store(true, Ordering::SeqCst);
                    drop(tx);
                });
            });
        }
        let EachState { mut proofs, fault, wrote, .. } = done.into_inner().unwrap_or_else(PoisonError::into_inner);
        let (confirmed_proofs, confirm_fault) = confirm_state.into_inner().unwrap_or_else(PoisonError::into_inner);
        fault.or(confirm_fault).map_or(Ok(()), Err)?;
        if proofs.len() < SILENT_FROM {
            log.append_all(time.now_ms(), proofs.iter().skip(wrote).cloned().map(Event::Answered).collect())?;
        } else if let Some(Proof { answer: Answer::NotAnswered(why), .. }) = proofs.first().filter(|_| wrote == 0) {
            return Ok(Round { ended: Some(Ended { asked: asks.len(), answered: 0 }), silent: Some((proofs.len(), why.clone())), due: s.due.len(), head: Some(head), ..Round::default() });
        }
        let ended = (!asks.is_empty()).then(|| Ended { asked: asks.len(), answered: proofs.iter().filter(|p| answered(p)).count() });
        on_each(&s.clocks, &head, &proofs);
        proofs.extend(confirmed_proofs);
        s.catch_up(log, conf.reruns)?;
        // The reds once more, with only each other beside them. What does not fit in one round is asked in the next.
        let until = time.now_ms().saturating_add(conf.round_ms);
        while time.now_ms() < until {
            let asks: Vec<Ask> = s.doubts(&place.commit, conf.reruns).iter().map(ask).collect();
            if asks.is_empty() {
                break;
            }
            let again = self.at(n, log, time, || format!("asking {} reds once more", asks.len()), || self.shop.run(&asks));
            if again.is_empty() {
                break;
            }
            s.write(log, time, &again, conf.reruns)?;
            proofs.extend(again);
        }
        s.settle(&head, &proofs, conf);
        let now_ms = time.now_ms();
        let late = s.open(&place.commit).map(|(t, d)| Late { test: t.clone(), age_ms: now_ms.saturating_sub(d.since_ms) }).filter(|l| l.age_ms > conf.longest_age_ms).collect();
        Ok(Round { proofs, reds: s.reds(), late, due: s.open(&place.commit).count(), skipped: s.due.keys().filter(|t| s.skips(t)).count(), head: Some(head), ended, silent: None })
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

    fn write(&mut self, log: &dyn Log, time: &dyn Time, proofs: &[Proof], reruns: u32) -> Result<(), Fault> {
        log.append_all(time.now_ms(), proofs.iter().cloned().map(Event::Answered).collect())?;
        self.catch_up(log, reruns)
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
                self.due.insert(test, Due { since_ms: until.min(now_ms), danger: guards, by_clock: guards, chosen: None });
            }
        }
    }

    /// A red seen once by another part, on a test that was not due here, is due now.
    fn doubt(&mut self, reruns: u32, now_ms: u64) {
        for (t, _) in self.past.iter().filter(|(t, p)| p.half_red(reruns) && self.names.contains(*t)) {
            self.due.entry(t.clone()).or_insert(Due { since_ms: now_ms, danger: false, by_clock: false, chosen: Some(0) });
        }
    }

    fn doubts(&self, commit: &Oid, reruns: u32) -> Vec<TestId> {
        self.due.keys().filter(|t| self.past.get(*t).is_some_and(|p| p.in_doubt(commit, reruns))).cloned().collect()
    }

    /// It skipped itself, and nothing has landed in its part since. A landing that does not say its parts may be in any.
    fn skips(&self, test: &TestId) -> bool {
        let Some(past) = self.past.get(test).filter(|p| p.skips) else { return false };
        let part = test.part();
        let is = |p: &String| p == part || p.rsplit('/').next() == Some(part);
        self.landed[past.at + 1..].iter().all(|(_, l)| !l.touched.parts.is_empty() && !l.touched.parts.iter().any(is))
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
}
