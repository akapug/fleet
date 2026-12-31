//! What `enter` knows from the log: which changes are on main, which are out again, which answers stand.

use crate::joined::Builds;
use crate::desk::branch_of;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Landed, Oid, Place, Proof, Refusal, TestId};
use crate::log::{Ending, Entry, Event, LandedRef};
use crate::seams::{Lack, Past};
use crate::words;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

/// So many type checks say what is usual.
const USUAL: usize = 50;
/// Cap on unlanded commits whose pre-land test proofs are retained in case they land shortly after.
const PENDING_LANDED_MAX: usize = 256;

/// One landing of a change, and the commit that took it out again.
#[derive(Debug, Clone)]
pub struct Stay {
    pub landed: LandedRef,
    pub out: Option<LandedRef>,
}

/// A change that is out of main, until a later landing of its branch that knew of it.
#[derive(Debug, Clone)]
pub struct Lost {
    pub lack: Lack,
    pub tip: Oid,
    /// The landing it was in by, its own or another one's, with the commit that took that out.
    pub stay: Stay,
    /// What landed on its branch since and was asked after it went out. One that holds its commit has brought it back.
    pub since: Vec<Oid>,
    seq: u64,
    at_ms: u64,
}

/// A lane and commit asked with `--read-first` (or held read-first by a manual take-out): sticks until a seat of another family reads a tip containing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickyReadFirst {
    pub seq: u64,
    pub branch: String,
    pub tip: Oid,
    pub author: String,
    pub author_family: String,
    /// Set to the take-out commit when this sticky hold came from a manual undo.
    pub undo: Option<Oid>,
}

impl StickyReadFirst {
    pub fn is_from_undo(&self) -> bool {
        self.undo.is_some()
    }
}

#[derive(Debug, Default)]
pub struct Book {
    read_to: u64,
    stays: Vec<Stay>,
    of: HashMap<ChangeId, Vec<usize>>,
    at: HashMap<Oid, usize>,
    pub last: Option<Oid>,
    /// Which parts build on main.
    pub builds: Builds,
    stands: HashMap<(Check, Oid), Proof>,
    /// Compact per-unique-test summary of single-test answers, for the choice.
    pub past: Past,
    /// Monotonic counter over single-test answers recorded by this book.
    past_seq: u64,
    /// Newest `(past_seq, passed)` for each unique test on a landed commit (`green_without`).
    last_landed: HashMap<TestId, (u64, bool)>,
    /// The newest landing on which each test failed.
    red_at: HashMap<TestId, usize>,
    /// When each test last failed on main, in ms. A test the door has asked is retired once this is older than the door's
    /// `proof_retire_ms`, so a door that asked it forever goes out again. This state did not exist before: the counting was
    /// cumulative and had no time window.
    red_ms: HashMap<TestId, u64>,
    /// The tests that a hunt found a change guilty of that stayed on main.
    guilty: HashMap<ChangeId, BTreeSet<TestId>>,
    /// Bounded buffer of pre-land test proofs keyed by candidate commit, promoted on `Event::Landed`.
    pending_landed: HashMap<Oid, Vec<(TestId, u64, bool)>>,
    pending_order: VecDeque<Oid>,
    /// How long each type check that passed took, the newest last.
    checks: Vec<u64>,
    /// Commits that took a change out and whose author has not been told.
    pub untold: BTreeMap<Oid, ChangeId>,
    /// Changes that are on main only through the landing at this commit.
    through: BTreeMap<ChangeId, Oid>,
    /// When each change was asked last, and with which commit.
    asked: HashMap<ChangeId, (u64, Oid)>,
    /// By branch.
    lost: HashMap<String, Vec<Lost>>,
    landed_of: HashMap<String, Vec<usize>>,
    /// How often the commit that a change was asked with has lost its pass.
    lost_passes: HashMap<ChangeId, u32>,
    pub reads: Vec<(Oid, String, String, u64, bool)>,
    /// Every no said of a commit, with its row's number.
    pub nos: Vec<(u64, words::No)>,
    pub not_mine: Vec<words::NotMine>,
    /// Every `--read-first` ask, in log order (sticks to the lane and to any tip containing the commit).
    pub read_firsts: Vec<StickyReadFirst>,
    /// Newest log seq of a non-undo, non-by-hand landing per branch.
    pub branch_landed_seq: HashMap<String, u64>,
    /// The refusals for a no that an author has had: the number of the row, and its words.
    pub told_no: Vec<(u64, String)>,
    /// What each change was handed in with: the commit, the author and the family.
    pub handed: HashMap<ChangeId, (Oid, String, String)>,
    /// The latest direct `Event::Asked` change per id (for putting an innocent change back through the ordinary door).
    pub asked_change: HashMap<ChangeId, Change>,
    /// The families that handed each commit in.
    asked_by: HashMap<Oid, BTreeSet<String>>,
    /// Why each commit that took something out did.
    because: HashMap<Oid, Because>,
    /// The tests that each such commit was wanted for, though a person took it out.
    reds: HashMap<Oid, Vec<TestId>>,
    /// Something went out, ever.
    pub any_out: bool,
    /// Consecutive `Answer::cannot_tell()` answers per test since its last `Passed` or `Failed`.
    cannot_tell_streak: HashMap<TestId, u32>,
    /// Tests for which a `NO_ANSWER_TWICE` beat has already been recorded during the current cannot-tell streak.
    cannot_tell_told: HashSet<TestId>,
    /// Earliest log sequence at which each take-out commit was recorded (for `asked_since` even without an earlier `Event::Asked`).
    out_seq: HashMap<Oid, u64>,
}

