//! What the log says of the type check of main's own heads.
//!
//! A change that was checked goes in also when others landed meanwhile and the text still merges, so two that each build alone
//! can be joined into a head that does not. Nobody waits for that to be asked: it is asked behind them, of the newest head,
//! before any test. Until a head has built as it stands no test runs on it.
//!
//! While main does not build, nobody waits for it: a change is checked on the newest head that did, and that pass counts as on
//! any older main. What main lacks is the search's work alone (`engine/mend`). For so long and for so many landings only
//! ([RedFlows]), so that main cannot collect one break after another unseen; then nothing goes in that was not checked on it.

use crate::enter::parts::built;
use crate::kinds::{Answer, Check, Fault, Landed, Oid, Proof};
use crate::log::{Entry, Event, LandedRef, Log};
use crate::seams::Time;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Deref;

/// How long changes go on into a main that does not build. No settings file sets it; a test does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedFlows {
    /// From the first landing after the newest head that built. Idle time before it does not count.
    pub ms: u64,
    /// Counted from the newest head that did build.
    pub landings: usize,
}

impl Default for RedFlows {
    fn default() -> Self {
        Self { ms: 1_200_000, landings: 400 }
    }
}

/// The type-check verdict of a landed head in [`Builds::line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadStatus {
    /// This head has built as it stands (or type checking is not active on this log).
    Good,
    /// This head failed its type check, or at least one part owed at or before it already failed at its latest touch.
    Failed,
    /// This head has not built yet and no owed part at or before it is confirmed failed at its latest touch.
    Unanswered,
}

/// Decision for choosing a confirmation head anchored at fixed landing index `n0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmHead<'a> {
    /// Newest built head at or after `n0` (`index >= n0`). Ask immediately.
    Good(usize, &'a Landed),
    /// No head `>= n0` has built yet and at least one head `>= n0` is still unanswered (in-flight / owed).
    Wait,
    /// Every head `>= n0` has a failed build verdict; falling back to the newest built head `< n0`.
    Fallback(usize, &'a Landed),
    /// Every head `>= n0` has failed (or the log has no landings) and no head `< n0` has ever built.
    NoneBuilt,
}

/// Outcome of [`wait_confirm_head`] after waiting up to `wall_ms` for an unanswered head `>= n0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    /// A head to confirm on: `fallback == false` means newest built head `>= n0`; `fallback == true` means
    /// every head `>= n0` failed and this is the newest built head `< n0`.
    Head { at: usize, landed: Box<Landed>, fallback: bool },
    /// Every head `>= n0` failed and no head `< n0` has ever built.
    NoneBuilt,
    /// At least one head `>= n0` remained unanswered when `wall_ms` elapsed.
    TimedOut,
}

/// Waits (bounded by `wall_ms`) for a confirmation head anchored at fixed landing index `n0`:
/// - Any `Good` head `>= n0`: returns the newest such head immediately.
/// - Any `Unanswered` head `>= n0` (and no `Good` `>= n0`): polls via `step()` and `builds.follow(log)` with `n0`
///   kept fixed until resolved or `wall_ms` expires ([`Confirm::TimedOut`]).
/// - Every head `>= n0` has `Failed`: falls back to the newest `Good` head `< n0`, or [`Confirm::NoneBuilt`].
pub fn wait_confirm_head(
    builds: &mut Builds,
    log: &dyn Log,
    time: &dyn Time,
    n0: usize,
    wall_ms: u64,
    mut step: impl FnMut() -> Result<bool, Fault>,
) -> Result<Confirm, Fault> {
    let deadline = time.now_ms().saturating_add(wall_ms);
    loop {
        match builds.confirm_head(n0) {
            ConfirmHead::Good(at, l) => return Ok(Confirm::Head { at, landed: Box::new(l.clone()), fallback: false }),
            ConfirmHead::Fallback(at, l) => return Ok(Confirm::Head { at, landed: Box::new(l.clone()), fallback: true }),
            ConfirmHead::NoneBuilt => return Ok(Confirm::NoneBuilt),
            ConfirmHead::Wait => {
                if time.now_ms() >= deadline {
                    return Ok(Confirm::TimedOut);
                }
                if !step()? {
                    return Ok(Confirm::TimedOut);
                }
                builds.follow(log)?;
            }
        }
    }
}

