//! Whether every suite of the project has answered on one commit, and none red: what may go out is asked here. The log is the
//! one that `fleet q main` reads, which says what is red on main now and not what nobody has answered on a commit.

use crate::behind::{UNTOUCHED, UNTOUCHED_YOUNG};
use crate::enter::parts;
use crate::fold::YOUNG_MS;
use crate::joined::Builds;
use crate::kinds::{Answer, Check, Digest, Fault, Oid, Place, Project, Proof, TestId};
use crate::log::{self, Catalog, Entry, Event, IncrementalCache, Strange, Tail, SCAN_BUF_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

mod one;
pub(crate) use one::newest_green;
pub use one::{one, One, State};

/// The tests a commit was listed with, and those of them that keep it in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    pub tests: Vec<(TestId, Option<Digest>, Option<bool>)>,
}

/// What the log says of some commits.
#[derive(Debug, Default)]
pub struct Said {
    pub stands: BTreeMap<String, Stand>,
    /// Those that landed on main. One that is here and has no stand never had its whole list asked.
    pub landed: BTreeSet<String>,
}

type Reads = HashMap<TestId, Option<Digest>>;

/// Answer sequence for one check on a commit or on one non-empty inputs digest.
///
/// The landing log (`Event::Answered(Proof)`) does not tag whether a pass is a confirm/flake repeat (and `Event::Shaky` is
/// retired), so the latest answer stands and after any red it is green only once at least two greens follow that red.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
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

/// Answers by (commit or inputs digest, check). Nearly all are passes with no red before them: each of those is one bit, and
/// only a check that was ever red keeps its [`History`]. After a first red nothing of the passes before it is asked.
#[derive(Default)]
struct Tally {
    clean: HashMap<(u32, u32), u64>,
    red: HashMap<(u32, u32), History>,
}

impl Tally {
    fn record(&mut self, by: u32, check: u32, passed: bool, at_ms: u64) {
        let (word, bit) = ((by, check / 64), 1u64 << (check % 64));
        if let Some(history) = self.red.get_mut(&(by, check)) {
            history.record(passed, at_ms);
        } else if passed {
            *self.clean.entry(word).or_default() |= bit;
        } else {
            if let Some(bits) = self.clean.get_mut(&word) {
                *bits &= !bit;
            }
            self.red.entry((by, check)).or_default().record(false, at_ms);
        }
    }

    fn get(&self, by: u32, check: u32) -> History {
        let clean = || self.clean.get(&(by, check / 64)).is_some_and(|bits| bits & (1u64 << (check % 64)) != 0);
        self.red.get(&(by, check)).copied().unwrap_or_else(|| History { latest: clean().then_some(true), ..History::default() })
    }

}

/// Bounded LRU cache of incrementally folded landing-log answer state shared across `on` and `on_with_checks`.
const ANSWERED_CACHE_CAP: usize = 8;
const NO_INPUT: u32 = u32::MAX;
// The project checks' numbers beside the tests' own, which count up from 0.
const TYPES: u32 = u32::MAX;
const LINTS: u32 = u32::MAX - 1;
const SECRETS: u32 = u32::MAX - 2;

struct ListedDelta {
    at_ms: u64,
    commit: u32,
    tree: u32,
    parent: u32,
    reads: Vec<(u32, u32)>,
    gone: Vec<u32>,
}

#[derive(Default)]
struct AnsweredState {
    passed: Strange,
    catalog: Catalog,
    oids: Vec<Oid>,
    oid_idx: HashMap<Oid, u32>,
    tests: Vec<TestId>,
    test_idx: HashMap<TestId, u32>,
    inputs: Vec<Digest>,
    input_idx: HashMap<Digest, u32>,
    builds: Builds,
    landed: HashSet<u32>,
    landed_not_built: HashSet<u32>,
    listed_deltas: Vec<ListedDelta>,
    listed_last: HashMap<u32, usize>,
    here: Tally,
    /// By what the test read, for each stretch of main. There is one, 0, but in a reading for one commit ([`one`]).
    same: HashMap<u32, Tally>,
    close: Option<one::Close>,
    not_answered: HashSet<(u32, u32)>,
    secrets_by_place: HashMap<(u32, u32), History>,
    /// For a landing put on a newer main after its checks: the `(tree, parent)` of the place its secrets look was made at,
    /// keyed by the landed commit. A green secrets answer there satisfies the landed commit's secrets check. Absent: the look
    /// was made at the landed place itself. See [`Landed::looked_at`].
    looked_at: HashMap<u32, (u32, u32)>,
}