impl Book {
    pub fn read_to(&self) -> u64 {
        self.read_to
    }

    pub fn read(&mut self, entries: Vec<Entry>) {
        self.builds.read(&entries);
        for e in &entries {
            if e.seq <= self.read_to {
                continue;
            }
            self.read_to = e.seq;
            match &e.event {
                Event::Landed(l) => {
                    if l.undoes.is_none() {
                        self.lost_passes.remove(&l.change);
                        self.is_in(&l.change);
                        self.is_put_back(l);
                        if !l.by_hand() {
                            self.branch_landed_seq.insert(branch_of(&l.change).to_owned(), e.seq);
                        }
                    } else {
                        self.out_seq.entry(l.place.commit.clone()).or_insert(e.seq);
                    }
                    self.landed(LandedRef::from_entry(e).expect("Event::Landed"));
                }
                Event::Asked(c) => {
                    self.asked_by.entry(c.tip.clone()).or_default().insert(c.author_family.clone());
                    self.handed.insert(c.id.clone(), (c.tip.clone(), c.author.clone(), c.author_family.clone()));
                    if c.read_first {
                        let branch = branch_of(&c.id).to_owned();
                        if !self.has_read_first(&branch, &c.tip, None) {
                            self.read_firsts.push(StickyReadFirst {
                                seq: e.seq,
                                branch,
                                tip: c.tip.clone(),
                                author: c.author.clone(),
                                author_family: c.author_family.clone(),
                                undo: None,
                            });
                        }
                    }
                    match &c.through {
                        Some(t) => {
                            self.is_in(&c.id);
                            self.through.insert(c.id.clone(), t.commit.clone());
                        }
                        None => {
                            self.asked_change.insert(c.id.clone(), c.clone());
                            drop(self.through.remove(&c.id));
                        }
                    }
                    if self.asked.insert(c.id.clone(), (e.seq, c.tip.clone())).is_some_and(|(_, tip)| tip != c.tip) {
                        self.lost_passes.remove(&c.id);
                    }
                }
                Event::TakenOut { change, commit, because, reds } => {
                    self.out_seq.entry(commit.clone()).or_insert(e.seq);
                    // The one the commit takes out is told last, so its row says that all are.
                    if self.untold.get(commit) == Some(change) {
                        self.untold.remove(commit);
                        self.because.insert(commit.clone(), because.clone());
                        if !reds.is_empty() {
                            self.reds.insert(commit.clone(), reds.clone());
                        }
                    }
                    let through = self.through.remove(change).is_some();
                    if !through && matches!(because, Because::Word { by, .. } if !crate::engine::is_own_word(by)) {
                        self.stick_if_no_stands(e.seq, change, commit);
                    }
                    self.is_out(
                        (e.seq, e.at_ms),
                        change.clone(),
                        if through { Lack::Through { change: change.clone() } } else { Lack::Own { change: change.clone(), because: because.clone() } },
                        commit,
                    );
                }
                Event::Answered(p) => self.answered(p),
                Event::Hunted { test, end: Ending::Held, guilty: Some(change), why, .. }
                    if crate::take_out::proved_held(Ending::Held, why.as_deref()) =>
                {
                    self.guilty.entry(change.clone()).or_default().insert(test.clone());
                }
                Event::PassedBatch(b) => {
                    for item in &b.tests {
                        let core_ms = item.core_ms.unwrap_or(b.core_ms);
                        self.record_test_proof(&item.test, &b.place.commit, &Answer::Passed, core_ms);
                    }
                }
                Event::Read { tip, by, family, why, .. } => self.reads.push((tip.clone(), by.clone(), family.clone(), e.seq, why.is_some())),
                Event::Refused { change, why, .. } => {
                    self.lost_passes.remove(change);
                    if let Some(said) = if let Refusal::NotAllowed(said) = why { words::is_no(why).then_some(said) } else { None } {
                        self.told_no.push((e.seq, said.clone()));
                    }
                }
                Event::Beat { did, .. } => {
                    if let Some(no) = words::no(did) {
                        self.nos.push((e.seq, no));
                    }
                    if let Some(nm) = words::not_mine(did) {
                        self.not_mine.push(nm);
                    }
                    if let Some(rf) = words::read_first_asked(did) {
                        if !self.has_read_first(&rf.branch, &rf.tip, rf.undo.as_ref()) {
                            self.read_firsts.push(StickyReadFirst {
                                seq: e.seq,
                                branch: rf.branch,
                                tip: rf.tip,
                                author: rf.author,
                                author_family: rf.family,
                                undo: rf.undo,
                            });
                        }
                    }
                    if let Some(change) = words::whose_pass(did) {
                        *self.lost_passes.entry(change).or_default() += 1;
                    }
                    if let Some(none) = words::no_answer(did) {
                        self.cannot_tell_told.extend(none.tests);
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether somebody of this family handed the commit in.
    pub fn asked_by(&self, commit: &Oid, is: impl Fn(&str) -> bool) -> bool {
        self.asked_by.get(commit).is_some_and(|all| all.iter().any(|f| is(f)))
    }

    pub fn has_read_first(&self, branch: &str, tip: &Oid, undo: Option<&Oid>) -> bool {
        if let Some(out) = undo {
            return self.read_firsts.iter().any(|rf| rf.branch == branch && rf.undo.as_ref() == Some(out));
        }
        let landed = self.branch_landed_seq.get(branch).copied();
        self.read_firsts.iter().any(|rf| {
            rf.branch == branch
                && rf.tip == *tip
                && rf.undo.is_none()
                && landed.is_none_or(|s| s < rf.seq)
        })
    }

    /// The `--no` of another family that stands on one of `tips`: the newest of them whose no counts, and that no later yes
    /// of a seat took back ([crate::readers::takes_back]). None: no no stands there.
    pub fn no_stands_on(&self, tips: &[&Oid], author: &str, author_family: &str) -> Option<(u64, words::No)> {
        let own = |at: &Oid, reader_family: &str| {
            self.asked_by(at, |asked| {
                if crate::readers::is_unknown(asked) {
                    !crate::readers::is_unknown(author_family)
                } else {
                    !crate::readers::is_other(reader_family, asked)
                }
            })
        };
        let matches = |oid: &Oid| tips.contains(&oid);
        self.nos
            .iter()
            .rev()
            .filter(|(_, no)| matches(&no.tip) && crate::readers::counts(&no.by, &no.family, author, author_family) && !own(&no.tip, &no.family))
            .find(|(no_seq, no)| {
                let later: Vec<crate::readers::ReadSeat> = self
                    .reads
                    .iter()
                    .filter(|(read_tip, by, family, read_seq, _)| {
                        *read_seq > *no_seq
                            && family != crate::readers::PERSON
                            && matches(read_tip)
                            && crate::readers::counts(by, family, author, author_family)
                            && !own(read_tip, family)
                            && !own(&no.tip, family)
                    })
                    .map(|(_, by, family, _, words)| (by.clone(), family.clone(), *words))
                    .collect();
                !crate::readers::takes_back(no, author, author_family, &later)
            })
            .map(|(seq, no)| (*seq, no.clone()))
    }

    /// When a manual take-out removes a change while a `--no` of another family stands on its tip (or landed commit),
    /// mark its lane sticky in `read_firsts` so its next entry waits for another family's read on the new tip.
    fn stick_if_no_stands(&mut self, seq: u64, change: &ChangeId, out_commit: &Oid) {
        let stay = self
            .stays(change)
            .find(|s| s.out.as_ref().is_some_and(|o| o.place.commit == *out_commit))
            .or_else(|| self.stays(change).next_back());
        let landed_commit = stay.map(|s| s.landed.place.commit.clone());
        let landed_author = stay.map(|s| s.landed.author.clone());
        let (tip, author, author_family) = match self.handed.get(change) {
            Some((tip, author, family)) => (tip.clone(), author.clone(), family.clone()),
            None => match (landed_commit.clone(), landed_author) {
                (Some(c), Some(a)) => (c, a, crate::readers::UNKNOWN.to_owned()),
                _ => return,
            },
        };
        let mut tips = vec![&tip];
        if let Some(ref c) = landed_commit {
            if *c != tip {
                tips.push(c);
            }
        }
        if self.no_stands_on(&tips, &author, &author_family).is_none() {
            return;
        }
        let branch = branch_of(change).to_owned();
        if !self.has_read_first(&branch, &tip, Some(out_commit)) {
            self.read_firsts.push(StickyReadFirst { seq, branch, tip, author, author_family, undo: Some(out_commit.clone()) });
        }
    }

    /// Whether this taken-out stay holds its lane read-first until another family reads the new tip.
    pub fn is_sticky_undo(&self, stay: &Stay) -> bool {
        stay.out.as_ref().is_some_and(|out| {
            self.read_firsts.iter().any(|rf| rf.undo.as_ref() == Some(&out.place.commit))
        })
    }

    pub fn lost_passes(&self, change: &ChangeId) -> u32 {
        self.lost_passes.get(change).copied().unwrap_or(0)
    }

    /// What went out before this change was asked came in with it, if it holds that. What went out later, while it was checked, did not.
    fn is_in(&mut self, change: &ChangeId) {
        let Some(lost) = self.lost.get_mut(branch_of(change)) else { return };
        match self.asked.get(change) {
            Some((asked, tip)) => lost.iter_mut().filter(|o| o.seq <= *asked).for_each(|o| o.since.push(tip.clone())),
            None => lost.clear(),
        }
    }

    /// The engine puts a change back without a new ask ([crate::seams::Enter::reenter]), so its landing says when that began. It
    /// brings that landing of its lane alone: an earlier one that is out stays missed.
    fn is_put_back(&mut self, l: &Landed) {
        let (Some(lost), Some((asked, tip))) = (self.lost.get_mut(branch_of(&l.change)), self.asked.get(&l.change)) else { return };
        let its = |o: &Lost| o.seq > *asked && o.at_ms < l.asked_at_ms && matches!(&o.lack, Lack::Own { change, .. } if *change == l.change);
        lost.iter_mut().filter(|o| its(o)).for_each(|o| o.since.push(tip.clone()));
    }

    /// Whether this change was asked again after that commit took it out.
    pub fn asked_since(&self, change: &ChangeId, out: &Oid) -> bool {
        self.out_seq.get(out).zip(self.asked.get(change)).is_some_and(|(gone, (asked, _))| *asked > *gone)
    }

    fn is_out(&mut self, (seq, at_ms): (u64, u64), change: ChangeId, lack: Lack, by: &Oid) {
        let gone = self.at(by).and_then(|s| s.landed.undoes.clone());
        let stay = gone.and_then(|g| self.stays(&g).find(|s| s.out.as_ref().is_some_and(|o| o.place.commit == *by)).cloned());
        let (Some(stay), Some((_, tip))) = (stay, self.asked.get(&change).cloned()) else { return };
        self.lost.entry(branch_of(&change).to_owned()).or_default().push(Lost { lack, tip, stay, since: Vec::new(), seq, at_ms });
    }

    pub fn lost(&self, branch: &str) -> Vec<Lost> {
        self.lost.get(branch).cloned().unwrap_or_default()
    }

    /// The newest landing of this branch that is on main.
    pub fn newest(&self, branch: &str) -> Option<&Landed> {
        self.landed_of.get(branch)?.iter().rev().filter_map(|n| self.stays.get(*n)).find(|s| s.out.is_none()).map(|s| &*s.landed)
    }

    /// The newest landing of this branch, if it is out of main again.
    pub fn newest_gone(&self, branch: &str) -> Option<Stay> {
        self.stays.get(*self.landed_of.get(branch)?.last()?).filter(|s| s.out.is_some()).cloned()
    }

    /// The commits that took out something whose author has no word of it.
    pub fn owed(&self) -> BTreeSet<Oid> {
        let with = self.through.values().filter_map(|c| Some(self.at(c)?.out.as_ref()?.place.commit.clone()));
        self.untold.keys().cloned().chain(with).collect()
    }

    fn landed(&mut self, l: LandedRef) {
        // A change whose content was on main already has a row of its own at a commit the log knows.
        if self.at.contains_key(&l.place.commit) {
            return;
        }
        if let Some(gone) = &l.undoes {
            let stay = self.of.get(gone).and_then(|all| all.last()).and_then(|n| self.stays.get_mut(*n));
            if let Some(stay) = stay {
                stay.out = Some(l.clone());
            }
            self.untold.insert(l.place.commit.clone(), gone.clone());
            self.any_out = true;
        }
        let n = self.stays.len();
        if l.undoes.is_none() {
            self.landed_of.entry(branch_of(&l.change).to_owned()).or_default().push(n);
        }
        let commit = l.place.commit.clone();
        self.last = Some(commit.clone());
        self.at.insert(commit.clone(), n);
        self.of.entry(l.change.clone()).or_default().push(n);
        self.stays.push(Stay { landed: l, out: None });
        if let Some(pending) = self.pending_landed.remove(&commit) {
            if let Some(pos) = self.pending_order.iter().position(|c| c == &commit) {
                self.pending_order.remove(pos);
            }
            for (test, seq, passed) in pending {
                match self.last_landed.get(&test) {
                    Some(&(cur_seq, _)) if cur_seq >= seq => {}
                    _ => {
                        self.last_landed.insert(test, (seq, passed));
                    }
                }
            }
        }
    }

    fn record_test_proof(&mut self, test: &TestId, commit: &Oid, answer: &Answer, core_ms: u64) {
        if answer.cannot_tell() {
            *self.cannot_tell_streak.entry(test.clone()).or_default() += 1;
        } else if matches!(answer, Answer::Passed | Answer::Failed) {
            self.cannot_tell_streak.remove(test);
            self.cannot_tell_told.remove(test);
        }
        self.past.record(test, commit, answer, core_ms);
        self.past_seq += 1;
        let seq = self.past_seq;
        let passed = *answer == Answer::Passed;
        if let Some(at) = self.at.get(commit) {
            if *answer == Answer::Failed {
                let red = self.red_at.entry(test.clone()).or_default();
                *red = (*red).max(*at);
            }
            self.last_landed.insert(test.clone(), (seq, passed));
            return;
        }
        if !self.pending_landed.contains_key(commit) {
            if self.pending_order.len() >= PENDING_LANDED_MAX {
                if let Some(old) = self.pending_order.pop_front() {
                    self.pending_landed.remove(&old);
                }
            }
            self.pending_order.push_back(commit.clone());
        }
        self.pending_landed.entry(commit.clone()).or_default().push((test.clone(), seq, passed));
    }

    /// True when the newest proof for `check` on a landed commit answered `Passed`.
    pub fn last_landed_passed(&self, check: &Check) -> bool {
        match check {
            Check::Test(test) => self.last_landed.get(test).is_some_and(|&(_, passed)| passed),
            _ => false,
        }
    }

    fn answered(&mut self, p: &Proof) {
        match &p.check {
            Check::Test(test) => {
                self.record_test_proof(test, &p.place.commit, &p.answer, p.core_ms);
                // A red sets the test's last-red time, which the door's retirement window counts from.
                if p.answer == Answer::Failed {
                    self.red_ms.insert(test.clone(), p.ended_ms);
                }
            }
            // Only a pass stands: a red that was the box's fault must not hold its author at the door.
            check if p.answer == Answer::Passed => {
                if matches!(check, Check::Types(_)) {
                    self.checks.push(p.ended_ms.saturating_sub(p.started_ms));
                }
                self.stands.insert((check.clone(), p.place.tree.clone()), p.clone());
            }
            _ => {}
        }
    }

    /// The middle one of the last type checks that passed. None: none has, or no clock was read.
    pub fn usual_check_ms(&self) -> Option<u64> {
        let mut last: Vec<u64> = self.checks.iter().rev().filter(|ms| **ms > 0).take(USUAL).copied().collect();
        last.sort_unstable();
        last.get(last.len() / 2).copied()
    }

    /// The answer that stands for this check on the same tree. What a change ADDS also depends on the head under it.
    pub fn stands(&self, check: &Check, place: &Place) -> Option<&Proof> {
        let p = self.stands.get(&(check.clone(), place.tree.clone()))?;
        (*check != Check::Secrets || p.place.parent == place.parent).then_some(p)
    }

    pub fn stays(&self, change: &ChangeId) -> impl DoubleEndedIterator<Item = &Stay> {
        self.of.get(change).into_iter().flatten().filter_map(|n| self.stays.get(*n))
    }

    /// The changes that went out with the landing that this commit took out, and that nobody has told yet.
    pub fn went_with(&self, gone: &ChangeId, by: &Oid) -> Vec<ChangeId> {
        let stay = self.stays(gone).find(|s| s.out.as_ref().is_some_and(|o| o.place.commit == *by));
        self.through.iter().filter(|(_, at)| stay.is_some_and(|s| s.landed.place.commit == **at)).map(|(c, _)| c.clone()).collect()
    }

    /// The tests that this one, which is out, was red with: by a proof, or as a person took it out.
    pub fn proved(&self, stay: &Stay) -> BTreeSet<TestId> {
        let mut all = self.guilty.get(&stay.landed.change).cloned().unwrap_or_default();
        let Some(out) = stay.out.as_ref().map(|out| &out.place.commit) else { return all };
        if let Some(Because::Test(test)) = self.because(out) {
            all.insert(test.clone());
        }
        all.extend(self.reds.get(out).into_iter().flatten().cloned());
        all
    }

    /// Of those, the ones that no proof laid on it: they were red when a person took it out, and main may be red by them without it.
    pub fn suspected(&self, stay: &Stay) -> BTreeSet<TestId> {
        let Some(out) = stay.out.as_ref().map(|out| &out.place.commit) else { return BTreeSet::new() };
        let mut all: BTreeSet<TestId> = self.reds.get(out).into_iter().flatten().cloned().collect();
        if let Some(Because::Test(test)) = self.because(out) {
            all.remove(test);
        }
        all.retain(|test| !self.guilty.get(&stay.landed.change).is_some_and(|proven| proven.contains(test)));
        all
    }

    /// Whether this test failed on main at this landing or after it, and has not passed there since.
    pub fn red_since(&self, test: &TestId, from: &Oid) -> bool {
        let red = self.at.get(from).is_some_and(|from| self.red_at.get(test).is_some_and(|red| red >= from));
        red && !self.last_landed.get(test).is_some_and(|&(_, passed)| passed)
    }

    /// Whether this test is retired: the door's window has passed since its last red with no red since. 0 is never.
    pub fn proof_retired(&self, test: &TestId, now_ms: u64, window_ms: u64) -> bool {
        window_ms > 0 && self.red_ms.get(test).is_some_and(|&red| now_ms.saturating_sub(red) >= window_ms)
    }

    /// The landings that are out, the newest first.
    pub fn outs(&self) -> impl Iterator<Item = &Stay> {
        self.stays.iter().rev().filter(|s| s.out.is_some() && s.landed.undoes.is_none())
    }

    pub fn because(&self, out: &Oid) -> Option<&Because> {
        self.because.get(out)
    }

    pub fn at(&self, commit: &Oid) -> Option<&Stay> {
        self.stays.get(*self.at.get(commit)?)
    }

    pub fn cannot_tell_streak(&self, test: &TestId) -> u32 {
        self.cannot_tell_streak.get(test).copied().unwrap_or(0)
    }

    pub fn cannot_tell_told(&self, test: &TestId) -> bool {
        self.cannot_tell_told.contains(test)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{TestId, Touched};
    use crate::log::{PassedBatch, PassedTest};

    fn oid(n: u64) -> Oid {
        Oid::try_from(format!("{n:040x}")).unwrap()
    }

    fn place(n: u64) -> Place {
        Place { commit: oid(n), tree: oid(n + 100_000), parent: oid(n + 200_000) }
    }

    fn test_id(n: usize) -> TestId {
        TestId::try_from(["mail".to_string(), "suite".to_string(), format!("case_{n}")]).unwrap()
    }

    #[test]
    fn book_past_stays_bounded_by_unique_tests_not_total_proofs() {
        let mut book = Book::default();
        let tests: Vec<TestId> = (0..10).map(test_id).collect();
        let mut entries = Vec::with_capacity(2_000);
        let mut seq = 1u64;
        for c in 1u64..=1_000 {
            let p = place(c);
            entries.push(Entry::new(
                seq,
                c * 10,
                Event::Landed(Landed {
                    change: ChangeId(format!("c{c}")),
                    author: "a".into(),
                    place: p.clone(),
                    touched: Touched::default(),
                    chosen: vec![],
                    asked_at_ms: c * 10,
                    waited: vec![],
                    undoes: None,
                    unread: false,
                    none_owed: None,
                    reader_ms: 0,
                    lines: None,
                    looked_at: None,
                }),
            ));
            seq += 1;
            let batch = PassedBatch {
                place: p,
                runner: "r".into(),
                job: format!("j{c}"),
                started_ms: c * 10,
                ended_ms: c * 10 + 5,
                core_ms: 100 + (c % 50),
                tests: tests.iter().map(|t| PassedTest { test: t.clone(), inputs: None, core_ms: None }).collect(),
            };
            entries.push(Entry::new(seq, c * 10 + 5, Event::PassedBatch(batch)));
            seq += 1;
        }
        book.read(entries);
        assert!(
            book.past.len() <= tests.len(),
            "Book.past must stay O(unique_tests) (<= {}), got {} entries after 10,000 test proofs",
            tests.len(),
            book.past.len()
        );
        assert_eq!(book.past.len(), tests.len());
        assert_eq!(book.past.core_ms(&tests[0]), 100);
        assert!(book.last_landed_passed(&Check::Test(tests[0].clone())));
    }

    #[test]
    fn book_last_landed_passed_matches_reverse_scan_semantics() {
        let mut book = Book::default();
        let t = test_id(0);
        let check = Check::Test(t.clone());
        let land = |seq: u64, c: u64| {
            Entry::new(
                seq,
                seq,
                Event::Landed(Landed {
                    change: ChangeId(format!("c{c}")),
                    author: "a".into(),
                    place: place(c),
                    touched: Touched::default(),
                    chosen: vec![],
                    asked_at_ms: seq,
                    waited: vec![],
                    undoes: None,
                    unread: false,
                    none_owed: None,
                    reader_ms: 0,
                    lines: None,
                    looked_at: None,
                }),
            )
        };
        let ans = |seq: u64, c: u64, answer: Answer| {
            Entry::new(
                seq,
                seq,
                Event::Answered(Proof {
                    check: check.clone(),
                    place: place(c),
                    answer,
                    inputs: None,
                    runner: "r".into(),
                    job: "j".into(),
                    started_ms: 0,
                    ended_ms: 0,
                    core_ms: 10, tests_ms: 0 }),
            )
        };

        assert!(!book.last_landed_passed(&check));
        assert!(!book.last_landed_passed(&Check::Secrets));

        // 1. Landed Passed -> true; unlanded Failed does not flip it.
        book.read(vec![land(1, 1), ans(2, 1, Answer::Passed), ans(3, 99, Answer::Failed)]);
        assert!(book.last_landed_passed(&check));

        // 2. Out-of-order: pre-land Failed on commit 2 arrives before Landed(2).
        book.read(vec![ans(4, 2, Answer::Failed)]);
        assert!(book.last_landed_passed(&check), "unlanded commit 2 must not flip last_landed_passed yet");
        book.read(vec![land(5, 2)]);
        assert!(!book.last_landed_passed(&check), "landing commit 2 promotes its Failed proof");

        // 3. PassedBatch on landed commit 2 flips back to true.
        let batch = PassedBatch {
            place: place(2),
            runner: "r".into(),
            job: "j".into(),
            started_ms: 0,
            ended_ms: 0,
            core_ms: 42,
            tests: vec![PassedTest { test: t.clone(), inputs: None, core_ms: None }],
        };
        book.read(vec![Entry::new(6, 6, Event::PassedBatch(batch))]);
        assert!(book.last_landed_passed(&check));

        // 4. Landed NotAnswered counts as not passed (matching reverse find + is_some_and(Passed)).
        book.read(vec![ans(7, 2, Answer::NotAnswered("timeout".into()))]);
        assert!(!book.last_landed_passed(&check));

        // 5. Out-of-order with a newer landed Passed in between: landing the older pre-land Failed must NOT overwrite the newer landed Passed.
        book.read(vec![
            land(8, 3),
            ans(9, 4, Answer::Failed),
            ans(10, 3, Answer::Passed),
            land(11, 4),
        ]);
        assert!(book.last_landed_passed(&check), "older pre-land Failed must not overwrite newer landed Passed");

        // 6. Many unlanded candidate commits stay bounded by PENDING_LANDED_MAX.
        let mut refused = Vec::new();
        for i in 0u64..400 {
            refused.push(ans(100 + i, 10_000 + i, Answer::Failed));
        }
        book.read(refused);
        assert!(book.pending_landed.len() <= PENDING_LANDED_MAX);
        assert!(book.pending_order.len() <= PENDING_LANDED_MAX);
        assert!(book.last_landed_passed(&check));
    }
}
