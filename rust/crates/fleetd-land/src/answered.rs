//! Whether every suite of the project has answered on one commit, and none red: what may go out is asked here. The log is the
//! one that `fleet q main` reads, which says what is red on main now and not what nobody has answered on a commit.

use crate::enter::parts;
use crate::fold::YOUNG_MS;
use crate::joined::Builds;
use crate::kinds::{Answer, Check, Fault, Oid, Place, Project, Proof, TestId};
use crate::log::{Entry, Event, Tail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

/// The tests a commit was listed with, and those of them that keep it in.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stand {
    pub tests: usize,
    /// A test, or another check of that commit, that failed without a qualifying recovery.
    pub red: Vec<String>,
    /// Without an answer.
    pub open: Vec<String>,
    /// When the newest failure of those in `red` was told, by the log's own clock; 0 without one.
    pub red_at_ms: u64,
}

/// Which project-wide checks must have passed on each commit before it may go out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequiredChecks {
    pub types: bool,
    pub lints: bool,
    pub secrets: bool,
}

impl RequiredChecks {
    pub fn from_project(project: &Project) -> Self {
        Self {
            types: !project.types.is_empty(),
            lints: !project.lints.is_empty(),
            secrets: !project.secrets.is_empty(),
        }
    }
}

/// A commit's whole list and what each test of it said, asked of that commit alone and not by a round of main.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnRun {
    /// When it was asked, by the log's own clock.
    pub at_ms: u64,
    pub place: Place,
    /// Each test with what it reads there, and whether it passed; None said nothing.
    pub tests: Vec<(TestId, Option<String>, Option<bool>)>,
}

/// What the log says of some commits.
#[derive(Debug, Default)]
pub struct Said {
    pub stands: BTreeMap<String, Stand>,
    /// Those that landed on main. One that is here and has no stand never had its whole list asked.
    pub landed: BTreeSet<String>,
}

type Reads = HashMap<TestId, Option<String>>;

/// Answer sequence for one check on a commit or on one non-empty inputs digest.
///
/// The landing log (`Event::Answered(Proof)`) does not tag whether a pass is a confirm/flake repeat (and `Event::Shaky` is
/// retired), so the latest answer stands and after any red it is green only once at least two greens follow that red.
#[derive(Debug, Clone, Copy, Default)]
struct History {
    saw_red: bool,
    greens_since_red: u32,
    red_at_ms: u64,
    latest: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Green,
    Red,
    Open,
}

impl History {
    fn record(&mut self, passed: bool, at_ms: u64) {
        self.latest = Some(passed);
        if passed {
            self.greens_since_red = self.greens_since_red.saturating_add(1);
        } else {
            self.saw_red = true;
            self.red_at_ms = at_ms;
            self.greens_since_red = 0;
        }
    }

    /// An answer the log does not hold, told after all of its rows. A pass from before the last red clears nothing.
    fn record_after(&mut self, passed: bool, at_ms: u64) {
        if !passed || at_ms > self.red_at_ms {
            self.record(passed, at_ms);
        }
    }

    fn verdict(self) -> Verdict {
        match self.latest {
            None => Verdict::Open,
            Some(false) => Verdict::Red,
            Some(true) if !self.saw_red || self.greens_since_red >= 2 => Verdict::Green,
            Some(true) => Verdict::Red,
        }
    }
}

const CHECK_TYPES: &str = "its type check";
const CHECK_LINTS: &str = "its lints";
const CHECK_SECRETS: &str = "its secret scan";

/// The check that a name in a [`Stand`] says; None for a type check, whose parts the name does not hold.
pub fn check_named(name: &str) -> Option<Check> {
    match name {
        CHECK_TYPES => None,
        CHECK_LINTS => Some(Check::Lints),
        CHECK_SECRETS => Some(Check::Secrets),
        test => {
            let words: Vec<String> = test.splitn(3, ' ').map(str::to_owned).collect();
            <[String; 3]>::try_from(words).ok()?.try_into().ok().map(Check::Test)
        }
    }
}

/// What `log` says of these commits. One that is not in the answer was never listed with its tests, or so long ago that the
/// log has left out a part of them since: nobody can say then what was not answered.
/// A test counts where it ran on that commit, or on the same non-empty recorded inputs: the latest answer stands, and after any
/// red it is green only once at least two greens follow that red.
pub fn on(log: &Path, commits: &[String], now_ms: u64) -> Result<BTreeMap<String, Stand>, Fault> {
    on_with_checks(log, commits, now_ms, RequiredChecks::default(), &[]).map(|said| said.stands)
}

