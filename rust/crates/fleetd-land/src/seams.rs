//! The parts, one trait each, and the two things they all need: a clock and a place to run a check.
//!
//! A part gets what it needs through these traits, so the scoreboard's toy drives the same code as fleet: only `Run`,
//! `Time`, the log and the repository under `Enter` are other ones there.

use crate::clocks::Mark;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Danger, Digest, Entered, Fault, Landed, NoneOwed, Oid, Place, Proof, Request, TestId, Touched};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::AtomicBool;

pub trait Time: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// For whom a check runs. Only `Out`, `Door` and `Guarded` stand before the swap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum For {
    /// What mends main: `Secrets` and `Types` of a change on its way out, and which change broke the build. Before all others.
    Out,
    /// Whether main's own newest head builds, one question at a time. Asked of another box than before, it waits for no place.
    Main,
    /// Every change: `Secrets` and `Types`, never a test.
    Door,
    /// The chosen tests of a change with a `Danger`, beside its type check. An ordinary change asks none, except in the
    /// scoreboard's second arm (`PublishAfter::ChosenTests`), which waits for them.
    Guarded,
    /// Chosen tests that run behind the swap, on a newer head.
    Chosen,
    Behind,
    Blame,
    /// Whether a commit builds that nobody asks onto main ([Run::spare]). Nothing comes of it but the answer.
    Try,
}

/// One check on one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub check: Check,
    pub place: Place,
    pub why: For,
    /// The change that caused it; none for the standing run.
    pub change: Option<ChangeId>,
    /// Over this it is stopped and is `NotAnswered`.
    pub wall_ms: u64,
}

/// A place for one question, kept for whoever asks it. When it is dropped unasked, the next that waits has it.
pub trait Room: Send {
    /// As [Run::run]; the type check among these is asked here.
    fn run(self: Box<Self>, asks: &[Ask]) -> Vec<Proof>;
}

/// Runs checks side by side and answers one proof per ask, in the order asked. The only door to fab. Owner: C.
pub trait Run: Send + Sync {
    fn run(&self, asks: &[Ask]) -> Vec<Proof>;
    /// The same on any box but these: a red must not be the box's own. A place of one box only answers as ever, and its
    /// proofs say so by their `runner`.
    fn run_but(&self, asks: &[Ask], _not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run(asks)
    }
    /// Runs these asks alone (never coalesced with another test in the same job), on any box except `not_on`.
    /// Non-batching runners already run only the caller's asks, so the default delegates to `run` / `run_but`.
    fn run_solo(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        if not_on.is_empty() { self.run(asks) } else { self.run_but(asks, not_on) }
    }
    /// Solo proof stream. Each mapped repeat is wanted off the box of the earlier slot.
    /// Non-batching runners may already spread them; the proof checks the actual job and box.
    fn run_parents(&self, asks: &[Ask], _split: &std::collections::BTreeMap<usize, usize>, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        self.run_each(asks, &BTreeSet::new(), true, said);
    }
    /// The same until `off`: then the answer has come from elsewhere, what was sent for this call is called off, and nothing else.
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, _off: &AtomicBool) -> Vec<Proof> {
        if not_on.is_empty() { self.run(asks) } else { self.run_but(asks, not_on) }
    }
    /// Runs checks side by side (alone if `solo`), delivering each finished job's `(ask_index, Proof)` answers as soon as
    /// they arrive rather than waiting for the slowest job. `said` returns `true` to keep waiting or `false` once the
    /// answers in hand decide the question; on `false`, remaining jobs are called off and count as no answer and no red.
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        let proofs = if solo {
            self.run_solo(asks, not_on)
        } else if not_on.is_empty() {
            self.run(asks)
        } else {
            self.run_but(asks, not_on)
        };
        let _ = said(proofs.into_iter().enumerate().collect());
    }
    /// There is one place only and never a second box: its red counts as it is.
    fn one_place(&self) -> bool {
        false
    }
    /// Where the checks of this commit run now, or what they wait for, in words.
    fn at(&self, _commit: &Oid) -> Option<String> {
        None
    }
    /// What the check printed that gave this proof. A place that keeps it in a file names the file as its job.
    fn words(&self, proof: &Proof) -> Option<String> {
        let kept = std::path::Path::new(&proof.job);
        let said = kept.is_absolute().then(|| std::fs::read(kept).ok())??; // fail-open-allow: no words is an answer, and who asks goes on without
        Some(String::from_utf8_lossy(&said).into_owned())
    }
    /// So many checks at once have a warm place now. None: whoever runs them has no such number.
    fn at_once(&self) -> Option<usize> {
        None
    }
    /// Waits for a warm place, before it is settled what is asked there, as long and in the same order as a question for `why`
    /// would. When none came in time the question goes on from here as that one would. None, and at once: nobody waits for a
    /// place here, and `run` is asked as ever.
    fn room(&self, _why: For, _wall_ms: u64) -> Option<Box<dyn Room>> {
        None
    }
    /// Every warm place is taken, or somebody waits for one: one more question holds up another.
    fn full(&self) -> bool {
        false
    }
    /// How long such a check usually takes in a warm place. None: nobody knows.
    fn usual_ms(&self, _check: &Check) -> Option<u64> {
        None
    }
    /// One check in a warm place that nobody needs, one at a time and never as an ordinary job. It leaves no trace that any
    /// other check is judged by. None: there are no warm places here.
    fn spare(&self, _ask: &Ask) -> Option<Proof> {
        None
    }
}