fn no_command(answer: &Answer) -> bool {
    matches!(answer, Answer::NotAnswered(why) if why == crate::far::NO_COMMAND)
}

/// So many passes at the door are kept: more than are under way at one time.
const DOORS: usize = 64;

/// So many suspects are named in the line that says main is red.
const NAMED: usize = 8;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Builds {
    read_to: u64,
    pub line: Vec<LandedRef>,
    /// Parallel to `line`: the log's landing time, not the author's submission time.
    landed_ms: Vec<u64>,
    at: HashMap<Oid, usize>,
    /// Answers that came before the row of their commit.
    early: HashMap<Oid, Vec<Proof>>,
    /// By landing: its parts that have not built at it or after it.
    owed: BTreeSet<(usize, String)>,
    /// By part: the newest head where the check that named it failed, while none after it has passed.
    red: BTreeMap<String, usize>,
    passed: BTreeMap<String, usize>,
    #[serde(serialize_with = "crate::log::ser_set")]
    good: HashSet<usize>,
    /// Heads that passed for what they touched, or touched nothing that is built, while something before them had not.
    waits: BTreeSet<usize>,
    said: HashMap<usize, Proof>,
    /// When the log took the first answer of the red that is open.
    red_since: Option<u64>,
    /// When the log took the last answer that something does not build, on main or at the door.
    red_word: Option<u64>,
    /// Somebody checks types here at all.
    on: bool,
    /// The newest passes at the door, [DOORS] of them: when each was asked, on which main, and of what.
    #[serde(default)]
    doors: VecDeque<(u64, Oid, Check)>,
    /// Landings that passed at the door before another one that touches a part of theirs went in.
    #[serde(default)]
    crossed: BTreeSet<usize>,
}

impl Builds {
    pub fn follow(&mut self, log: &dyn Log) -> Result<(), Fault> {
        self.read(&log.after(self.read_to, usize::MAX)?);
        Ok(())
    }