impl AnsweredState {
    fn intern_oid(&mut self, oid: &Oid) -> u32 {
        if let Some(&idx) = self.oid_idx.get(oid) {
            return idx;
        }
        let idx = self.oids.len() as u32;
        self.oids.push(oid.clone());
        self.oid_idx.insert(oid.clone(), idx);
        idx
    }

    fn intern_test(&mut self, test: &TestId) -> u32 {
        if let Some(&idx) = self.test_idx.get(test) {
            return idx;
        }
        let idx = self.tests.len() as u32;
        self.tests.push(test.clone());
        self.test_idx.insert(test.clone(), idx);
        idx
    }

    fn intern_input(&mut self, input: Option<&Digest>) -> u32 {
        let Some(inp) = input.filter(|s| !s.is_empty()) else {
            return NO_INPUT;
        };
        // No digest: the runner's word that it did not look. For one commit nothing is known by it.
        if self.close.is_some() && [UNTOUCHED, UNTOUCHED_YOUNG].contains(&inp.as_str()) {
            return NO_INPUT;
        }
        if let Some(&idx) = self.input_idx.get(inp) {
            return idx;
        }
        let idx = self.inputs.len() as u32;
        self.inputs.push(inp.clone());
        self.input_idx.insert(inp.clone(), idx);
        idx
    }

    fn record_answer(&mut self, commit: u32, check: u32, input: u32, passed: bool, at_ms: u64) {
        self.here.record(commit, check, passed, at_ms);
        if input == NO_INPUT {
            return;
        }
        match (self.stretch(commit), &mut self.close) {
            (None, Some(close)) => close.wait(commit, (input, check, passed, at_ms)),
            (stretch, _) => self.same.entry(stretch.unwrap_or(0)).or_default().record(input, check, passed, at_ms),
        }
    }

    /// Which stretch of main a commit is in. None: it is in none yet.
    fn stretch(&self, commit: u32) -> Option<u32> {
        self.close.as_ref().map_or(Some(0), |c| c.stretch(commit))
    }

    /// What was answered where the test read the same, in that stretch.
    fn on_same(&self, stretch: Option<u32>, input: u32, check: u32) -> History {
        let there = stretch.filter(|_| input != NO_INPUT).and_then(|s| self.same.get(&s));
        there.map(|t| t.get(input, check)).unwrap_or_default()
    }

    /// The tests as they stood after this listing, each with what it reads.
    fn reads_at(&self, listing: usize) -> HashMap<u32, u32> {
        let mut now = HashMap::new();
        for delta in &self.listed_deltas[..=listing] {
            now.extend(delta.reads.iter().copied());
            for gone in &delta.gone {
                now.remove(gone);
            }
        }
        now
    }