/// One commit that main took after a red was last seen, a take-out not counted.
pub struct Since {
    /// None: it came past the door.
    pub change: Option<ChangeId>,
    pub commit: Oid,
    pub paths: crate::kinds::Names,
    /// Who landed it. None: it has no record of its own, as one that came past the door has.
    pub author: Option<String>,
}

/// What a take-out for a test is held against at its push: the head its test was last seen red on, and whether what main has
/// taken from there to the head it goes onto stops it.
pub struct Cure<'a> {
    /// Persist the winning proof on the undo; this does not alter the push check.
    pub by_heads: bool,
    pub red_on: &'a Oid,
    pub stops: &'a (dyn Fn(&Oid, &[Since]) -> bool + Sync),
}

/// A. Puts a change on main, or says at once why not. Changes that touch different things do not wait for each other: the
/// loser of a swap merges again onto the new head and keeps every proof whose inputs did not change.
pub trait Enter: Send + Sync {
    fn enter(&self, change: &Change) -> Result<Entered, Fault>;
    /// The change with what it needs said before it is written down as asked: the words of its commit on main, where the
    /// project wants them. A fault names the next step. An `Enter` around another one passes this on.
    fn worded(&self, change: &Change) -> Result<Change, Fault> {
        Ok(change.clone())
    }
    /// When this change already stands refused only for want of a reader, judges it anew against main and the log as they
    /// stand now. `Some(dangers)`: still refused for those very dangers, so no second refusal need be written. `None`: it may
    /// proceed (or fails for another reason) and goes through `enter` as usual. An `Enter` around another one passes this on.
    fn still_unread(&self, _change: &Change) -> Result<Option<BTreeSet<Danger>>, Fault> {
        Ok(None)
    }
    /// The no that still holds this change, if one does. An `Enter` around another one passes this on.
    fn standing_no(&self, _change: &Change) -> Result<Option<crate::words::No>, Fault> {
        Ok(None)
    }
    /// Why this commit of a change waits until the push check can read who can see the remote, or with None, why anything does.
    fn blind(&self, _who: Option<(&ChangeId, &Oid)>) -> Option<String> {
        None
    }
    /// The other reds of the batch that answered `change`, which the pass that ran them carried out. An `Enter` around
    /// another one passes this on.
    fn batch_reds(&self, _change: &Change) -> Vec<crate::kinds::Proof> {
        Vec::new()
    }
    /// Takes one landed change out of main as a new commit. A conflict with later changes is a `Refusal::Conflict` naming them.
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault>;
    /// As [Self::undo], and when `read_first` is true holds the lane read-first until another family reads its next tip.
    fn undo_read_first(&self, change: &ChangeId, because: &Because, _read_first: bool) -> Result<Entered, Fault> {
        self.undo(change, because)
    }
    /// The landing by which main has this commit. None: it is a commit of main's own line, which is nobody's change, or main
    /// has it not. An `Enter` around another one passes this on.
    fn brought(&self, _tip: &Oid) -> Result<Option<Landed>, Fault> {
        Ok(None)
    }
    /// How `older` stands to the newer commit `tip`. None: `tip` does not hold it. Some(None): main has `older` already.
    /// Some(Some): main has not, and whether both change main alike, so that a reading of `older` counts for `tip`. An
    /// `Enter` around another one passes this on.
    fn under_tip(&self, _older: &Oid, _tip: &Oid) -> Result<Option<Option<bool>>, Fault> {
        Ok(None)
    }
    /// What this commit of a branch holds, and main lacks because it went out after the branch had handed it in: its newer
    /// commits can have landed since. An `Enter` around another one passes this on.
    fn lacks(&self, _branch: &str, _tip: &Oid) -> Result<Vec<Lack>, Fault> {
        Ok(Vec::new())
    }
    /// The commit that took this branch's own landing out of main, where this commit holds it and main still lacks the work.
    /// An `Enter` around another one passes this on.
    fn taken_back(&self, _branch: &str, _tip: &Oid) -> Result<Option<Oid>, Fault> {
        Ok(None)
    }
    /// Takes this one landing of a change out of main. None: it is out already, and nothing was done.
    fn undo_at(&self, change: &ChangeId, _commit: &Oid, because: &Because) -> Result<Option<Entered>, Fault> {
        self.undo(change, because).map(Some)
    }
    /// As [Self::undo_at], and when `read_first` is true holds the lane read-first until another family reads its next tip.
    fn undo_at_read_first(&self, change: &ChangeId, commit: &Oid, because: &Because, _read_first: bool) -> Result<Option<Entered>, Fault> {
        self.undo_at(change, commit, because)
    }
    /// As [Self::undo_at_read_first], and right before the push, under the line lock, `cure` is asked about the head it would go
    /// onto. It stops it: main does not move, and the answer is None. An `Enter` around another one passes this on.
    fn undo_unless(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool, _cure: &Cure) -> Result<Option<Entered>, Fault> {
        self.undo_at_read_first(change, commit, because, read_first)
    }
    /// Puts an innocent landing that went out only because it stood on another change back through the ordinary door, once.
    /// None: it is not out, or a newer landing of it is already on main.
    fn reenter(&self, _change: &ChangeId, _commit: &Oid) -> Result<Option<Entered>, Fault> {
        Ok(None)
    }
    /// The change that all others wait for now, or the last one they waited for in vain.
    fn road(&self) -> Option<Road> {
        None
    }
    /// How many wait for the next check that is made for many.
    fn waiting(&self) -> usize {
        0
    }
}