/// Like [`on`], and also enforces every project check enabled in `required`. A commit of main that no round listed is judged by
/// its [`OwnRun`], by the same rule: each answer of it follows what the log says of that commit, and a red there still wants two
/// greens after it.
pub fn on_with_checks(log: &Path, commits: &[String], _now_ms: u64, required: RequiredChecks, own: &[OwnRun]) -> Result<Said, Fault> {
    let (mut listing, mut listed) = (Reads::new(), BTreeMap::<&String, (u64, Place, Reads)>::new());
    // By commit and check, and by test and non-empty inputs: chronological answer history.
    let mut here: HashMap<(&String, String), History> = HashMap::new();
    let mut same: HashMap<(TestId, String), History> = HashMap::new();
    let mut not_answered: HashSet<(&String, &'static str)> = HashSet::new();
    let mut secrets_by_place: HashMap<(Oid, Oid), History> = HashMap::new();
    let mut builds = Builds::default();
    let mut landed_not_built: HashSet<&String> = HashSet::new();
    let mut landed = BTreeSet::new();
    let asked: HashMap<&str, &String> = commits.iter().map(|c| (c.as_str(), c)).collect();
    let wanted = |commit: &str| asked.get(commit).copied();
    let mut tail = Tail::default();
    tail.fold(log, |row| {
        if matches!(&row.event, Event::Landed(_) | Event::Answered(Proof { check: Check::Types(_), .. })) {
            builds.read(std::slice::from_ref(&row));
        }
        let mut answered = |check: String, commit: &str, test: Option<(&TestId, &Option<String>)>, passed: bool| {
            if let Some(c) = wanted(commit) {
                here.entry((c, check)).or_default().record(passed, row.at_ms);
            }
            if let Some((test, Some(inputs))) = test {
                if !inputs.is_empty() {
                    same.entry((test.clone(), inputs.clone())).or_default().record(passed, row.at_ms);
                }
            }
        };
        match &row.event {
            Event::Landed(l) => {
                if let Some(c) = wanted(l.place.commit.as_str()) {
                    landed.insert(c.clone());
                    if !parts::built(&l.touched.parts) {
                        landed_not_built.insert(c);
                    }
                }
            }
            Event::Listed { place, reads, gone, .. } => {
                listing.extend(reads.iter().cloned());
                gone.iter().for_each(|t| drop(listing.remove(t)));
                if let Some(c) = wanted(place.commit.as_str()) {
                    listed.insert(c, (row.at_ms, place.clone(), listing.clone()));
                }
            }
            Event::Answered(Proof { check, place, answer: Answer::NotAnswered(_), .. }) => {
                if let Some(c) = wanted(place.commit.as_str()) {
                    match check {
                        Check::Types(_) => drop(not_answered.insert((c, CHECK_TYPES))),
                        Check::Lints => drop(not_answered.insert((c, CHECK_LINTS))),
                        Check::Secrets => drop(not_answered.insert((c, CHECK_SECRETS))),
                        Check::Test(_) => {}
                    }
                }
            }
            Event::Answered(p) => {
                let passed = p.answer == Answer::Passed;
                let (name, test) = match &p.check {
                    Check::Test(t) => (t.to_string(), Some((t, &p.inputs))),
                    Check::Types(_) => (CHECK_TYPES.to_owned(), None),
                    Check::Lints => (CHECK_LINTS.to_owned(), None),
                    Check::Secrets => {
                        secrets_by_place.entry((p.place.tree.clone(), p.place.parent.clone())).or_default().record(passed, row.at_ms);
                        (CHECK_SECRETS.to_owned(), None)
                    }
                };
                answered(name, p.place.commit.as_str(), test, passed);
            }
            Event::PassedBatch(b) => b.tests.iter().for_each(|t| answered(t.test.to_string(), b.place.commit.as_str(), Some((&t.test, &t.inputs)), true)),
            _ => {}
        }
    })?;
    if let Some(said) = tail.strange() {
        return Err(Fault(format!("{}: {said}", log.display())));
    }
    for w in own {
        let Some(c) = wanted(w.place.commit.as_str()).filter(|c| landed.contains(*c) && !listed.contains_key(c)) else { continue };
        // One that said nothing has no answer, also where it passed elsewhere on the same files.
        let reads = w.tests.iter().map(|(t, inputs, passed)| (t.clone(), inputs.clone().filter(|_| passed.is_some()))).collect();
        listed.insert(c, (u64::MAX, w.place.clone(), reads));
        for (t, inputs, passed) in &w.tests {
            let Some(passed) = *passed else { continue };
            here.entry((c, t.to_string())).or_default().record_after(passed, w.at_ms);
            if let Some(inputs) = inputs.clone().filter(|i| !i.is_empty()) {
                same.entry((t.clone(), inputs)).or_default().record_after(passed, w.at_ms);
            }
        }
    }
    // Asked after the log was read: one closed meanwhile only leaves more out. None: never folded, so all rows are intact.
    let whole_from = closed_ms(log)?.map_or(0, |at| at.saturating_sub(YOUNG_MS));
    let mut stands = BTreeMap::new();
    for (c, (_, place, reads)) in listed.into_iter().filter(|(_, (at, _, reads))| *at >= whole_from && !reads.is_empty()) {
        let mut stand = Stand { tests: reads.len(), ..Stand::default() };
        for (test, inputs) in reads {
            let name = test.to_string();
            let there = here.remove(&(c, name.clone())).unwrap_or_default();
            let on_same = inputs.filter(|i| !i.is_empty()).and_then(|i| same.get(&(test, i)).copied()).unwrap_or_default();
            match (there.verdict(), on_same.verdict()) {
                (Verdict::Red, _) | (_, Verdict::Red) => {
                    stand.red_at_ms = stand.red_at_ms.max(there.red_at_ms).max(on_same.red_at_ms);
                    stand.red.push(name);
                }
                (Verdict::Green, _) | (_, Verdict::Green) => {}
                (Verdict::Open, Verdict::Open) => stand.open.push(name),
            }
        }
        let not_built = landed_not_built.contains(c);
        for (check, is_required) in [(CHECK_TYPES, required.types), (CHECK_LINTS, required.lints), (CHECK_SECRETS, required.secrets)] {
            let told = here.get(&(c, check.to_owned())).copied().unwrap_or_default();
            match told.verdict() {
                Verdict::Red => {
                    stand.red_at_ms = stand.red_at_ms.max(told.red_at_ms);
                    stand.red.push(check.to_owned());
                }
                Verdict::Green => {}
                Verdict::Open if is_required => {
                    let satisfied = !not_answered.contains(&(c, check))
                        && match check {
                            CHECK_TYPES => not_built && builds.built_through(&place.commit),
                            CHECK_SECRETS => {
                                secrets_by_place.get(&(place.tree.clone(), place.parent.clone())).copied().unwrap_or_default().verdict()
                                    == Verdict::Green
                            }
                            _ => false,
                        };
                    if !satisfied {
                        stand.open.push(check.to_owned());
                    }
                }
                Verdict::Open => {}
            }
        }
        stand.red.sort();
        stand.open.sort();
        stands.insert(c.clone(), stand);
    }
    Ok(Said { stands, landed })
}

/// The answers of every test over a range of main's commits, the oldest first: what follows one release up to the next.
pub struct Reds(HashMap<TestId, Told>);

/// One test's answers: the last one before the range, with its commit's place there, and the last one on each commit in it;
/// the commit in the range whose landing brought the test, and the first in it that the test passed on.
#[derive(Default)]
struct Told {
    old: Option<(usize, bool)>,
    new: BTreeMap<usize, bool>,
    came: Option<usize>,
    green: Option<usize>,
}

impl Reds {
    /// The tests that are red in what the first `n` commits bring. Of such a test the last answer on them is a failure, and its
    /// last one before them is none, so the release before them does not have that red. A test nothing asked yet is not in it.
    pub fn first(&self, n: usize) -> Vec<String> {
        let red = |t: &Told| t.new.range(..n).next_back().is_some_and(|(_, ok)| !ok) && !matches!(t.old, Some((_, false)));
        let mut red: Vec<String> = self.0.iter().filter(|(_, told)| red(told)).map(|(t, _)| t.to_string()).collect();
        red.sort();
        red
    }

    /// Of [`Self::first`], the tests that one of these `n` landings brought itself and that never passed since: what the
    /// landing says it does, and nobody saw it do.
    pub fn never_green(&self, n: usize) -> Vec<String> {
        let mut red = self.first(n);
        let own: HashSet<String> = self.0.iter().filter(|(_, t)| t.came.is_some_and(|c| c < n) && t.green.is_none_or(|g| g >= n)).map(|(t, _)| t.to_string()).collect();
        red.retain(|t| own.contains(t));
        red
    }
}

/// One reading of the log for every head in `range` ([`Reds`]).
pub fn reds_in(log: &Path, range: &[String]) -> Result<Reds, Fault> {
    let at: HashMap<&str, usize> = range.iter().enumerate().map(|(n, c)| (c.as_str(), n)).collect();
    // Main's commits before the range, by their order.
    let (mut before, mut begun) = (HashMap::<Oid, usize>::new(), false);
    let mut reds = Reds(HashMap::new());
    // Every test a listing named so far. The log's first listing names those there were: none of them is new by it.
    let mut there = HashSet::<TestId>::new();
    let mut tail = Tail::default();
    tail.fold(log, |row| {
        let mut answered = |test: &TestId, commit: &Oid, passed: bool| {
            if let Some(n) = at.get(commit.as_str()) {
                let told = reds.0.entry(test.clone()).or_default();
                told.new.insert(*n, passed);
                if passed { told.green = Some(told.green.map_or(*n, |g| g.min(*n))); }
            } else if let Some(n) = before.get(commit) {
                let old = &mut reds.0.entry(test.clone()).or_default().old;
                if old.is_none_or(|(m, _)| *n >= m) { *old = Some((*n, passed)); }
            }
        };
        match &row.event {
            Event::Landed(l) => {
                begun |= at.contains_key(l.place.commit.as_str());
                if !begun { let n = before.len(); before.insert(l.place.commit.clone(), n); }
            }
            Event::Listed { place, reads, gone, .. } => {
                reds.0.retain(|t, _| !gone.contains(t));
                let (first, n) = (there.is_empty(), at.get(place.commit.as_str()));
                for (test, _) in reads {
                    if there.contains(test) { continue; }
                    there.insert(test.clone());
                    if let Some(n) = n.filter(|_| !first) { reds.0.entry(test.clone()).or_default().came = Some(*n); }
                }
            }
            Event::Answered(Proof { check: Check::Test(t), place, answer: a @ (Answer::Passed | Answer::Failed), .. }) => answered(t, &place.commit, *a == Answer::Passed),
            Event::PassedBatch(b) => b.tests.iter().for_each(|t| answered(&t.test, &b.place.commit, true)),
            _ => {}
        }
    })?;
    if let Some(said) = tail.strange() { return Err(Fault(format!("{}: {said}", log.display()))); }
    Ok(reds)
}

/// Answers written before the row of their commit are kept this many commits deep, as in
/// [`crate::behind`]: until the commit lands they say nothing about main, and after, they are its own.
const EARLY_MAX: usize = 1024;

/// The answers of the head the log is at, folded row by row: [`on`]'s verdict for that one commit
/// without a second read of the log. `fleet q main` says of main's head how many of its listed tests
/// have an answer that holds there — the same greens, reds and inputs the release asks of a commit.
#[derive(Debug, Default)]
pub struct Now {
    /// The newest commit that landed: the head the log is at.
    head: Option<Oid>,
    /// Every commit that landed, so an answer of an older head is not taken for the head's.
    landed: HashSet<Oid>,
    /// The newest commit whose tests were listed, and the reads it left standing.
    listed: Option<Oid>,
    reads: Reads,
    /// Answers on one test and non-empty inputs, wherever they ran: [`on`]'s `same`, row by row.
    same: HashMap<(TestId, String), History>,
    /// Answers on the head itself, by test: [`on`]'s `here` for the one commit now.
    here: HashMap<TestId, History>,
    /// Answers written before the row of their commit, by that commit and test: drained when it lands.
    early: HashMap<Oid, Vec<(TestId, bool)>>,
    early_order: VecDeque<Oid>,
}

impl Now {
    /// Folds the rows a look brought.
    pub fn read(&mut self, rows: &[Entry]) {
        for row in rows {
            self.take(row);
        }
    }

    /// The newest commit that landed, undo landings too: the head of main the log is at.
    pub fn commit(&self) -> Option<&Oid> {
        self.head.as_ref()
    }

    /// The stand of the head the log is at — [`on`]'s for it — or None while the head was never
    /// listed: nobody can say then what it owes.
    pub fn stand(&self) -> Option<Stand> {
        if self.head.is_none() || self.listed != self.head {
            return None;
        }
        let mut stand = Stand { tests: self.reads.len(), ..Stand::default() };
        for (test, inputs) in &self.reads {
            let there = self.here.get(test).copied().unwrap_or_default();
            let on_same = inputs
                .as_ref()
                .filter(|i| !i.is_empty())
                .and_then(|i| self.same.get(&(test.clone(), i.clone())).copied())
                .unwrap_or_default();
            match (there.verdict(), on_same.verdict()) {
                (Verdict::Red, _) | (_, Verdict::Red) => {
                    stand.red_at_ms = stand.red_at_ms.max(there.red_at_ms).max(on_same.red_at_ms);
                    stand.red.push(test.to_string());
                }
                (Verdict::Green, _) | (_, Verdict::Green) => {}
                (Verdict::Open, Verdict::Open) => stand.open.push(test.to_string()),
            }
        }
        stand.red.sort();
        stand.open.sort();
        Some(stand)
    }

    fn take(&mut self, row: &Entry) {
        match &row.event {
            // Older logs name a landing again for each change that was in it already: the first row
            // is the head's, a repeat says nothing new.
            Event::Landed(l) if !self.landed.contains(&l.place.commit) => {
                let commit = l.place.commit.clone();
                self.landed.insert(commit.clone());
                if self.head.as_ref() != Some(&commit) {
                    // The answers of the head before are of an older commit: they count for it no
                    // more than [`on`] counts them for another.
                    self.here.clear();
                }
                self.head = Some(commit.clone());
                if let Some(answers) = self.early.remove(&commit) {
                    if let Some(pos) = self.early_order.iter().position(|c| *c == commit) {
                        self.early_order.remove(pos);
                    }
                    for (test, passed) in answers {
                        self.here.entry(test).or_default().record(passed, row.at_ms);
                    }
                }
            }
            Event::Listed { place, reads, gone, .. } => {
                // Answers on inputs a test no longer reads are of no head's stand: let them go, so
                // `same` stays the size of what is listed rather than of every digest ever seen.
                for (test, inputs) in reads {
                    if let Some(old) = self.reads.get(test).and_then(|i| i.as_ref()).filter(|i| !i.is_empty() && Some(*i) != inputs.as_ref()) {
                        self.same.remove(&(test.clone(), old.clone()));
                    }
                }
                for test in gone {
                    if let Some(old) = self.reads.remove(test).and_then(|i| i).filter(|i| !i.is_empty()) {
                        self.same.remove(&(test.clone(), old));
                    }
                }
                self.reads.extend(reads.iter().cloned());
                self.listed = Some(place.commit.clone());
            }
            Event::Answered(p) if matches!(p.check, Check::Test(_)) => self.answer(p, row.at_ms),
            Event::PassedBatch(b) => {
                for item in &b.tests {
                    self.test_answer(&item.test, &b.place.commit, item.inputs.as_deref(), true, row.at_ms);
                }
            }
            _ => {}
        }
    }

    /// One test's answer, wherever it ran: `same` always and in log order, `here` when it is the
    /// head's own, `early` when its commit has not landed yet.
    fn answer(&mut self, p: &Proof, at_ms: u64) {
        let Check::Test(t) = &p.check else { return };
        if matches!(p.answer, Answer::NotAnswered(_)) {
            return;
        }
        self.test_answer(t, &p.place.commit, p.inputs.as_deref(), p.answer == Answer::Passed, at_ms);
    }

    fn test_answer(&mut self, t: &TestId, commit: &Oid, inputs: Option<&str>, passed: bool, at_ms: u64) {
        if let Some(inputs) = inputs.filter(|i| !i.is_empty()) {
            self.same.entry((t.clone(), inputs.to_owned())).or_default().record(passed, at_ms);
        }
        if self.head.as_ref() == Some(commit) {
            self.here.entry(t.clone()).or_default().record(passed, at_ms);
        } else if !self.landed.contains(commit) {
            self.push_early(commit, t.clone(), passed);
        }
    }

    fn push_early(&mut self, commit: &Oid, test: TestId, passed: bool) {
        if !self.early.contains_key(commit) {
            if self.early_order.len() >= EARLY_MAX {
                if let Some(old) = self.early_order.pop_front() {
                    self.early.remove(&old);
                }
            }
            self.early_order.push_back(commit.clone());
        }
        self.early.entry(commit.clone()).or_default().push((test, passed));
    }
}

/// When the log was last closed and began anew without what no reader of main asks for any more ([`crate::fold`]). None: no
/// closed one lies beside it.
fn closed_ms(log: &Path) -> Result<Option<u64>, Fault> {
    let fault = |e: std::io::Error| Fault(format!("{}: {e}", log.display()));
    let begins = format!("{}.until-", log.file_name().unwrap_or_default().to_string_lossy());
    let mut last = None;
    for file in std::fs::read_dir(log.parent().unwrap_or(Path::new("."))).map_err(fault)? {
        let name = file.map_err(fault)?.file_name();
        let ms = name.to_str().and_then(|n| n.strip_prefix(&begins)?.split('.').next()?.parse().ok());
        last = last.max(ms);
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn place_of(commit: &str, parent: &str) -> Value {
        json!({"commit": commit, "tree": commit, "parent": parent})
    }

    fn test_id(name: &str) -> Value {
        json!(["p", "s", name])
    }

    fn proof_row(commit: &str, parent: &str, check: Value, answer: Value, inputs: Option<&str>) -> Value {
        json!({"answered": {"check": check, "place": place_of(commit, parent), "answer": answer, "inputs": inputs,
            "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}})
    }

    fn write_log(tag: &str, rows: &[(u64, Value)], fold_at: Option<u64>) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("answered-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("toy.jsonl");
        let text: String = rows.iter().enumerate().map(|(n, (at, e))| json!({"seq": n + 1, "at_ms": at, "event": e}).to_string() + "\n").collect();
        std::fs::write(&log, text).unwrap();
        if let Some(fold) = fold_at {
            std::fs::write(dir.join(format!("toy.jsonl.until-{fold}.zst")), "").unwrap();
        }
        (dir, log)
    }

    /// danger: false-green: what goes to the public waits for every test. The log leaves out what no reader of main asks for from
    /// time to time, listings too, and an old commit's list of three tests is then one of the one test that is left, and green.
    #[test]
    fn a_commit_whose_list_was_thinned_is_not_known_and_one_without_every_answer_is_open() {
        let (old, new, parent) = ("a".repeat(40), "b".repeat(40), "f".repeat(40));
        let fold = 100 * YOUNG_MS;
        let rows = [
            (1, json!({"listed": {"place": place_of(&old, &parent), "reads": [[test_id("one"), "x"]]}})),
            (2, proof_row(&old, &parent, json!({"test": test_id("one")}), json!("passed"), Some("x"))),
            (fold, json!({"listed": {"place": place_of(&new, &parent), "reads": [[test_id("two"), "y"], [test_id("three"), "z"]]}})),
            (fold + 1, proof_row(&new, &parent, json!({"test": test_id("two")}), json!("passed"), Some("y"))),
        ];
        let (dir, log) = write_log("thinned", &rows, Some(fold));
        let said = on(&log, &[old, new.clone()], fold + 2);
        let _ = std::fs::remove_dir_all(&dir);
        // "one" passed on the same inputs at the commit before.
        assert_eq!(said.unwrap(), BTreeMap::from([(new, Stand { tests: 3, red: vec![], open: vec!["p s three".into()], red_at_ms: 0 })]));
    }

    /// danger: false-green: red+green on the same commit or borrowed inputs is green only after at least two greens follow the
    /// latest red; red with fewer than two greens after it stays RED (never green, never stuck open); empty inputs lend nothing.
    #[test]
    fn red_and_green_requires_two_greens_after_red_and_empty_inputs_lend_nothing() {
        let (a, b, c, d, p) = ("a".repeat(40), "b".repeat(40), "c".repeat(40), "d".repeat(40), "f".repeat(40));
        let ans = |sha: &str, t: &str, answer: &str, inputs: &str| proof_row(sha, &p, json!({"test": test_id(t)}), json!(answer), Some(inputs));
        let list = |sha: &str, reads: Value, gone: Value| json!({"listed": {"place": place_of(sha, &p), "reads": reads, "gone": gone}});
        let base_reads = json!([[test_id("one_green_after_red"), "d1"], [test_id("two_greens_after_red"), "d2"], [test_id("red_after_green"), "d3"], [test_id("empty_in"), ""]]);
        let five_reads = json!([[test_id("one_green_after_red"), "d1"], [test_id("two_greens_after_red"), "d2"], [test_id("red_after_green"), "d3"], [test_id("empty_in"), ""], [test_id("pre_green_does_not_count"), "d4"]]);
        let rows = [
            (1, list(&a, base_reads, json!([]))),
            (2, ans(&a, "one_green_after_red", "failed", "d1")),
            (3, ans(&a, "two_greens_after_red", "failed", "d2")),
            (4, ans(&a, "two_greens_after_red", "passed", "d2")),
            (5, ans(&a, "two_greens_after_red", "passed", "d2")),
            (6, ans(&a, "red_after_green", "passed", "d3")),
            (7, ans(&a, "red_after_green", "failed", "d3")),
            (8, ans(&a, "empty_in", "passed", "")),
            (9, list(&b, five_reads.clone(), json!([]))),
            (10, ans(&b, "one_green_after_red", "passed", "d1")),
            (11, ans(&b, "pre_green_does_not_count", "passed", "d4")),
            (12, ans(&b, "pre_green_does_not_count", "failed", "d4")),
            (13, ans(&b, "pre_green_does_not_count", "passed", "d4")),
            (14, list(&c, five_reads, json!([]))),
            (15, ans(&c, "borrowed_recovered", "failed", "d5")),
            (16, list(&d, json!([[test_id("borrowed_recovered"), "d5"]]), json!([test_id("one_green_after_red"), test_id("two_greens_after_red"), test_id("red_after_green"), test_id("empty_in"), test_id("pre_green_does_not_count")]))),
            (17, ans(&d, "borrowed_recovered", "passed", "d5")),
            (18, ans(&d, "borrowed_recovered", "passed", "d5")),
        ];
        let (dir, log) = write_log("same", &rows, None);
        let said = on(&log, &[a.clone(), b.clone(), c.clone(), d.clone()], 100).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(said.get(&a), Some(&Stand { tests: 4, red: vec!["p s one_green_after_red".into(), "p s red_after_green".into()], open: vec![], red_at_ms: 7 }));
        assert_eq!(said.get(&c), Some(&Stand { tests: 5, red: vec!["p s one_green_after_red".into(), "p s pre_green_does_not_count".into(), "p s red_after_green".into()], open: vec!["p s empty_in".into()], red_at_ms: 12 }));
        assert_eq!(said.get(&d), Some(&Stand { tests: 1, red: vec![], open: vec![], red_at_ms: 0 }));
    }

    /// danger: release: an unfolded log has never dropped any rows, so a commit listed more than `YOUNG_MS` ago must still
    /// be returned with its Stand instead of silently discarded and blocking releases.
    #[test]
    fn unfolded_log_keeps_commits_listed_older_than_young_ms() {
        let (commit, parent) = ("c".repeat(40), "f".repeat(40));
        let rows = [
            (1_000u64, json!({"listed": {"place": place_of(&commit, &parent), "reads": [[test_id("one"), "d1"]]}})),
            (2_000u64, proof_row(&commit, &parent, json!({"test": test_id("one")}), json!("passed"), Some("d1"))),
        ];
        let (dir, log) = write_log("unfolded", &rows, None);
        let said = on(&log, std::slice::from_ref(&commit), 1_000 + 10 * YOUNG_MS).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(said, BTreeMap::from([(commit, Stand { tests: 1, ..Stand::default() })]));
    }

    /// danger: false-green: required project checks refuse missing, NotAnswered, and swap-without-scan commits while honoring
    /// `.`-only commits whose parent built and a clean secret scan on the exact same `(tree, parent)`.
    #[test]
    fn required_checks_refuse_missing_not_answered_and_swap_without_scan_and_honor_same_tree_parent_scan() {
        let sha = |ch: char| ch.to_string().repeat(40);
        let (p0, base, doc_ok, swapped, direct_push, na_doc, unbuilt_parent, doc_unbuilt) =
            (sha('f'), sha('1'), sha('2'), sha('3'), sha('4'), sha('5'), sha('6'), sha('7'));
        let (same_place, same_tree_diff_parent, diff_tree_same_parent) = (sha('8'), sha('9'), sha('a'));
        let place_with = |c: &str, t: &str, p: &str| json!({"commit": c, "tree": t, "parent": p});
        let land = |c: &str, p: &str, change: &str, parts: &[&str], waited: &[&str]| json!({
            "landed": {"change": change, "author": "a", "place": place_of(c, p),
                "touched": {"paths": [], "parts": parts}, "chosen": [], "asked_at_ms": 1,
                "waited": waited.iter().map(|w| json!({"on": w, "ms": 1})).collect::<Vec<_>>(), "undoes": null}
        });
        let mut events = Vec::new();
        let add = |events: &mut Vec<Value>, c: &str, p: &str, change: &str, parts: &[&str], waited: &[&str], checks: &[(Value, Value)]| {
            events.push(land(c, p, change, parts, waited));
            events.push(json!({"listed": {"place": place_of(c, p), "reads": [[test_id("one"), null]]}}));
            events.push(proof_row(c, p, json!({"test": test_id("one")}), json!("passed"), None));
            for (chk, ans) in checks {
                events.push(proof_row(c, p, chk.clone(), ans.clone(), None));
            }
        };
        let (ok, ty, sec, lin) = (json!("passed"), json!({"types": ["rust/crates/a"]}), json!("secrets"), json!("lints"));
        add(&mut events, &base, &p0, "lane/base", &["rust/crates/a"], &["types"], &[(ty.clone(), ok.clone()), (sec.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        add(&mut events, &doc_ok, &base, "lane/doc", &["."], &[], &[(sec.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        add(&mut events, &swapped, &doc_ok, "lane/swap", &["rust/crates/a"], &["types", "swap"], &[(ty.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        add(&mut events, &direct_push, &swapped, &direct_push, &["rust/crates/a"], &[], &[(ty.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        add(&mut events, &na_doc, &direct_push, "lane/nadoc", &["."], &[], &[(ty.clone(), json!({"not_answered": "timeout"})), (sec.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        // Exact same `(tree, parent)` as `base` reuses `base`'s clean secrets pass; changing either tree or parent does not.
        for (c, t, p) in [(&same_place, &base, &p0), (&same_tree_diff_parent, &base, &doc_ok), (&diff_tree_same_parent, &diff_tree_same_parent, &p0)] {
            let pl = place_with(c, t, p);
            events.push(json!({"listed": {"place": pl, "reads": [[test_id("one"), null]]}}));
            for chk in [json!({"test": test_id("one")}), ty.clone(), lin.clone()] {
                events.push(json!({"answered": {"check": chk, "place": pl, "answer": "passed", "inputs": null, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}}));
            }
        }
        events.push(land(&unbuilt_parent, &na_doc, "lane/unbuilt", &["rust/crates/a"], &[]));
        add(&mut events, &doc_unbuilt, &unbuilt_parent, "lane/doc2", &["."], &[], &[(sec, ok.clone()), (lin, ok)]);
        let rows: Vec<(u64, Value)> = events.into_iter().enumerate().map(|(n, e)| ((n as u64 + 1) * 1000, e)).collect();
        let (dir, log) = write_log("req", &rows, None);
        let req = RequiredChecks { types: true, lints: true, secrets: true };
        let wanted = vec![base.clone(), doc_ok.clone(), swapped.clone(), direct_push.clone(), na_doc.clone(), doc_unbuilt.clone(),
            same_place.clone(), same_tree_diff_parent.clone(), diff_tree_same_parent.clone()];
        let said = on_with_checks(&log, &wanted, 100_000, req, &[]).unwrap().stands;
        let _ = std::fs::remove_dir_all(&dir);
        for (commit, open) in [
            (&base, vec![]),
            (&doc_ok, vec![]),
            (&swapped, vec![CHECK_SECRETS.into()]),
            (&direct_push, vec![CHECK_SECRETS.into()]),
            (&na_doc, vec![CHECK_TYPES.into()]),
            (&doc_unbuilt, vec![CHECK_TYPES.into()]),
            (&same_place, vec![]),
            (&same_tree_diff_parent, vec![CHECK_SECRETS.into()]),
            (&diff_tree_same_parent, vec![CHECK_SECRETS.into()]),
        ] {
            assert_eq!(said.get(commit), Some(&Stand { tests: 1, open, ..Stand::default() }), "commit {commit}");
        }
    }

    /// danger: false-green: `fleet q main` says how many of the head's tests have answered; a test that
    /// did not run again on the same inputs still counts, one with no answer does not, and the head's
    /// own red is its own.
    #[test]
    fn now_says_the_stand_of_the_head_the_log_is_at() {
        let (a, b, c, p) = ("a".repeat(40), "b".repeat(40), "c".repeat(40), "f".repeat(40));
        let (t1, t2, t3, t4) = (test_id("one"), test_id("two"), test_id("three"), test_id("four"));
        let check = |t: &Value| json!({"test": t.clone()});
        let landed = |sha: &str| json!({"landed": {"change": "lane/x", "author": "a", "place": place_of(sha, &p),
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": 1, "waited": []}});
        let listed = |sha: &str, reads: Value| json!({"listed": {"place": place_of(sha, &p), "reads": reads, "gone": []}});
        let rows = [
            (1, landed(&a)),
            (2, listed(&a, json!([[t1.clone(), "d1"], [t2.clone(), "d2"]]))),
            (3, proof_row(&a, &p, check(&t1), json!("passed"), Some("d1"))),
            (4, proof_row(&a, &p, check(&t2), json!("passed"), Some("d2"))),
            // b lands with three more tests: one and two hold by their inputs, three and four have no answer.
            (5, landed(&b)),
            (6, listed(&b, json!([[t1.clone(), "d1"], [t2.clone(), "d2"], [t3.clone(), "d3"], [t4.clone(), "d4"]]))),
            // c's answer for three comes before its landing row, and counts when it lands.
            (7, proof_row(&c, &p, check(&t3), json!("passed"), Some("d3"))),
            (8, landed(&c)),
            (9, listed(&c, json!([[t1.clone(), "d1"], [t2.clone(), "d2"], [t3.clone(), "d3"], [t4.clone(), "d4"]]))),
            // And its own red for one is its own: the pass on a's inputs does not cover it.
            (10, proof_row(&c, &p, check(&t1), json!("failed"), Some("d1"))),
        ];
        let (dir, log) = write_log("now", &rows, None);
        let rows = crate::log::read(&log).unwrap();
        let mut now = Now::default();
        now.read(&rows[..9]);
        let stand = now.stand().expect("the head is listed");
        assert_eq!((stand.tests, stand.red.len(), stand.open.len()), (4, 0, 1), "{stand:?}");
        assert_eq!(stand.open, ["p s four"]);
        now.read(&rows[9..]);
        let stand = now.stand().unwrap();
        assert_eq!((stand.tests, stand.red, stand.open), (4, vec!["p s one".to_owned()], vec!["p s four".to_owned()]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