    fn take(&mut self, row: &Entry) {
        if matches!(&row.event, Event::Landed(_) | Event::Answered(Proof { check: Check::Types(_), .. })) {
            self.builds.read(std::slice::from_ref(row));
        }
        match &row.event {
            Event::Landed(l) => {
                let c = self.intern_oid(&l.place.commit);
                self.landed.insert(c);
                if !parts::built(&l.touched.parts) {
                    self.landed_not_built.insert(c);
                }
                if let Some(looked) = l.looked_at.as_ref() {
                    let tree = self.intern_oid(&looked.tree);
                    let parent = self.intern_oid(&looked.parent);
                    self.looked_at.insert(c, (tree, parent));
                }
                if let Some(close) = &mut self.close {
                    let (stretch, early) = close.landed(c, l);
                    for (input, check, passed, at_ms) in early {
                        self.same.entry(stretch).or_default().record(input, check, passed, at_ms);
                    }
                }
            }
            Event::Listed { place, reads, gone, .. } => {
                let commit = self.intern_oid(&place.commit);
                let tree = self.intern_oid(&place.tree);
                let parent = self.intern_oid(&place.parent);
                let mut d_reads = Vec::with_capacity(reads.len());
                for (t, inp) in reads {
                    let ti = self.intern_test(t);
                    let ii = self.intern_input(inp.as_ref());
                    d_reads.push((ti, ii));
                }
                let mut d_gone = Vec::with_capacity(gone.len());
                for t in gone {
                    d_gone.push(self.intern_test(t));
                }
                let idx = self.listed_deltas.len();
                self.listed_deltas.push(ListedDelta {
                    at_ms: row.at_ms,
                    commit,
                    tree,
                    parent,
                    reads: d_reads,
                    gone: d_gone,
                });
                self.listed_last.insert(commit, idx);
            }
            Event::Answered(Proof { check, place, answer: Answer::NotAnswered(_), .. }) => {
                let c = self.intern_oid(&place.commit);
                match check {
                    Check::Types(_) => drop(self.not_answered.insert((c, TYPES))),
                    Check::Lints => drop(self.not_answered.insert((c, LINTS))),
                    Check::Secrets => drop(self.not_answered.insert((c, SECRETS))),
                    Check::Test(_) => {}
                }
            }
            Event::Answered(p) => {
                let c = self.intern_oid(&p.place.commit);
                let passed = p.answer == Answer::Passed;
                match &p.check {
                    Check::Test(t) => {
                        let ti = self.intern_test(t);
                        let ii = self.intern_input(p.inputs.as_ref());
                        self.record_answer(c, ti, ii, passed, row.at_ms);
                    }
                    Check::Types(_) => self.record_answer(c, TYPES, NO_INPUT, passed, row.at_ms),
                    Check::Lints => self.record_answer(c, LINTS, NO_INPUT, passed, row.at_ms),
                    Check::Secrets => {
                        let tree = self.intern_oid(&p.place.tree);
                        let parent = self.intern_oid(&p.place.parent);
                        self.secrets_by_place.entry((tree, parent)).or_default().record(passed, row.at_ms);
                        self.record_answer(c, SECRETS, NO_INPUT, passed, row.at_ms);
                    }
                }
            }
            Event::PassedBatch(b) => {
                let c = self.intern_oid(&b.place.commit);
                for item in &b.tests {
                    let ti = self.intern_test(&item.test);
                    let ii = self.intern_input(item.inputs.as_ref());
                    self.record_answer(c, ti, ii, true, row.at_ms);
                }
            }
            _ => {}
        }
    }
}

fn answered_cache() -> &'static IncrementalCache<AnsweredState> {
    static CACHE: OnceLock<IncrementalCache<AnsweredState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(ANSWERED_CACHE_CAP)
    })
}

fn scan_answered_delta(path: &Path, file: &mut File, read_to: &mut u64, state: &mut AnsweredState) -> Result<(), Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    file.seek(SeekFrom::Start(*read_to)).map_err(|e| fault(e.to_string()))?;
    let mut from = BufReader::with_capacity(SCAN_BUF_BYTES, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        let (seq, decoded) = log::whole(&line, &state.catalog, &mut |kind| log::pass(&mut state.passed, kind))
            .map_err(|e| fault(format!("the line at byte {}: {e}", *read_to)))?;
        if let Some(close) = &mut state.close {
            close.follows(seq, decoded.as_ref().map(|e| e.at_ms)).map_err(fault)?;
        }
        if let Some(entry) = decoded {
            if let Event::Listed { reads, gone, .. } = &entry.event {
                state.catalog.observe_listed(reads, gone);
            }
            state.take(&entry);
        }
        *read_to += read as u64;
    }
    Ok(())
}

/// Like [`on`], and also enforces every project check enabled in `required`. A commit of main that no round listed is judged by
/// its [`OwnRun`], by the same rule: each answer of it follows what the log says of that commit, and a red there still wants two
/// greens after it.
pub fn on_with_checks(log: &Path, commits: &[String], _now_ms: u64, required: RequiredChecks, own: &[OwnRun]) -> Result<Said, Fault> {
    answered_cache().read(
        log,
        |file, read_to, state| scan_answered_delta(log, file, read_to, state),
        |state| render_answered(log, state, commits, required, own),
    )?
}