/// Where a pull request stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stands {
    Open,
    Closed,
    /// As this commit.
    Merged(Oid),
}

/// A pull request as its forge has it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub number: u64,
    pub stands: Stands,
    pub draft: bool,
    /// Its commits are in another repository.
    pub fork: bool,
    pub base: String,
    pub branch: String,
    pub head: Oid,
    pub title: String,
    pub body: String,
    /// The login that opened it, as the forge names it in a commit.
    pub author: String,
}

impl Pull {
    /// Why it does not land, whoever asks. One that is merged is no such case.
    pub fn unfit(&self, trunk: &str) -> Option<String> {
        let why = if self.fork {
            "comes from another repository, and the checks here would run its code on our machines. Next: somebody of the project pushes it as a branch of this one and opens a request from there".into()
        } else if self.base != trunk {
            format!("goes to {} and not to {trunk}, and only what goes to {trunk} lands here. Next: change its base, or merge it there by hand", self.base)
        } else if self.stands == Stands::Closed {
            "is closed. Next: open it again".into()
        } else if self.draft {
            "is a draft. Next: mark it ready".into()
        } else {
            return None;
        };
        Some(format!("{}{} {why}", crate::words::REQUEST, self.number))
    }
}

/// The forge that a project's pull requests are on.
pub trait Forge: Send + Sync {
    fn pull(&self, number: u64) -> Result<Pull, Fault>;
    /// The commit of the request's base that it is held against — the asker's `base`. `pull` does not carry it: gh 2.46's
    /// `pr view --json` has no `baseRefOid`, so a forge that cannot say it in the same answer reads it only where it is asked.
    fn onto(&self, number: u64) -> Result<Oid, Fault>;
    /// Its own squash merge of exactly this head, with these words, and what it says to that. Neither an answer nor a fault says whether
    /// it was merged: only [Self::pull] does.
    fn merge(&self, request: &Request, head: &Oid, title: &str, body: &str) -> Result<String, Fault>;
}

