//! Every test has its own clock, read from the log: last seen green at, first seen red at.
//!
//! An answer counts by WHERE it was run, not by when it came back: a slow green of an old head does not hide a red of a
//! newer one. An answer from a tree that is not on main (a suspect tried alone) moves no clock; one that came before its
//! commit was published counts from then on. A pass moves on by itself to every later head where the test reads the same
//! things (`Event::Listed`). A red and a green of one commit are unsteady: neither counts.

use crate::kinds::{Answer, Check, Digest, Oid, Place, Proof, TestId};
use crate::log::{Entry, Event, LandedRef};
use crate::seams::Red;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// So long the answers of a commit that is not on main are held for its landing. The landed one's come from the
/// hour before it; those of a commit that never lands stayed for good.
const EARLY_KEPT_MS: u64 = 24 * 3_600_000;

/// One answer of one test: the log number of the commit it ran on, the commit, and when it ended.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mark {
    pub head: u64,
    pub commit: Oid,
    pub at_ms: u64,
}

/// The reds of one test on the newest head of main where it was red.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LastRed {
    pub head: u64,
    pub place: Place,
    pub times: u32,
    pub runners: BTreeSet<String>,
    /// The log number of the last of them.
    pub seq: u64,
}

/// Internal standing-epoch watermark ignored by logical equality.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct StandingSince(u64);

impl Default for StandingSince {
    fn default() -> Self {
        Self(u64::MAX)
    }
}

impl PartialEq for StandingSince {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for StandingSince {}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Clock {
    pub last_green: Option<Mark>,
    /// The last actual `Answer::Passed` mark (before any `stands()` projection).
    actual_green: Option<Mark>,
    /// The actual green before the current `actual_green` (restored if `actual_green` later proves unsteady).
    prev_green: Option<Box<(Mark, Option<Digest>)>>,
    /// Open reds newer than `actual_green`, each with the inputs digest recorded when it failed.
    reds: BTreeMap<u64, (Mark, Option<Digest>)>,
    /// What the last pass had read.
    read: Option<Digest>,
    /// The last commit that answered both ways.
    shaky: Option<u64>,
    /// Times the same commit answered both red and green.
    pub unsteady: u32,
    /// Heads on which the test skipped by itself: a skip on a newer head than the first red ends the red only
    /// where the newest answer before that red was a skip too (a test that passed, went red and is skipped now
    /// stays red: a change must not hide its red by skipping the test).
    #[serde(default)]
    skip_heads: BTreeSet<u64>,
    /// The newest head that answered pass or fail before the open red: skips and other no-answers are none.
    /// Invariant while `reds` is not empty: it is a head before the first red's.
    #[serde(default)]
    word_head: Option<u64>,
    /// Boxed, as `prev_green`: most of the tens of thousands of clocks have none, and paid its room in the map.
    pub last_red: Option<Box<LastRed>>,
    /// Since the last pass: each commit on which the test was still red for its old words alone, before it said something else.
    pub cuts: Vec<Mark>,
    /// Minimum `Clocks::listed_epoch` from which this clock stands cleanly on unchanged reads (`u64::MAX` = not standing).
    standing_since: StandingSince,
}

impl Clock {
    /// The oldest red newer than the last green. The changes after `last_green` up to and with this one are the suspects.
    pub fn first_red(&self) -> Option<&Mark> {
        self.reds.values().next().map(|(m, _)| m)
    }

    /// The commit on which the red of the old words ends and the one that is open now begins, where that is after the last green.
    pub fn old_words(&self) -> Option<&Mark> {
        self.cuts.last().filter(|c| self.last_green.as_ref().is_none_or(|g| g.head < c.head))
    }

    /// The suspects of the open red landed after this.
    pub fn from(&self) -> Option<&Mark> {
        self.old_words().or(self.last_green.as_ref())
    }

    /// The head of its last green answer, and when that came: none where the test has never passed here.
    pub fn green_head(&self) -> Option<&Mark> {
        self.last_green.as_ref()
    }