fn render_answered(log: &Path, state: &AnsweredState, commits: &[String], required: RequiredChecks, own: &[OwnRun]) -> Result<Said, Fault> {
    if let Some(said) = log::say(&state.passed) {
        return Err(Fault(format!("{}: {said}", log.display())));
    }
    let asked: HashMap<&str, &String> = commits.iter().map(|c| (c.as_str(), c)).collect();
    let mut landed = BTreeSet::new();
    let mut wanted_listed_idxs: HashMap<usize, (&String, u32)> = HashMap::new();
    for &c in asked.values() {
        let Ok(oid) = Oid::try_from(c.clone()) else { continue };
        let Some(&cid) = state.oid_idx.get(&oid) else { continue };
        if state.landed.contains(&cid) {
            landed.insert(c.clone());
        }
        if let Some(&delta_idx) = state.listed_last.get(&cid) {
            wanted_listed_idxs.insert(delta_idx, (c, cid));
        }
    }

    // Asked after the log was read: one closed meanwhile only leaves more out. None: never folded, so all rows are intact.
    let whole_from = closed_ms(log)?.map_or(0, |at| at.saturating_sub(YOUNG_MS));

    // Overlay `own` runs without mutating cached log state.
    let mut own_listed: BTreeMap<&String, (Option<u32>, Place, Reads)> = BTreeMap::new();
    let mut own_here: HashMap<(&String, TestId), History> = HashMap::new();
    let mut own_same: HashMap<(TestId, Digest), History> = HashMap::new();
    for w in own {
        let Some(&c) = asked.get(w.place.commit.as_str()) else { continue };
        let cid = state.oid_idx.get(&w.place.commit).copied();
        if !landed.contains(c) {
            continue;
        }
        // Where a round of main listed it, the log's own list and what it says of equal inputs stand, and these answers fill what is open.
        let listed = cid.is_some_and(|id| state.listed_last.contains_key(&id));
        let reads = w.tests.iter().map(|(t, inputs, passed)| (t.clone(), inputs.clone().filter(|_| passed.is_some()))).collect();
        own_listed.insert(c, (cid, w.place.clone(), reads));
        for (t, inputs, passed) in &w.tests {
            let Some(passed) = *passed else { continue };
            let base_here = cid
                .and_then(|id| state.test_idx.get(t).map(|&ti| state.here.get(id, ti)))
                .unwrap_or_default();
            own_here.entry((c, t.clone())).or_insert(base_here).record_after(passed, w.at_ms);
            if let Some(inp) = inputs.as_ref().filter(|i| !listed && !i.is_empty()) {
                let base_same = state
                    .test_idx
                    .get(t)
                    .and_then(|&ti| state.input_idx.get(inp).map(|&ii| state.on_same(Some(0), ii, ti)))
                    .unwrap_or_default();
                own_same.entry((t.clone(), inp.clone())).or_insert(base_same).record_after(passed, w.at_ms);
            }
        }
    }

    let mut stands = BTreeMap::new();
    let finish_required = |c_oid: Option<u32>, place: &Place, stand: &mut Stand| {
        let not_built = c_oid.is_some_and(|id| state.landed_not_built.contains(&id));
        for (check_name, key, is_required) in [
            (CHECK_TYPES, TYPES, required.types),
            (CHECK_LINTS, LINTS, required.lints),
            (CHECK_SECRETS, SECRETS, required.secrets),
        ] {
            let told = c_oid.map(|id| state.here.get(id, key)).unwrap_or_default();
            let (verdict, red_at_ms) = if check_name == CHECK_SECRETS {
                let own = told.verdict();
                match own {
                    Verdict::Open => {
                        c_oid
                            .and_then(|id| state.looked_at.get(&id).copied())
                            .and_then(|(tr, pa)| state.secrets_by_place.get(&(tr, pa)))
                            .map(|h| (h.verdict(), h.red_at_ms))
                            .unwrap_or((own, told.red_at_ms))
                    }
                    other => (other, told.red_at_ms),
                }
            } else {
                (told.verdict(), told.red_at_ms)
            };
            match verdict {
                Verdict::Red => {
                    stand.red_at_ms = stand.red_at_ms.max(red_at_ms);
                    stand.red.push(check_name.to_owned());
                }
                Verdict::Green => {}
                Verdict::Open if is_required => {
                    let satisfied = !c_oid.is_some_and(|id| state.not_answered.contains(&(id, key)))
                        && match check_name {
                            CHECK_TYPES => not_built && state.builds.built_through(&place.commit),
                            CHECK_SECRETS => {
                                let own = state
                                    .oid_idx
                                    .get(&place.tree)
                                    .zip(state.oid_idx.get(&place.parent))
                                    .and_then(|(&tr, &pa)| state.secrets_by_place.get(&(tr, pa)).copied())
                                    .unwrap_or_default();
                                own.verdict() == Verdict::Green
                            }
                            _ => false,
                        };
                    if !satisfied {
                        stand.open.push(check_name.to_owned());
                    }
                }
                Verdict::Open => {}
            }
        }
        stand.red.sort();
        stand.open.sort();
    };

    if let Some(&max_idx) = wanted_listed_idxs.keys().max() {
        let mut cur: HashMap<u32, u32> = HashMap::new();
        for (idx, delta) in state.listed_deltas[..=max_idx].iter().enumerate() {
            for &(ti, ii) in &delta.reads {
                cur.insert(ti, ii);
            }
            for &ti in &delta.gone {
                cur.remove(&ti);
            }
            let Some(&(c, cid)) = wanted_listed_idxs.get(&idx) else { continue };
            if delta.at_ms < whole_from || cur.is_empty() {
                continue;
            }
            let place = Place {
                commit: state.oids[delta.commit as usize].clone(),
                tree: state.oids[delta.tree as usize].clone(),
                parent: state.oids[delta.parent as usize].clone(),
            };
            let mut stand = Stand { tests: cur.len(), ..Stand::default() };
            let stretch = state.stretch(cid);
            for (&ti, &ii) in &cur {
                let test = &state.tests[ti as usize];
                let there = own_here
                    .get(&(c, test.clone()))
                    .copied()
                    .unwrap_or_else(|| state.here.get(cid, ti));
                let from_own = if ii != NO_INPUT && !own_same.is_empty() { own_same.get(&(test.clone(), state.inputs[ii as usize].clone())).copied() } else { None };
                let on_same = from_own.unwrap_or_else(|| state.on_same(stretch, ii, ti));
                match (there.verdict(), on_same.verdict()) {
                    (Verdict::Red, _) | (_, Verdict::Red) => {
                        stand.red_at_ms = stand.red_at_ms.max(there.red_at_ms).max(on_same.red_at_ms);
                        stand.red.push(test.to_string());
                    }
                    (Verdict::Green, _) | (_, Verdict::Green) => {}
                    (Verdict::Open, Verdict::Open) => stand.open.push(test.to_string()),
                }
            }
            finish_required(Some(cid), &place, &mut stand);
            stands.insert(c.clone(), stand);
        }
    }

    for (c, (cid, place, reads)) in own_listed {
        if reads.is_empty() || stands.contains_key(c) {
            continue;
        }
        let mut stand = Stand { tests: reads.len(), ..Stand::default() };
        for (test, inputs) in reads {
            let ti = state.test_idx.get(&test).copied();
            let there = own_here
                .get(&(c, test.clone()))
                .copied()
                .or_else(|| cid.zip(ti).map(|(id, t)| state.here.get(id, t)))
                .unwrap_or_default();
            let on_same = inputs
                .filter(|i| !i.is_empty())
                .map(|inp| {
                    own_same
                        .get(&(test.clone(), inp.clone()))
                        .copied()
                        .or_else(|| {
                            ti.zip(state.input_idx.get(&inp).copied())
                                .map(|(t, ii)| state.on_same(Some(0), ii, t))
                        })
                        .unwrap_or_default()
                })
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
        finish_required(cid, &place, &mut stand);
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
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Now {
    /// The newest commit that landed: the head the log is at.
    head: Option<Oid>,
    /// Every commit that landed, so an answer of an older head is not taken for the head's.
    #[serde(serialize_with = "crate::log::ser_set")]
    landed: HashSet<Oid>,
    /// The newest commit whose tests were listed, and the reads it left standing.
    listed: Option<Oid>,
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    reads: Reads,
    /// Answers on one test and non-empty inputs, wherever they ran: [`on`]'s `same`, row by row.
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    same: HashMap<(TestId, Digest), History>,
    /// Answers on the head itself, by test: [`on`]'s `here` for the one commit now.
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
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

    pub(crate) fn take(&mut self, row: &Entry) {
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
                    self.test_answer(&item.test, &b.place.commit, item.inputs.as_ref(), true, row.at_ms);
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
        self.test_answer(t, &p.place.commit, p.inputs.as_ref(), p.answer == Answer::Passed, at_ms);
    }

    fn test_answer(&mut self, t: &TestId, commit: &Oid, inputs: Option<&Digest>, passed: bool, at_ms: u64) {
        if let Some(inputs) = inputs.filter(|i| !i.is_empty()) {
            self.same.entry((t.clone(), inputs.clone())).or_default().record(passed, at_ms);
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
        let (same_place, same_tree_diff_parent, diff_tree_same_parent, swap_checked, swap_no_answer, swap_red) =
            (sha('8'), sha('9'), sha('a'), sha('b'), sha('c'), sha('d'));
        let swap_own_red = sha('e');
        // A valid place for the red secrets look: a sha is 40 lower-hex digits and not all zero, so no single repeated
        // digit is free here (0..9,a..f all taken, and 0 repeated is the null oid). 39 zeros then a 1 is a distinct valid one.
        let red_look = "0".repeat(39) + "1";
        let place_with = |c: &str, t: &str, p: &str| json!({"commit": c, "tree": t, "parent": p});
        let land = |c: &str, p: &str, change: &str, parts: &[&str], waited: &[&str]| json!({
            "landed": {"change": change, "author": "a", "place": place_of(c, p),
                "touched": {"paths": [], "parts": parts}, "chosen": [], "asked_at_ms": 1,
                "waited": waited.iter().map(|w| json!({"on": w, "ms": 1})).collect::<Vec<_>>(), "undoes": null}
        });
        let land_look = |c: &str, p: &str, change: &str, parts: &[&str], looked: &Value| json!({
            "landed": {"change": change, "author": "a", "place": place_of(c, p),
                "touched": {"paths": [], "parts": parts}, "chosen": [], "asked_at_ms": 1,
                "waited": [{"on": "swap", "ms": 1}], "undoes": null, "looked_at": looked}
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
        events.push(land_look(&swap_checked, &doc_ok, "lane/swap-checked", &["rust/crates/a"], &place_with(&doc_ok, &doc_ok, &base)));
        events.push(json!({"listed": {"place": place_of(&swap_checked, &doc_ok), "reads": [[test_id("one"), null]]}}));
        events.push(proof_row(&swap_checked, &doc_ok, json!({"test": test_id("one")}), json!("passed"), None));
        events.push(proof_row(&swap_checked, &doc_ok, ty.clone(), ok.clone(), None));
        events.push(proof_row(&swap_checked, &doc_ok, lin.clone(), ok.clone(), None));
        // The green secrets answer at doc_ok's place, which is what `swap_checked`'s look ran at.
        events.push(proof_row(&doc_ok, &base, sec.clone(), ok.clone(), None));
        // `swap_no_answer`'s look ran at a place that has no secrets answer: stays open.
        events.push(land_look(&swap_no_answer, &doc_ok, "lane/swap-no-answer", &["rust/crates/a"], &place_with(&sha('e'), &sha('e'), &base)));
        events.push(json!({"listed": {"place": place_of(&swap_no_answer, &doc_ok), "reads": [[test_id("one"), null]]}}));
        events.push(proof_row(&swap_no_answer, &doc_ok, json!({"test": test_id("one")}), json!("passed"), None));
        events.push(proof_row(&swap_no_answer, &doc_ok, ty.clone(), ok.clone(), None));
        events.push(proof_row(&swap_no_answer, &doc_ok, lin.clone(), ok.clone(), None));
        // `swap_red`'s look ran at a place whose secrets answer is red: stays red.
        events.push(land_look(&swap_red, &doc_ok, "lane/swap-red", &["rust/crates/a"], &place_with(&red_look, &red_look, &base)));
        events.push(json!({"listed": {"place": place_of(&swap_red, &doc_ok), "reads": [[test_id("one"), null]]}}));
        events.push(proof_row(&swap_red, &doc_ok, json!({"test": test_id("one")}), json!("passed"), None));
        events.push(proof_row(&swap_red, &doc_ok, ty.clone(), ok.clone(), None));
        events.push(proof_row(&swap_red, &doc_ok, lin.clone(), ok.clone(), None));
        events.push(proof_row(&red_look, &base, sec.clone(), json!("failed"), None));
        // `swap_own_red`'s OWN place is red for secrets, and its look ran at a place that is green: the own red stands.
        events.push(land_look(&swap_own_red, &doc_ok, "lane/swap-own-red", &["rust/crates/a"], &place_with(&doc_ok, &doc_ok, &base)));
        events.push(json!({"listed": {"place": place_of(&swap_own_red, &doc_ok), "reads": [[test_id("one"), null]]}}));
        events.push(proof_row(&swap_own_red, &doc_ok, json!({"test": test_id("one")}), json!("passed"), None));
        events.push(proof_row(&swap_own_red, &doc_ok, ty.clone(), ok.clone(), None));
        events.push(proof_row(&swap_own_red, &doc_ok, lin.clone(), ok.clone(), None));
        // Its own secrets answer at its own place is red.
        events.push(proof_row(&swap_own_red, &doc_ok, sec.clone(), json!("failed"), None));
        events.push(land(&unbuilt_parent, &na_doc, "lane/unbuilt", &["rust/crates/a"], &[]));
        add(&mut events, &doc_unbuilt, &unbuilt_parent, "lane/doc2", &["."], &[], &[(sec.clone(), ok.clone()), (lin.clone(), ok.clone())]);
        let rows: Vec<(u64, Value)> = events.into_iter().enumerate().map(|(n, e)| ((n as u64 + 1) * 1000, e)).collect();
        let (dir, log) = write_log("req", &rows, None);
        let req = RequiredChecks { types: true, lints: true, secrets: true };
        let wanted = vec![base.clone(), doc_ok.clone(), swapped.clone(), direct_push.clone(), na_doc.clone(), doc_unbuilt.clone(),
            same_place.clone(), same_tree_diff_parent.clone(), diff_tree_same_parent.clone(),
            swap_checked.clone(), swap_no_answer.clone(), swap_red.clone(), swap_own_red.clone()];
        let said = on_with_checks(&log, &wanted, 100_000, req, &[]).unwrap().stands;
        let _ = std::fs::remove_dir_all(&dir);
        for (commit, open, red, red_at_ms) in [
            (&base, vec![], vec![], 0),
            (&doc_ok, vec![], vec![], 0),
            (&swapped, vec![CHECK_SECRETS.into()], vec![], 0),
            (&direct_push, vec![CHECK_SECRETS.into()], vec![], 0),
            (&na_doc, vec![CHECK_TYPES.into()], vec![], 0),
            (&doc_unbuilt, vec![CHECK_TYPES.into()], vec![], 0),
            (&same_place, vec![], vec![], 0),
            (&same_tree_diff_parent, vec![CHECK_SECRETS.into()], vec![], 0),
            (&diff_tree_same_parent, vec![CHECK_SECRETS.into()], vec![], 0),
            // Its look's place passed the secrets look: the secrets check is satisfied.
            (&swap_checked, vec![], vec![], 0),
            // Its look's place has no answer: the secrets check stays open.
            (&swap_no_answer, vec![CHECK_SECRETS.into()], vec![], 0),
            // Its look's place is red: the secrets check stays red; red_at_ms from that history.
            (&swap_red, vec![], vec![CHECK_SECRETS.into()], 56000),
            // Its OWN place is red and its look's place is green: the own red stands.
            (&swap_own_red, vec![], vec![CHECK_SECRETS.into()], 62000),
        ] {
            assert_eq!(said.get(commit), Some(&Stand { tests: 1, open, red, red_at_ms, ..Stand::default() }), "commit {commit}");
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

    /// danger: stuck: `fab release proofs` calls `answered::on_with_checks` on the landing log (237 MiB live);
    /// repeated calls and small appends must reuse an incremental cache rather than re-reading the whole log from byte 0.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_with_checks_warm_reads_do_not_rescan_entire_log() {
        let (a, b, p) = ("1".repeat(40), "2".repeat(40), "f".repeat(40));
        let mut rows: Vec<(u64, Value)> = Vec::new();
        let mut reads = Vec::new();
        for i in 0..800 {
            reads.push(json!([test_id(&format!("t_{i:04}")), format!("digest_{i:04}_padding_0123456789abcdef0123456789abcdef")]));
        }
        rows.push((1, json!({"landed": {"change": "lane/a", "author": "a", "place": place_of(&a, &p),
            "touched": {"paths": [], "parts": ["rust/crates/a"], "dangers": []}, "chosen": [], "asked_at_ms": 1, "waited": []}})));
        rows.push((2, json!({"listed": {"place": place_of(&a, &p), "reads": reads, "gone": []}})));
        for round in 0..10u64 {
            for i in 0..800 {
                let name = format!("t_{i:04}");
                let digest = format!("digest_{i:04}_padding_0123456789abcdef0123456789abcdef");
                if i == 799 {
                    continue;
                }
                rows.push((10 + round * 1000 + i as u64, proof_row(&a, &p, json!({"test": test_id(&name)}), json!("passed"), Some(&digest))));
            }
        }
        let (dir, log) = write_log("warm-rchar", &rows, None);
        let file_len = std::fs::metadata(&log).unwrap().len();
        assert!(file_len > 1_500_000, "fixture log should exceed 1.5 MiB, got {file_len}");

        let req = RequiredChecks::default();
        let cold = on_with_checks(&log, std::slice::from_ref(&a), 100_000, req, &[]).unwrap();
        assert_eq!(cold.stands.get(&a), Some(&Stand { tests: 800, red: vec![], open: vec!["p s t_0799".into()], red_at_ms: 0 }));

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            let warm = on_with_checks(&log, std::slice::from_ref(&a), 100_000, req, &[]).unwrap();
            assert_eq!(warm.stands, cold.stands);
        }
        // Append one new passing row for t_0799 and verify incremental delta closes the open test without rescanning.
        let next_seq = rows.len() + 1;
        let tail_row = json!({"seq": next_seq, "at_ms": 50_000, "event": proof_row(
            &a, &p, json!({"test": test_id("t_0799")}), json!("passed"), Some("digest_0799_padding_0123456789abcdef0123456789abcdef")
        )}).to_string() + "\n";
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(tail_row.as_bytes()).unwrap();
        let after_append = on_with_checks(&log, std::slice::from_ref(&a), 100_000, req, &[]).unwrap();
        let warm_and_delta_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(after_append.stands.get(&a), Some(&Stand { tests: 800, red: vec![], open: vec![], red_at_ms: 0 }));
        assert!(
            warm_and_delta_bytes < 256 * 1024,
            "5 warm calls + 1 small append on a {file_len} B log must read < 256 KiB (read {warm_and_delta_bytes} B)"
        );

        // Rewrite / replace the log with a different commit and confirm full invalidation.
        let rewritten = format!(
            "{}\n{}\n",
            json!({"seq": 1, "at_ms": 1, "event": {"listed": {"place": place_of(&b, &p), "reads": [[test_id("solo"), "d1"]], "gone": []}}}),
            json!({"seq": 2, "at_ms": 2, "event": proof_row(&b, &p, json!({"test": test_id("solo")}), json!("failed"), Some("d1"))})
        );
        let tmp = dir.join("toy.jsonl.tmp");
        std::fs::write(&tmp, rewritten).unwrap();
        std::fs::rename(&tmp, &log).unwrap();
        let after_swap = on_with_checks(&log, &[a.clone(), b.clone()], 100_000, req, &[]).unwrap();
        assert!(!after_swap.stands.contains_key(&a));
        assert_eq!(after_swap.stands.get(&b), Some(&Stand { tests: 1, red: vec!["p s solo".into()], open: vec![], red_at_ms: 2 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: the front held 127 MB of answers, two maps of millions of passes. A pass with no red before it
    /// is a bit; a red after passes still stands until two greens follow it.
    #[test]
    fn the_answers_of_a_long_log_are_held_small() {
        let (p, sha) = ("f".repeat(40), |c: u64| format!("{c:040x}"));
        let test = |i: u64| test_id(&format!("t{i:03}"));
        let mut events = Vec::new();
        for c in 1..=64u64 {
            let inputs = format!("d{c}");
            let reads: Vec<Value> = (0..640).map(|i| json!([test(i), inputs])).collect();
            events.push(json!({"listed": {"place": place_of(&sha(c), &p), "reads": reads, "gone": []}}));
            events.extend((0..640).map(|i| proof_row(&sha(c), &p, json!({"test": test(i)}), json!("passed"), Some(&inputs))));
        }
        for answer in ["failed", "passed"] {
            events.push(proof_row(&sha(1), &p, json!({"test": test(7)}), json!(answer), Some("d1")));
        }
        let rows: Vec<(u64, Value)> = events.into_iter().enumerate().map(|(n, e)| (n as u64 + 1, e)).collect();
        let (dir, log) = write_log("small", &rows, None);
        let said = on(&log, &[sha(1), sha(2)], 100_000).unwrap();
        let held = answered_cache()
            .read(&log, |f, r, s| scan_answered_delta(&log, f, r, s), |s| {
                [&s.here, &s.same[&0]].map(|p| p.clean.capacity() * size_of::<((u32, u32), u64)>() + p.red.capacity() * size_of::<((u32, u32), History)>())
                    .iter().sum::<usize>()
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((said[&sha(1)].red.clone(), said[&sha(2)].red.len(), said[&sha(2)].open.len()), (vec!["p s t007".to_owned()], 0, 0));
        assert!(held < 1_500_000, "41,000 passes are held in {held} bytes");
    }
}