/// A change that lost its pass to main's moving too often: nobody else goes in until it is in or out, or its time is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Road {
    pub who: String,
    pub for_ms: u64,
    pub wait: usize,
    /// Its time was over before its check had an end: the others go in, and it is checked on.
    pub over: bool,
}

impl std::fmt::Display for Road {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (who, s, wait) = (&self.who, self.for_ms / 1000, self.wait);
        if self.over {
            return write!(f, "{who} had the road for {s} s and its check has no end: the {wait} that waited go in, and it stands first in line again");
        }
        write!(f, "{who} has had the road for {s} s, and {wait} wait behind it")
    }
}

/// A part of a branch that is out of main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lack {
    /// An earlier change of it, for its own fault.
    Own { change: ChangeId, because: Because },
    /// An earlier change of it, only because the one that had brought it went.
    Through { change: ChangeId },
    /// Its commits up to this one, never handed in by themselves: they came with `with`, which `out` took out.
    Part { commit: Oid, with: ChangeId, out: Oid },
}

/// Number of recent passed commit digests kept per test so `Passed` followed by `Failed`
/// on the same commit still registers as unsteady without unbounded per-proof storage.
const RECENT_PASSED: usize = 8;
/// Cap on distinct failed commit digests retained per test before folding older ones into `overflow`.
/// `Chooser`'s past-red weight `ln(1 + times) / 2` saturates at 7, so 64 leaves ample headroom for
/// retroactive passes while strictly bounding per-test memory to O(1).
const MAX_TRACKED_RED_COMMITS: usize = 64;

fn commit_digest(commit: &Oid) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in commit.as_str().as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ceb9fe1a85ec53);
    h ^= h >> 33;
    if h == 0 { 1 } else { h }
}

#[derive(Debug, Clone, Default)]
struct TestPast {
    core_ms: u64,
    recent_passed: [u64; RECENT_PASSED],
    passed_cursor: u8,
}

#[derive(Debug, Clone, Default)]
struct RedState {
    commits: Vec<u64>,
    overflow: u32,
}

impl RedState {
    fn count(&self) -> u32 {
        self.overflow.saturating_add(self.commits.len().min(u32::MAX as usize) as u32)
    }
}

/// Compact per-unique-test summary of past test proofs for [`Choose::choose_past`]:
/// keeps latest non-zero `core_ms` and live non-unsteady red counts in `O(#unique_tests)` memory.
#[derive(Debug, Clone, Default)]
pub struct Past {
    tests: HashMap<TestId, TestPast>,
    reds: HashMap<TestId, RedState>,
}

impl Past {
    /// Folds one single-test answer into the per-test summary.
    pub fn record(&mut self, test: &TestId, commit: &Oid, answer: &Answer, core_ms: u64) {
        match answer {
            Answer::Passed => {
                let entry = self.tests.entry(test.clone()).or_default();
                if core_ms != 0 {
                    entry.core_ms = core_ms;
                }
                let digest = commit_digest(commit);
                if !entry.recent_passed.contains(&digest) {
                    let slot = usize::from(entry.passed_cursor) % RECENT_PASSED;
                    entry.recent_passed[slot] = digest;
                    entry.passed_cursor = entry.passed_cursor.wrapping_add(1);
                }
                let remove_empty = if let Some(red) = self.reds.get_mut(test) {
                    if let Some(pos) = red.commits.iter().position(|&d| d == digest) {
                        red.commits.swap_remove(pos);
                    }
                    red.commits.is_empty() && red.overflow == 0
                } else {
                    false
                };
                if remove_empty {
                    self.reds.remove(test);
                }
            }
            Answer::Failed => {
                let entry = self.tests.entry(test.clone()).or_default();
                if core_ms != 0 {
                    entry.core_ms = core_ms;
                }
                let digest = commit_digest(commit);
                if !entry.recent_passed.contains(&digest) {
                    let red = self.reds.entry(test.clone()).or_default();
                    if !red.commits.contains(&digest) {
                        if red.commits.len() >= MAX_TRACKED_RED_COMMITS {
                            red.commits.remove(0);
                            red.overflow = red.overflow.saturating_add(1);
                        }
                        red.commits.push(digest);
                    }
                }
            }
            Answer::NotAnswered(_) => {
                if core_ms != 0 {
                    self.tests.entry(test.clone()).or_default().core_ms = core_ms;
                }
            }
        }
    }