    /// The test says something else than it did on `until`: what was red up to there is over.
    fn cut(&mut self, until: Mark) {
        self.reds = self.reds.split_off(&(until.head + 1));
        self.cuts.push(until);
    }

    /// Failed answers on the newest head it is still red on, or the heads it is red on since its last pass if they are more: the
    /// first may be a flake, the second a red confirmed. On a newer head such a red is asked only once.
    pub fn red_fails(&self) -> u32 {
        let heads = u32::try_from(self.reds.len()).unwrap_or(u32::MAX);
        self.last_red.as_ref().filter(|r| self.reds.contains_key(&r.head)).map_or(0, |r| r.times.max(heads))
    }

    /// A pass or a fail is an answer with words; a skip and every other no-answer are none.
    fn note_word(&mut self, head: u64) {
        if self.word_head.is_none_or(|w| head > w) {
            self.word_head = Some(head);
        }
    }

    /// A skip on a head newer than the first red ends the red, but only where the newest answer before
    /// that red was a skip too.
    fn skip_ends_red(&self, head: u64) -> bool {
        let Some(first) = self.reds.first_key_value().map(|(h, _)| *h) else { return false };
        head > first
            && self.skip_heads.range(..first).next_back().is_some_and(|s| self.word_head.is_none_or(|w| w < first && *s > w))
    }
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Clocks {
    read_to: u64,
    heads: HashMap<Oid, u64>,
    line: Vec<(u64, LandedRef)>,
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    /// Each in a box of its own: tests come in no order, and the map then keeps room for nearly twice as many.
    tests: BTreeMap<TestId, Box<Clock>>,
    /// Test answers whose commit has not yet landed on main, keyed by commit for O(1) drain on `Event::Landed`.
    early: HashMap<Oid, Vec<Proof>>,
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    reads: HashMap<TestId, Option<Digest>>,
    #[serde(serialize_with = "crate::log::ser_set")]
    guards: HashSet<TestId>,
    /// Head sequence at which a test disappeared from listings.
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    gone: HashMap<TestId, u64>,
    /// Tests with at least one open red (`!clock.reds.is_empty()`), so `Event::Listed` checks them without scanning all tests.
    #[serde(serialize_with = "crate::log::ser_set")]
    red_tests: HashSet<TestId>,
    /// Monotonic counter incremented on each valid in-order `Event::Listed`.
    listed_epoch: u64,
    /// Latest `(head, commit)` from an in-order `Event::Listed`.
    last_listed: Option<(u64, Oid)>,
    /// True while standing tests have an unmaterialized `last_listed` advance.
    standing_dirty: bool,
}

impl Clocks {
    /// The number of the last entry read; ask the log for what comes after it.
    pub fn read_to(&self) -> u64 {
        self.read_to
    }
    pub fn of(&self, test: &TestId) -> Option<&Clock> {
        self.tests.get(test).map(|c| &**c)
    }
    pub fn all(&self) -> impl Iterator<Item = (&TestId, &Clock)> {
        self.tests.iter().map(|(t, c)| (t, &**c))
    }
    /// Tests with at least one open red (`!clock.reds.is_empty()`).
    pub(crate) fn red_tests(&self) -> &HashSet<TestId> {
        &self.red_tests
    }
    pub(crate) fn flush(&mut self) {
        self.flush_all();
    }
    /// The log number of a commit of main.
    pub fn head(&self, commit: &Oid) -> Option<u64> {
        self.heads.get(commit).copied()
    }
    /// What the test reads at the newest listed head: None where it is not listed, or its reads are not known.
    pub fn reads(&self, test: &TestId) -> Option<&Option<Digest>> {
        self.reads.get(test)
    }
    /// The tests of the newest listed head.
    pub fn listed(&self) -> impl Iterator<Item = &TestId> {
        self.reads.keys()
    }
    /// The test names a danger at the newest listed head.
    pub fn guards(&self, test: &TestId) -> bool {
        self.guards.contains(test)
    }
    /// This test, if it is red now, with what landed after its last green up to its first red.
    pub fn red(&self, test: &TestId) -> Option<Red> {
        let clock = self.of(test)?;
        let first_red = clock.first_red()?.clone();
        let from = clock.from().map_or(0, |g| g.head);
        let start = self.line.partition_point(|(n, _)| *n <= from);
        let between = self.line[start..].iter().take_while(|(n, _)| *n <= first_red.head).map(|(_, l)| (**l).clone()).collect();
        Some(Red { test: test.clone(), last_green: clock.last_green.clone(), old_words: clock.old_words().cloned(), first_red, between })
    }
    pub fn read(&mut self, entries: &[Entry]) {
        self.read_deferred(entries);
        self.flush_all();
    }
    /// Like [`Self::read`], but leaves lazy `standing_dirty` advances unmaterialized until [`Self::flush`].
    pub(crate) fn read_deferred(&mut self, entries: &[Entry]) {
        if entries.is_empty() {
            return;
        }
        let from = self.read_to;
        // Logs are ordered by `seq`; skip already-read prefix in O(log N).
        let start = if entries.last().is_some_and(|e| e.seq <= from) && entries[0].seq <= entries.last().unwrap().seq {
            entries.len()
        } else {
            entries.partition_point(|e| e.seq <= from)
        };
        for e in &entries[start..] {
            if e.seq <= from {
                continue;
            }
            self.read_to = e.seq;
            match &e.event {
                Event::Landed(l) => {
                    // Older logs name a landing again for each change that was in it already.
                    let head = if let Some(&h) = self.heads.get(&l.place.commit) {
                        h
                    } else {
                        self.heads.insert(l.place.commit.clone(), e.seq);
                        self.line.push((e.seq, LandedRef::from_entry(e).expect("Event::Landed")));
                        e.seq
                    };
                    self.early.retain(|_, there| there.last().is_some_and(|p| p.ended_ms.saturating_add(EARLY_KEPT_MS) > e.at_ms));
                    if let Some(here) = self.early.remove(&l.place.commit) {
                        for p in &here {
                            self.apply_answer(p, head, e.seq);
                        }
                    }
                }
                Event::Listed { place, reads, guards, gone } => {
                    self.on_listed(place.commit.clone(), reads, guards, gone);
                }
                Event::Answered(p) => {
                    if !matches!(p.check, Check::Test(_)) || matches!(p.answer, Answer::NotAnswered(_)) && !p.answer.cannot_tell() {
                        continue;
                    }
                    if let Some(&head) = self.heads.get(&p.place.commit) {
                        self.apply_answer(p, head, e.seq);
                    } else {
                        self.early.entry(p.place.commit.clone()).or_default().push(p.clone());
                    }
                }
                Event::PassedBatch(b) => {
                    if let Some(&head) = self.heads.get(&b.place.commit) {
                        for item in &b.tests {
                            self.apply_passed(&item.test, &b.place.commit, b.ended_ms, &item.inputs, head);
                        }
                    } else {
                        self.early.entry(b.place.commit.clone()).or_default().extend(b.proofs());
                    }
                }
                Event::Hunted { test, end: crate::log::Ending::Cured, why: Some(why), .. } => {
                    let Some(commit) = why.strip_prefix(crate::engine::GONE_ON).and_then(|s| s.split(':').next()).and_then(|c| Oid::try_from(c.to_owned()).ok()) else {
                        continue;
                    };
                    let Some(&head) = self.heads.get(&commit) else { continue };
                    if self.tests.get(test).is_some_and(|c| c.reds.keys().next_back().is_some_and(|&h| h > head)) {
                        continue;
                    }
                    if self.standing_dirty {
                        self.flush_one(test);
                    }
                    self.reads.remove(test);
                    self.guards.remove(test);
                    self.tests.remove(test);
                    self.red_tests.remove(test);
                    self.gone.insert(test.clone(), head);
                }
                Event::Beat { did, .. } => {
                    let Some((test, until)) = crate::words::new_words(did) else { continue };
                    let Some(&head) = self.heads.get(&until) else { continue };
                    if let Some(clock) = self.tests.get_mut(&test) {
                        // Its time is that of the last red with the old words.
                        let at_ms = clock.reds.get(&head).map_or(e.at_ms, |(m, _)| m.at_ms);
                        clock.cut(Mark { head, commit: until, at_ms });
                        if clock.reds.is_empty() {
                            self.red_tests.remove(&test);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn on_listed(&mut self, commit: Oid, reads: &[(TestId, Option<Digest>)], guards: &[(TestId, bool)], gone: &[TestId]) {
        let head_opt = self.heads.get(&commit).copied();
        let out_of_order = head_opt.is_some_and(|h| self.last_listed.as_ref().is_some_and(|(prev, _)| h < *prev));
        if out_of_order {
            self.flush_all();
        } else if self.standing_dirty {
            for (test, _) in reads {
                self.flush_one(test);
            }
            for test in gone {
                self.flush_one(test);
            }
        }

        // A later listing brings the test back, not the late answers from before it disappeared.
        // Only a correction on the very same head can cancel that boundary.
        for (test, _) in reads {
            if self.gone.get(test).is_some_and(|&at| Some(at) == head_opt) {
                self.gone.remove(test);
            }
        }
        self.reads.extend(reads.iter().cloned());
        for (test, on) in guards {
            if *on {
                self.guards.insert(test.clone());
            } else {
                self.guards.remove(test);
            }
        }
        for test in gone {
            self.reads.remove(test);
            self.guards.remove(test);
            if let Some(head) = head_opt {
                // The red pass below handles both explicit removals and tests never previously listed.
                if self.red_tests.contains(test) { continue; }
                self.gone.insert(test.clone(), head);
            }
            self.tests.remove(test);
            self.red_tests.remove(test);
        }

        let Some(head) = head_opt else {
            for (test, _) in reads {
                self.refresh_tracking(test, true);
            }
            for test in gone {
                self.refresh_tracking(test, true);
            }
            return;
        };
        // A slow listing can finish between two failures of a test removed here and brought back later.
        // Retire only through this head: the next round may skip a confirmed failure on unchanged inputs.
        self.red_tests.retain(|t| {
            if self.reads.contains_key(t) { return true; }
            let through = *self.gone.entry(t.clone()).and_modify(|at| *at = (*at).max(head)).or_insert(head);
            if let Some(clock) = self.tests.get_mut(t) {
                while clock.first_red().is_some_and(|r| r.head <= through) {
                    clock.reds.pop_first();
                }
                if !clock.reds.is_empty() { return true; }
            }
            self.tests.remove(t);
            false
        });

        if out_of_order {
            // Rare fallback: a listing for an older head than already seen.
            self.red_tests.clear();
            let next_epoch = self.listed_epoch + 1;
            for (test, clock) in &mut self.tests {
                let current = self.reads.get(test).and_then(Option::as_ref);
                clock.stands(head, &commit, current);
                if !clock.reds.is_empty() {
                    self.red_tests.insert(test.clone());
                }
                clock.standing_since = if clock.is_standing(current) { StandingSince(next_epoch) } else { StandingSince(u64::MAX) };
            }
            return;
        }

        self.listed_epoch += 1;
        self.last_listed = Some((head, commit.clone()));
        self.standing_dirty = true;

        // Only delta tests (`reads`, `gone`) and currently-red tests need explicit `stands()` checks;
        // all unchanged standing tests advance lazily via `(listed_epoch, last_listed)`.
        let mut check_red: Vec<TestId> = self.red_tests.iter().cloned().collect();
        for (test, _) in reads {
            self.stand_and_refresh(test, head, &commit);
        }
        for test in gone {
            self.stand_and_refresh(test, head, &commit);
        }
        for test in check_red.drain(..) {
            self.stand_and_refresh(&test, head, &commit);
        }
    }

    fn stand_and_refresh(&mut self, test: &TestId, head: u64, commit: &Oid) {
        let current = self.reads.get(test).and_then(Option::as_ref);
        let Some(clock) = self.tests.get_mut(test) else { return };
        clock.stands(head, commit, current);
        if clock.reds.is_empty() {
            self.red_tests.remove(test);
        } else {
            self.red_tests.insert(test.clone());
        }
        clock.standing_since = if clock.is_standing(current) {
            StandingSince(self.listed_epoch + 1)
        } else {
            StandingSince(u64::MAX)
        };
    }

    fn apply_passed(&mut self, test: &TestId, commit: &Oid, ended_ms: u64, inputs: &Option<Digest>, head: u64) {
        if self.gone.get(test).is_some_and(|&at| head < at) {
            return;
        }
        if self.standing_dirty {
            self.flush_one(test);
        }
        let mark = Mark { head, commit: commit.clone(), at_ms: ended_ms };
        let clock = self.tests.entry(test.clone()).or_default();
        clock.note_word(head);
        clock.green(mark, inputs.clone());
        let current = self.reads.get(test).and_then(Option::as_ref);
        if clock.reds.is_empty() {
            self.red_tests.remove(test);
        } else {
            self.red_tests.insert(test.clone());
        }
        clock.standing_since = if clock.is_standing(current) {
            StandingSince(self.listed_epoch + 1)
        } else {
            StandingSince(u64::MAX)
        };
    }

    fn apply_answer(&mut self, p: &Proof, head: u64, seq: u64) {
        let Check::Test(test) = &p.check else { return };
        // A test that main no longer holds is not red. An answer of the head its listing left it out on, or of an older one,
        // is that of a job that ran before it went, and must not put it back among the reds (`Clocks::red_tests`, which
        // `Reds::open` reads). A pass counts still, and so does an answer of a newer head: it came back with that landing.
        if self.gone.get(test).is_some_and(|&at| head < at || (head == at && matches!(p.answer, Answer::Failed))) {
            return;
        }
        if self.standing_dirty {
            self.flush_one(test);
        }
        let mark = Mark { head, commit: p.place.commit.clone(), at_ms: p.ended_ms };
        let clock = self.tests.entry(test.clone()).or_default();
        match p.answer {
            Answer::Passed => {
                clock.note_word(head);
                clock.green(mark, p.inputs.clone());
            }
            Answer::Failed => {
                // Only a fail before the first red is an answer for the red to come; the red's own heads are none.
                if clock.reds.first_key_value().is_some_and(|(f, _)| head < *f) {
                    clock.note_word(head);
                }
                match clock.last_red.as_mut().filter(|r| r.head >= head) {
                    None => clock.last_red = Some(Box::new(LastRed { head, place: p.place.clone(), times: 1, runners: [p.runner.clone()].into(), seq })),
                    Some(r) if r.head == head => {
                        r.times += 1;
                        r.runners.insert(p.runner.clone());
                        r.seq = seq;
                    }
                    Some(_) => {}
                }
                clock.red(mark, p.inputs.clone());
            }
            Answer::NotAnswered(_) => {
                if !p.answer.cannot_tell() {
                    return;
                }
                clock.skip_heads.insert(head);
                if !clock.skip_ends_red(head) {
                    return;
                }
                clock.green(mark, p.inputs.clone());
            }
        }
        let current = self.reads.get(test).and_then(Option::as_ref);
        if clock.reds.is_empty() {
            self.red_tests.remove(test);
        } else {
            self.red_tests.insert(test.clone());
        }
        // Only eligible to absorb listings that arrive AFTER this answer.
        clock.standing_since = if clock.is_standing(current) {
            StandingSince(self.listed_epoch + 1)
        } else {
            StandingSince(u64::MAX)
        };
    }

    fn flush_one(&mut self, test: &TestId) {
        let Some((head, commit)) = &self.last_listed else { return };
        let epoch = self.listed_epoch;
        if let Some(clock) = self.tests.get_mut(test) {
            if clock.standing_since.0 <= epoch {
                if let Some(g) = clock.last_green.as_mut().filter(|g| g.head < *head) {
                    g.head = *head;
                    g.commit = commit.clone();
                }
                clock.standing_since = StandingSince(epoch + 1);
            }
        }
    }

    fn flush_all(&mut self) {
        if !self.standing_dirty {
            return;
        }
        if let Some((head, commit)) = &self.last_listed {
            let epoch = self.listed_epoch;
            for clock in self.tests.values_mut() {
                if clock.standing_since.0 <= epoch {
                    if let Some(g) = clock.last_green.as_mut().filter(|g| g.head < *head) {
                        g.head = *head;
                        g.commit = commit.clone();
                    }
                    clock.standing_since = StandingSince(epoch + 1);
                }
            }
        }
        self.standing_dirty = false;
    }

    fn refresh_tracking(&mut self, test: &TestId, next_epoch_only: bool) {
        let current = self.reads.get(test).and_then(Option::as_ref);
        let Some(clock) = self.tests.get_mut(test) else { return };
        if clock.reds.is_empty() {
            self.red_tests.remove(test);
        } else {
            self.red_tests.insert(test.clone());
        }
        clock.standing_since = if clock.is_standing(current) {
            StandingSince(if next_epoch_only { self.listed_epoch + 1 } else { self.listed_epoch })
        } else {
            StandingSince(u64::MAX)
        };
    }
}

impl Clock {
    fn is_standing(&self, reads: Option<&Digest>) -> bool {
        self.last_green.is_some() && self.reds.is_empty() && reads.is_some() && self.read.as_ref() == reads
    }

    fn stands(&mut self, head: u64, commit: &Oid, reads: Option<&Digest>) {
        let same = reads.is_some() && self.read.as_ref() == reads;
        // Reading again what it passed with, and not what it failed with: clear older reds that had a different known read.
        if same && !self.reds.is_empty() {
            self.reds.retain(|&h, (_, red_read)| h >= head || red_read.is_none() || red_read.as_ref() == reads);
        }
        let known = same && self.reds.is_empty();
        if let Some(g) = self.last_green.as_mut().filter(|g| known && g.head < head) {
            g.head = head;
            g.commit = commit.clone();
        }
    }

    fn green(&mut self, m: Mark, read: Option<Digest>) {
        if self.reds.remove(&m.head).is_some() {
            self.unsteady += 1;
            self.shaky = Some(m.head);
        }
        if self.shaky == Some(m.head) {
            return;
        }
        if self.actual_green.as_ref().is_none_or(|g| g.head <= m.head) {
            if self.actual_green.as_ref().is_some_and(|g| g.head < m.head) {
                self.prev_green = self.actual_green.clone().map(|g| Box::new((g, self.read.clone())));
            }
            self.reds = self.reds.split_off(&(m.head + 1));
            self.cuts.retain(|c| c.head > m.head);
            let same_read = self.read == read;
            self.actual_green = Some(m.clone());
            self.read = read;
            if self.last_green.as_ref().is_none_or(|g| g.head <= m.head || !same_read) {
                self.last_green = Some(m);
            }
        }
    }

    fn red(&mut self, m: Mark, read: Option<Digest>) {
        if self.shaky == Some(m.head) {
            return;
        }
        if self.cuts.last().is_some_and(|c| m.head <= c.head) {
            return;
        }
        match self.actual_green.as_ref().map(|g| g.head.cmp(&m.head)) {
            Some(std::cmp::Ordering::Greater) => {}
            Some(std::cmp::Ordering::Equal) => {
                // Passed and failed on the same commit: unsteady, neither counts.
                self.unsteady += 1;
                self.shaky = Some(m.head);
                if let Some((prev, prev_read)) = self.prev_green.take().map(|b| *b) {
                    self.actual_green = Some(prev.clone());
                    self.last_green = Some(prev);
                    self.read = prev_read;
                } else {
                    self.actual_green = None;
                    self.last_green = None;
                    self.read = None;
                }
            }
            _ => {
                // An actual red disproves any standing projection at or beyond `m.head`.
                if self.last_green.as_ref().is_some_and(|g| g.head >= m.head) {
                    self.last_green = self.actual_green.clone();
                }
                self.reds.entry(m.head).or_insert((m, read));
            }
        }
    }
}