    pub fn read(&mut self, entries: &[Entry]) {
        for e in entries {
            if e.seq <= self.read_to {
                continue;
            }
            self.read_to = e.seq;
            match &e.event {
                Event::Landed(l) if !self.at.contains_key(&l.place.commit) => {
                    let n = self.line.len();
                    self.at.insert(l.place.commit.clone(), n);
                    let own = &l.touched.parts;
                    let holds = |of: &Check| matches!(of, Check::Types(of) if own.is_subset(of));
                    let on = self.doors.iter().filter(|(at_ms, _, of)| *at_ms >= l.asked_at_ms && holds(of)).filter_map(|(_, main, _)| self.at.get(main)).min();
                    if on.and_then(|on| self.line.get(on + 1..)).is_some_and(|since| since.iter().any(|s| !s.touched.parts.is_disjoint(own))) {
                        self.crossed.insert(n);
                    }
                    if built(&l.touched.parts) {
                        self.owed.extend(l.touched.parts.iter().map(|p| (n, p.clone())));
                    } else {
                        self.settled(n);
                    }
                    self.line.push(LandedRef::from_entry(e).expect("Event::Landed"));
                    self.landed_ms.push(e.at_ms);
                    for p in self.early.remove(&l.place.commit).unwrap_or_default() {
                        self.answered(n, &p);
                        self.since(e.at_ms);
                    }
                }
                Event::Answered(p) if matches!(p.check, Check::Types(_)) => {
                    // "No command" says that nobody checks types here, not that somebody does.
                    self.on |= !no_command(&p.answer);
                    if p.answer == Answer::Failed {
                        self.red_word = Some(self.red_word.map_or(e.at_ms, |was| was.max(e.at_ms)));
                    }
                    match self.at.get(&p.place.commit) {
                        Some(n) => {
                            self.answered(*n, p);
                            self.since(e.at_ms);
                        }
                        None => {
                            if p.answer == Answer::Passed {
                                self.doors.push_back((p.started_ms, p.place.parent.clone(), p.check.clone()));
                                self.doors.drain(..self.doors.len().saturating_sub(DOORS));
                            }
                            self.early.entry(p.place.commit.clone()).or_default().push(p.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn since(&mut self, at_ms: u64) {
        self.red_since = (!self.red.is_empty()).then(|| self.red_since.unwrap_or(at_ms));
    }

    fn answered(&mut self, n: usize, p: &Proof) {
        let Check::Types(parts) = &p.check else { return };
        match p.answer {
            // Nothing will ever answer for these parts: they owe nothing, or every head after them waits for good.
            _ if no_command(&p.answer) => {
                self.owed.retain(|(at, part)| *at > n || !parts.contains(part));
                self.red.retain(|part, at| *at > n || !parts.contains(part));
                self.settled(n);
                return;
            }
            Answer::NotAnswered(_) => return,
            Answer::Passed => {
                self.owed.retain(|(at, part)| *at > n || !parts.contains(part));
                self.red.retain(|part, at| *at > n || !parts.contains(part));
                for part in parts {
                    let at = self.passed.entry(part.clone()).or_default();
                    *at = n.max(*at);
                }
                self.settled(n);
            }
            Answer::Failed => {
                for part in parts.iter().filter(|p| self.passed.get(*p).is_none_or(|at| *at < n)) {
                    let at = self.red.entry(part.clone()).or_default();
                    *at = n.max(*at);
                }
            }
        }
        self.said.insert(n, p.clone());
    }

    /// This head owes nothing for itself. It is good once nothing before it owes anything either.
    fn settled(&mut self, n: usize) {
        self.waits.insert(n);
        let until = self.owed.first().map_or(usize::MAX, |(at, _)| *at);
        while let Some(first) = self.waits.first().copied().filter(|first| *first < until) {
            self.waits.remove(&first);
            self.good.insert(first);
        }
    }

    /// The parts whose newest answer on main is that they do not build.
    pub fn red_in(&self, parts: &BTreeSet<String>) -> bool {
        parts.iter().any(|p| self.red.contains_key(p))
    }

    fn newest_good(&self) -> Option<usize> {
        self.good.iter().copied().max()
    }

    /// The head that a change is checked on while main does not build: the newest that did. None: main builds, none ever did,
    /// or the red has lasted longer than `bound` allows.
    pub fn flows(&self, now_ms: u64, bound: RedFlows) -> Option<&Landed> {
        self.red_since?;
        let good = self.newest_good()?;
        let since = *self.landed_ms.get(good + 1)?;
        let within = now_ms.saturating_sub(since) < bound.ms && self.line.len().saturating_sub(good + 1) < bound.landings;
        self.line.get(good).filter(|_| within).map(Deref::deref)
    }

    /// What landed after the last head that built and up to `head`, touches one of these parts and is still there.
    pub fn suspects(&self, head: &Oid, parts: &BTreeSet<String>) -> Vec<&Landed> {
        let mut since = self.since_good_to(head);
        // Nothing is known of what lies before the log, so its first row is nobody's fault here.
        if since.first().zip(self.line.first()).is_some_and(|(a, first)| a.place.commit == first.place.commit) {
            since = since.get(1..).unwrap_or_default();
        }
        let mut suspects: Vec<&Landed> = Vec::new();
        for l in since {
            match &l.undoes {
                Some(gone) => suspects.retain(|s| s.change != *gone),
                None if !l.touched.parts.is_disjoint(parts) => suspects.push(l),
                None => {}
            }
        }
        suspects
    }

    /// The one line about a main that does not build. None: it does, as far as anybody has said.
    pub fn note(&self, now_ms: u64, bound: RedFlows) -> Option<String> {
        let (since, head) = (self.red_since?, self.line.last()?);
        let parts: BTreeSet<String> = self.red.keys().cloned().collect();
        let suspects = self.suspects(&head.place.commit, &parts);
        let mut who: Vec<&str> = suspects.iter().take(NAMED).map(|l| l.change.0.as_str()).collect();
        let more = format!("{} more", suspects.len().saturating_sub(NAMED));
        who.extend((suspects.len() > NAMED).then_some(more.as_str()));
        let next = match self.flows(now_ms, bound) {
            Some(good) => format!("changes go on in, checked on {}, the last head that built, while the search takes out what broke it", good.place.commit),
            None => "nothing goes in that was not checked on main itself until the search or a cure has mended it".to_string(),
        };
        let parts = parts.into_iter().collect::<Vec<_>>().join(" ");
        Some(format!("MAIN IS RED for {} s: {parts} does not build. Suspected: {}. Next: {next}. Authors need do nothing", now_ms.saturating_sub(since) / 1000, who.join(", ")))
    }

    /// The newest head, and what has not built there since it was touched. None: all of it has.
    pub fn owes(&self) -> Option<(&Landed, BTreeSet<String>)> {
        let parts: BTreeSet<String> = self.owed.iter().map(|(_, p)| p.clone()).collect();
        self.line.last().filter(|_| !parts.is_empty()).map(|l| (&**l, parts))
    }

    /// Since when the newest head stands unproven, while all that is known against it is that its landings passed at
    /// the door each by itself. None: it owes nothing, somebody has said red since, or one of them was a take-out, was
    /// pushed past the door, or crossed another one: each built alone, and nobody has seen them together.
    pub fn unproven_since(&self) -> Option<u64> {
        let since = *self.landed_ms.get(self.owed.first()?.0)?;
        let by_the_door = self.owed.iter().all(|(n, _)| !self.crossed.contains(n) && self.line.get(*n).is_some_and(|l| l.undoes.is_none() && l.change.0 != l.place.commit.as_str()));
        (by_the_door && self.red.is_empty() && self.red_word.is_none_or(|at| at < since)).then_some(since)
    }

    pub fn said(&self, commit: &Oid) -> Option<&Proof> {
        self.at.get(commit).and_then(|n| self.said.get(n))
    }

    pub fn pos(&self, commit: &Oid) -> Option<usize> {
        self.at.get(commit).copied()
    }

    /// Whether this head has built as it stands. Always, where nobody checks types.
    pub fn good(&self, commit: &Oid) -> bool {
        !self.on || self.at.get(commit).is_some_and(|n| self.good.contains(n))
    }

    /// Whether this landed commit and every landed commit before it have settled all owed built parts.
    pub(crate) fn built_through(&self, commit: &Oid) -> bool {
        self.at.get(commit).is_some_and(|n| self.good.contains(n))
    }

    /// Distinguishes `Good`, `Failed`, and `Unanswered` for landing index `n` in `self.line`.
    pub fn status_at(&self, n: usize) -> HeadStatus {
        if !self.on || self.good.contains(&n) {
            return HeadStatus::Good;
        }
        if self.said.get(&n).is_some_and(|p| p.answer == Answer::Failed) {
            return HeadStatus::Failed;
        }
        // `self.owed` is ordered by landing index ascending, so inserting overwrites with the newest `at <= n` per part.
        let mut latest_owed: HashMap<&str, usize> = HashMap::new();
        for (at, part) in &self.owed {
            if *at > n {
                break;
            }
            latest_owed.insert(part.as_str(), *at);
        }
        if latest_owed.iter().any(|(part, &at)| self.red.get(*part).is_some_and(|&r| r >= at)) {
            HeadStatus::Failed
        } else {
            HeadStatus::Unanswered
        }
    }

    /// Chooses the confirmation head anchored at fixed landing index `n0`:
    /// 1. Newest `Good` head `>= n0` immediately.
    /// 2. Else if any head `>= n0` is `Unanswered`, [`ConfirmHead::Wait`] (do not fall back to `< n0`).
    /// 3. Else (every head `>= n0` is `Failed`), fall back to newest `Good` head `< n0`, or [`ConfirmHead::NoneBuilt`].
    pub fn confirm_head(&self, n0: usize) -> ConfirmHead<'_> {
        if self.line.is_empty() {
            return ConfirmHead::NoneBuilt;
        }
        let start = n0.min(self.line.len() - 1);
        if let Some(at) = (start..self.line.len()).rev().find(|&i| self.status_at(i) == HeadStatus::Good) {
            return ConfirmHead::Good(at, &self.line[at]);
        }
        if (start..self.line.len()).any(|i| self.status_at(i) == HeadStatus::Unanswered) {
            return ConfirmHead::Wait;
        }
        match (0..start).rev().find(|&i| self.status_at(i) == HeadStatus::Good) {
            Some(at) => ConfirmHead::Fallback(at, &self.line[at]),
            None => ConfirmHead::NoneBuilt,
        }
    }

    /// Whether every one of `parts` has built at `commit` or a head after it.
    pub fn cured_since(&self, commit: &Oid, parts: &BTreeSet<String>) -> bool {
        let Some(&at) = self.at.get(commit) else { return false };
        !parts.is_empty() && parts.iter().all(|p| self.passed.get(p).is_some_and(|&n| n >= at))
    }

    /// Everything that landed after the newest head that has built, up to `commit`, the oldest first.
    pub fn since_good_to(&self, commit: &Oid) -> &[LandedRef] {
        let Some(&to) = self.at.get(commit) else { return &[] };
        let from = self.good.iter().copied().filter(|&n| n <= to).max().map_or(0, |n| n + 1);
        self.line.get(from..=to).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Place, Touched};
    use crate::log::Rows;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn oid(n: usize) -> Oid {
        Oid::try_from(format!("{:040x}", n + 1)).unwrap()
    }
    fn place(n: usize) -> Place {
        Place { commit: oid(n), tree: oid(n + 100), parent: oid(n.saturating_sub(1)) }
    }
    fn land_parts(n: usize, parts: &[&str]) -> Landed {
        Landed {
            change: ChangeId(format!("c{n}")),
            author: "ann".into(),
            place: place(n),
            touched: Touched { parts: parts.iter().map(|s| (*s).to_string()).collect(), ..Touched::default() },
            chosen: vec![],
            asked_at_ms: 0,
            waited: vec![],
            undoes: None,
            unread: false,
            none_owed: None,
            reader_ms: 0,
            lines: None,
            looked_at: None,
        }
    }
    fn types_proof(n: usize, parts: &[&str], answer: Answer) -> Proof {
        Proof {
            check: Check::Types(parts.iter().map(|s| (*s).to_string()).collect()),
            place: place(n),
            answer,
            inputs: None,
            runner: "box one".into(),
            job: format!("t{n}"),
            started_ms: n as u64,
            ended_ms: n as u64,
            core_ms: 1,
            tests_ms: 0,
        }
    }

    struct SimTime(AtomicU64);
    impl Time for SimTime {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn confirm_head_distinguishes_good_unanswered_and_failed_anchored_at_n0() {
        let log = Rows::default();
        for n in 0..=8 {
            log.append(n as u64, Event::Landed(land_parts(n, &["app"]))).unwrap();
            log.append(n as u64, Event::Answered(types_proof(n, &["app"], Answer::Passed))).unwrap();
        }
        let mut b = Builds::default();
        b.follow(&log).unwrap();

        // N0 = 8 is itself Good -> immediate Good(8).
        assert!(matches!(b.confirm_head(8), ConfirmHead::Good(8, l) if l.place.commit == oid(8)));

        // c9 lands unanswered -> Wait (never fall back to c8!).
        log.append(9, Event::Landed(land_parts(9, &["app"]))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(9), HeadStatus::Unanswered);
        assert_eq!(b.confirm_head(9), ConfirmHead::Wait);

        // NotAnswered on c9 keeps it Unanswered -> still Wait.
        log.append(10, Event::Answered(types_proof(9, &["app"], Answer::NotAnswered("box gone".into())))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(9), HeadStatus::Unanswered);
        assert_eq!(b.confirm_head(9), ConfirmHead::Wait);

        // c10 lands and PASSES before c9 answers -> Good(10) immediately!
        log.append(11, Event::Landed(land_parts(10, &["app"]))).unwrap();
        log.append(12, Event::Answered(types_proof(10, &["app"], Answer::Passed))).unwrap();
        b.follow(&log).unwrap();
        assert!(matches!(b.confirm_head(9), ConfirmHead::Good(10, l) if l.place.commit == oid(10)));

        // c11 lands unanswered; with fixed N0 = 9, c10 >= 9 is ALREADY Good -> returns Good(10), does NOT wait for c11!
        log.append(13, Event::Landed(land_parts(11, &["app"]))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(11), HeadStatus::Unanswered);
        assert!(matches!(b.confirm_head(9), ConfirmHead::Good(10, l) if l.place.commit == oid(10)));

        // With N0 = 11: c11 fails -> Fallback(10).
        log.append(14, Event::Answered(types_proof(11, &["app"], Answer::Failed))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(11), HeadStatus::Failed);
        assert!(matches!(b.confirm_head(11), ConfirmHead::Fallback(10, l) if l.place.commit == oid(10)));

        // c12 lands touching built part "app" (unanswered) after c11 failed -> Wait for c12!
        log.append(15, Event::Landed(land_parts(12, &["app"]))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(12), HeadStatus::Unanswered);
        assert_eq!(b.confirm_head(11), ConfirmHead::Wait);

        // c12 also fails -> all heads >= 11 failed -> Fallback(10).
        log.append(16, Event::Answered(types_proof(12, &["app"], Answer::Failed))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(12), HeadStatus::Failed);
        assert!(matches!(b.confirm_head(11), ConfirmHead::Fallback(10, l) if l.place.commit == oid(10)));

        // c13 touches only "." (not built) on top of failed c12 -> cannot fix "app", so still Failed -> Fallback(10).
        log.append(17, Event::Landed(land_parts(13, &["."]))).unwrap();
        b.follow(&log).unwrap();
        assert_eq!(b.status_at(13), HeadStatus::Failed);
        assert!(matches!(b.confirm_head(11), ConfirmHead::Fallback(10, l) if l.place.commit == oid(10)));
    }

    #[test]
    fn wait_confirm_head_keeps_n0_fixed_and_respects_wall() {
        let log = Rows::default();
        log.append(0, Event::Landed(land_parts(0, &["app"]))).unwrap();
        log.append(0, Event::Answered(types_proof(0, &["app"], Answer::Passed))).unwrap();
        log.append(1, Event::Landed(land_parts(1, &["app"]))).unwrap(); // N0 = 1 unanswered

        // Case 1: While waiting at fixed N0 = 1, c1 passes AND c2 lands unanswered -> picks c1 immediately (never bumps N0 to 2).
        let mut b = Builds::default();
        b.follow(&log).unwrap();
        let time = SimTime(AtomicU64::new(100));
        let mut ticks = 0;
        let got = wait_confirm_head(&mut b, &log, &time, 1, 1_000, || {
            ticks += 1;
            time.0.fetch_add(100, Ordering::SeqCst);
            if ticks == 2 {
                log.append(2, Event::Answered(types_proof(1, &["app"], Answer::Passed))).unwrap();
                log.append(3, Event::Landed(land_parts(2, &["app"]))).unwrap();
            }
            Ok(true)
        })
        .unwrap();
        assert!(matches!(got, Confirm::Head { at: 1, fallback: false, .. }), "got: {got:?}");

        // Case 2: Wall expires while N0 = 2 stays unanswered -> TimedOut (never falls back to c1).
        let got = wait_confirm_head(&mut b, &log, &time, 2, 500, || {
            time.0.fetch_add(200, Ordering::SeqCst);
            Ok(true)
        })
        .unwrap();
        assert_eq!(got, Confirm::TimedOut);

        // Case 3: No head ever built (all failed) -> NoneBuilt.
        let fail_log = Rows::default();
        fail_log.append(0, Event::Landed(land_parts(0, &["app"]))).unwrap();
        fail_log.append(0, Event::Answered(types_proof(0, &["app"], Answer::Failed))).unwrap();
        let mut fb = Builds::default();
        fb.follow(&fail_log).unwrap();
        let got = wait_confirm_head(&mut fb, &fail_log, &time, 0, 500, || Ok(true)).unwrap();
        assert_eq!(got, Confirm::NoneBuilt);
    }

    #[test]
    fn unproven_since_asks_at_once_for_takeout_and_keeps_red_word_monotonic() {
        let log = Rows::default();
        log.append(5_000, Event::Landed(land_parts(0, &["A"]))).unwrap();
        log.append(5_000, Event::Answered(types_proof(0, &["A"], Answer::Failed))).unwrap();
        let mut takeout = land_parts(1, &["A", "B"]);
        takeout.change = ChangeId(format!("undo {} of c0", oid(0)));
        takeout.undoes = Some(ChangeId("c0".into()));
        log.append(6_000, Event::Landed(takeout)).unwrap();
        log.append(7_000, Event::Landed(land_parts(2, &["A"]))).unwrap();
        log.append(7_000, Event::Answered(types_proof(2, &["A"], Answer::Passed))).unwrap();

        let mut b = Builds::default();
        b.follow(&log).unwrap();
        assert_eq!(b.unproven_since(), None, "unchecked take-out in owed must ask main at once");

        let clock_log = Rows::default();
        clock_log.append(10_000, Event::Landed(land_parts(0, &["A"]))).unwrap();
        clock_log.append(10_000, Event::Answered(types_proof(0, &["A"], Answer::Passed))).unwrap();
        clock_log.append(11_000, Event::Landed(land_parts(1, &["A"]))).unwrap();
        clock_log.append(12_000, Event::Answered(types_proof(99, &["A"], Answer::Failed))).unwrap();
        clock_log.append(9_000, Event::Answered(types_proof(98, &["A"], Answer::Failed))).unwrap();

        let mut cb = Builds::default();
        cb.follow(&clock_log).unwrap();
        assert_eq!(cb.red_word, Some(12_000), "backward clock step must not lower red_word");
        assert_eq!(cb.unproven_since(), None, "prior failure after since must still hold");
    }

    /// danger: reached-people: two lanes each built alone, main did not build with both, and nobody asked it for 177 s
    #[test]
    fn main_is_asked_at_once_when_a_landing_was_checked_before_another_in_its_part() {
        let since = |theirs: &str| {
            let log = Rows::default();
            log.append(1_000, Event::Landed(land_parts(0, &["A", "B"]))).unwrap();
            log.append(1_000, Event::Answered(types_proof(0, &["A", "B"], Answer::Passed))).unwrap();
            // The pass of the second one, on main as it was before the first one went in.
            let mut pass = types_proof(99, &["A"], Answer::Passed);
            pass.place.parent = oid(0);
            log.append(1_500, Event::Answered(pass)).unwrap();
            log.append(2_000, Event::Landed(land_parts(1, &[theirs]))).unwrap();
            log.append(3_000, Event::Landed(land_parts(2, &["A"]))).unwrap();
            let mut b = Builds::default();
            b.follow(&log).unwrap();
            b.unproven_since()
        };
        assert_eq!((since("A"), since("B")), (None, Some(2_000)));
    }
}