    /// Latest non-zero `core_ms` recorded for `test`, or `0` if none.
    pub fn core_ms(&self, test: &TestId) -> u64 {
        self.tests.get(test).map_or(0, |entry| entry.core_ms)
    }

    /// Live non-unsteady red counts per test.
    pub fn live_reds(&self) -> impl Iterator<Item = (&TestId, u32)> {
        self.reds.iter().map(|(test, state)| (test, state.count()))
    }

    /// Number of unique tests tracked in this summary.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.tests.len()
    }
}

/// B. A handful of tests for a change, the likeliest to fail first, inside `core_ms`. `place.parent` to `place.commit` is the
/// change as merged. `past` is the pre-folded per-test summary of answers from the log and prior runs. Pure: no clock, no network.
pub trait Choose: Send + Sync {
    fn choose(&self, place: &Place, touched: &Touched, past: &Past, core_ms: u64) -> Choice;
    /// Whether the test names a danger it guards at the newest listed head. Who cannot say says yes.
    fn guards(&self, _test: &TestId) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub test: TestId,
    pub core_ms: u64,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choice {
    pub tests: Vec<Picked>,
    /// Tests that reach the change and did not fit. Their clocks run behind it.
    pub left_out: usize,
    /// Why `tests` is empty, said by a chooser that had a list to choose from. None with no test: it gave no answer.
    pub none_owed: Option<NoneOwed>,
}

/// The name a job of a whole part finds [Carried] under, beside what else it is given.
pub const CARRIED_FILE: &str = "carried.tsv";
const CARRIED_HEADER: &str = "land-carried-v1";

/// Passes from earlier rounds that still hold on the current clock and need not be re-run when a part lists the same digest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// Every test whose standing green pass still holds, mapped to the non-empty digest it passed on.
    pub tests: BTreeMap<TestId, String>,
    /// `(part, program)` pairs where EVERY test listed on the prior head is in `tests` (exact count).
    /// Lets a runner (such as Cargo) skip building a test binary whose tests are all carried and unchanged.
    pub complete_programs: BTreeMap<(String, String), usize>,
    /// `part` (crate) names where EVERY test listed on the prior head across all programs is in `tests` (exact count).
    /// Lets Cargo skip zero-test targets (such as an empty `--lib`) of an unchanged crate.
    pub complete_crates: BTreeMap<String, usize>,
}

impl Carried {
    pub fn is_empty(&self) -> bool {
        self.tests.is_empty()
    }

    /// Encodes these passes in compact `land-carried-v1` TSV form (header + `C`/`P`/`T` rows).
    /// Returns None when empty or no valid entries survive control-char filtering.
    pub fn tsv(&self) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        let clean = |s: &str| !s.is_empty() && !s.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r'));
        let mut dropped_progs: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut dropped_crates: BTreeSet<&str> = BTreeSet::new();
        let mut kept: Vec<(&str, &str, &str, &str)> = Vec::with_capacity(self.tests.len());
        for (test, digest) in &self.tests {
            let (part, program, name) = (test.part(), test.program()[1].as_str(), test.name());
            if clean(part) && clean(program) && clean(name) && clean(digest) {
                kept.push((part, program, name, digest.as_str()));
            } else {
                dropped_progs.insert((part, program));
                dropped_crates.insert(part);
            }
        }
        if kept.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(kept.len() * 96 + 64);
        out.push_str(CARRIED_HEADER);
        out.push('\n');
        for (part, count) in &self.complete_crates {
            if *count > 0 && clean(part) && !dropped_crates.contains(part.as_str()) {
                use std::fmt::Write;
                let _ = writeln!(out, "C\t{part}\t{count}");
            }
        }
        for ((part, program), count) in &self.complete_programs {
            if *count > 0 && clean(part) && clean(program) && !dropped_progs.contains(&(part.as_str(), program.as_str())) {
                use std::fmt::Write;
                let _ = writeln!(out, "P\t{part}\t{program}\t{count}");
            }
        }
        for (part, program, name, digest) in kept {
            use std::fmt::Write;
            let _ = writeln!(out, "T\t{part}\t{program}\t{name}\t{digest}");
        }
        Some(out.into_bytes())
    }
}

/// C. A place that can run the tests of one project, and lists them: one listing of a head serves all its tests, and the heads
/// between two listings are never built.
pub trait Shop: Run {
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault>;
    /// Asks them as `run` does and hands over the answers as soon as they are there, those that come together at once, so that
    /// one slow test holds no other's answer. After a false more are begun only beside one that runs since before it, and those that were not have no answer.
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        said(self.run(asks));
    }
    /// Lists and runs every test of a new head in parts side by side when the project sets `tests_parts`.
    /// `carried` names passes from earlier rounds that still hold; runners that understand it still list every test
    /// (counting all of them in `{"listed": N}`) while running only tests absent from `carried` or whose digest moved.
    /// Once every part has listed, at `round_ms` any still-running part is ended cleanly with a reason; every answer
    /// printed before or as it stops is delivered to `said`, and any part that has not listed yet goes on to its listing first.
    /// None: the project has no parts list (caller uses `list`, then `each`).
    /// Some(Ok(listed)): every part printed its whole-listing line; `listed` is their union and `said` heard answers as they came.
    /// Some(Err(why)): a part ended before its whole-listing line; no listing stands and the caller goes the old way (`list`, then `each`).
    fn round_parts(&self, _place: &Place, _wall_ms: u64, _round_ms: u64, _carried: &Carried, _said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
        None
    }
}

/// One test of a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub test: TestId,
    /// A digest of everything it would read there. None: not known, so no earlier pass counts.
    pub reads: Option<Digest>,
    /// It names a danger it guards.
    pub danger: bool,
    /// The door's type check on this tree stands for it: behind main it is asked again only on a tree the door has not passed.
    pub door: bool,
}

/// A red test and the changes that can be behind it: everything that landed after its last green, up to its first red.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Red {
    pub test: TestId,
    pub last_green: Option<Mark>,
    /// The commit after the last green on which the test was still red for other words alone: this red began after it, and
    /// on it and before it the test counts as green for this red.
    pub old_words: Option<Mark>,
    pub first_red: Mark,
    pub between: Vec<Landed>,
}

// A part that is only lent is the same part.
impl<T: Run + ?Sized> Run for &T {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        (**self).run(asks)
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        (**self).run_but(asks, not_on)
    }
    fn run_solo(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        (**self).run_solo(asks, not_on)
    }
    fn run_parents(&self, asks: &[Ask], split: &std::collections::BTreeMap<usize, usize>, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        (**self).run_parents(asks, split, said);
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        (**self).run_until(asks, not_on, off)
    }
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        (**self).run_each(asks, not_on, solo, said);
    }
    fn one_place(&self) -> bool {
        (**self).one_place()
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        (**self).words(proof)
    }
    fn at_once(&self) -> Option<usize> {
        (**self).at_once()
    }
    fn room(&self, why: For, wall_ms: u64) -> Option<Box<dyn Room>> {
        (**self).room(why, wall_ms)
    }
    fn full(&self) -> bool {
        (**self).full()
    }
    fn usual_ms(&self, check: &Check) -> Option<u64> {
        (**self).usual_ms(check)
    }
    fn spare(&self, ask: &Ask) -> Option<Proof> {
        (**self).spare(ask)
    }
}
impl<T: Time + ?Sized> Time for &T {
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
}
impl<T: Choose + ?Sized> Choose for &T {
    fn choose(&self, place: &Place, touched: &Touched, past: &Past, core_ms: u64) -> Choice {
        (**self).choose(place, touched, past, core_ms)
    }
    fn guards(&self, test: &TestId) -> bool {
        (**self).guards(test)
    }
}
impl<T: Shop + ?Sized> Shop for &T {
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
        (**self).list(place)
    }
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        (**self).each(asks, said);
    }
    fn round_parts(&self, place: &Place, wall_ms: u64, round_ms: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
        (**self).round_parts(place, wall_ms, round_ms, carried, said)
    }
}

/// The clock on the wall.
pub struct Wall;

impl Time for Wall {
    fn now_ms(&self) -> u64 {
        now_ms()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
