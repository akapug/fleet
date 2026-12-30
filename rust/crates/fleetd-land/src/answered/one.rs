//! What the log says of ONE exact commit, for who decides something by it: a release, a deploy. `fleet land heads PROJECT --at SHA`.
//!
//! The judge is [`super::render_answered`], the one a release of our own asks. What is told here beside its verdict is how each
//! answer came: run on that commit, or carried from another one where the test read the same files. Three things more than the
//! judge asks are asked here, for the reader is a program of another project: no row of the log may be missing, the engine that
//! writes it must be alive, and an answer is not carried over a landing that changed how the tests themselves run
//! ([`crate::kinds::Project::tests_whole_on`]).

use super::{closed_ms, render_answered, scan_answered_delta, AnsweredState, RequiredChecks, Verdict, NO_INPUT};
use super::{CHECK_LINTS, CHECK_SECRETS, CHECK_TYPES};
use crate::danger::{self, Pattern};
use crate::fold::YOUNG_MS;
use crate::kinds::{Answer, Check, Fault, Landed, Oid, Project, Proof, TestId};
use crate::log::{Ending, Event, Tail};
use crate::watch::SILENT_MS;
use fleetd_infra::crypto::sha256_hex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::Path;

/// So many heads back a green one is looked for.
const HEADS_BACK: usize = 100;
/// So many names of tests without an answer are told; the number of all of them always is.
const NAMED: usize = 200;

/// One word for each way it can stand. Only `Green` is a yes, and no other word holds "complete".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Every test it was listed with has an answer that counts there, every check of the project too, and none is red.
    Green,
    /// Every one has an answer, and some are red.
    Red,
    /// Some have no answer yet.
    Unfinished,
    /// On main, and no round listed its tests: the rounds stop at the newest heads.
    NotListed,
    /// No head of late stands green.
    NoneGreen,
    /// The log has left out rows of its time since.
    TooOld,
    /// The log names no landing of it on main.
    NotLanded,
    UnknownProject,
    LogUnreadable,
    /// No part of the engine wrote for [`SILENT_MS`]: what turned red since is not in the log.
    EngineNotRunning,
}

impl State {
    /// How the command ends: 0 for a yes alone, 1 red, 3 it may still come, 4 nobody can say.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Green => 0,
            Self::Red => 1,
            Self::Unfinished | Self::NotListed | Self::NoneGreen => 3,
            Self::TooOld | Self::NotLanded | Self::UnknownProject | Self::LogUnreadable | Self::EngineNotRunning => 4,
        }
    }
}

/// A test or check that is red there. One is `held` when the change behind it is known and stays on main: it is red all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RedOne {
    pub name: String,
    pub held: bool,
}

/// The tests of one part of the project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PartOf {
    pub tests: usize,
    pub ran: usize,
    pub carried: usize,
    pub red: usize,
    pub unanswered: usize,
}

/// The whole answer. `tests` = `ran` + `carried` + the tests in `red` + `unanswered`. `checks` are beside them: a red one stands in `red`
/// too, one without an answer is named in `checks` and `why` alone.
#[derive(Debug, Clone, Serialize)]
pub struct One {
    pub project: String,
    pub commit: String,
    pub state: State,
    /// Whether everything asked of it has an answer, red or green.
    pub complete: bool,
    /// Why, in words.
    pub why: String,
    pub tests: usize,
    /// Passed on this very commit.
    pub ran: usize,
    /// Passed on another one, where the test read the same.
    pub carried: usize,
    /// How many of those, by the newest commit each passed on.
    pub carried_from: BTreeMap<String, usize>,
    pub red: Vec<RedOne>,
    pub unanswered: usize,
    /// The first [`NAMED`] of them.
    pub unanswered_names: Vec<String>,
    /// Those of the unanswered that say by themselves that they can say nothing on the boxes they were sent to.
    pub skipped: Vec<String>,
    /// The type check, the lints and the secret scan: `passed`, `red`, `unanswered`, or `none` where the project has no such check.
    pub checks: BTreeMap<&'static str, &'static str>,
    pub parts: BTreeMap<String, PartOf>,
    /// The files of the answered tests as one digest, for a reader who makes the same from the commit: a sum does not show one file
    /// missing and another one twice. It is the sha256, in small hex letters, of the paths as the commit's tree names them, sorted by
    /// their bytes, each once, a newline after every one, the last too: `printf '%s\n' PATHS | LC_ALL=C sort | sha256sum`. A test that ran
    /// there, is carried or is red is in it; one without an answer is not. No field: two listed tests have one path, git did not name
    /// the tree, or no test of a file is answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_sha256: Option<String>,
    /// The listed tests that are no file of that tree, like a command: the digest cannot hold them. No field: git did not name the tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_no_file: Option<Vec<String>>,
    /// When its tests were listed, when the newest answer that counts for it was told and when the oldest was; the newest row of the
    /// log; and when this was read. Milliseconds since 1970, 0: none.
    pub listed_ms: u64,
    pub answered_ms: u64,
    pub oldest_answer_ms: u64,
    pub log_ms: u64,
    pub read_ms: u64,
}

impl One {
    pub fn not(project: &str, commit: &str, state: State, why: String, now_ms: u64) -> Self {
        Self {
            project: project.to_owned(),
            commit: commit.to_owned(),
            state,
            complete: false,
            why,
            tests: 0,
            ran: 0,
            carried: 0,
            carried_from: BTreeMap::new(),
            red: vec![],
            unanswered: 0,
            unanswered_names: vec![],
            skipped: vec![],
            checks: BTreeMap::new(),
            parts: BTreeMap::new(),
            tests_sha256: None,
            tests_no_file: None,
            listed_ms: 0,
            answered_ms: 0,
            oldest_answer_ms: 0,
            log_ms: 0,
            read_ms: now_ms,
        }
    }
}

/// What a reading for one commit keeps beside the answers. Main falls into stretches: each landing that changed how the tests run
/// begins a new one, and an answer counts on the same inputs within its own stretch only.
#[derive(Default)]
pub(super) struct Close {
    whole_on: Vec<Pattern>,
    stretch: u32,
    of: HashMap<u32, u32>,
    /// Answers told before the row of their commit, by it: (input, check, passed, when). One that never lands is in no stretch.
    early: HashMap<u32, Vec<(u32, u32, bool, u64)>>,
    seq: u64,
    last_ms: u64,
}

impl Close {
    /// Rows are numbered from 1 with none left out, and a log that was closed begins at 1 again.
    pub(super) fn follows(&mut self, seq: u64, at_ms: Option<u64>) -> Result<(), String> {
        if seq != self.seq + 1 {
            return Err(format!("row {} is missing: after row {} comes row {seq}", self.seq + 1, self.seq));
        }
        self.seq = seq;
        self.last_ms = at_ms.unwrap_or(self.last_ms);
        Ok(())
    }

    /// The stretch a commit is in. None: it has not landed.
    pub(super) fn stretch(&self, commit: u32) -> Option<u32> {
        if self.whole_on.is_empty() { Some(0) } else { self.of.get(&commit).copied() }
    }

    pub(super) fn wait(&mut self, commit: u32, told: (u32, u32, bool, u64)) {
        self.early.entry(commit).or_default().push(told);
    }

    /// Its stretch, and what was told of it before. A landing that does not say what it changed may have changed anything.
    pub(super) fn landed(&mut self, commit: u32, l: &Landed) -> (u32, Vec<(u32, u32, bool, u64)>) {
        if !self.of.contains_key(&commit) {
            if l.touched.paths.is_empty() || danger::any(&self.whole_on, &l.touched.paths) {
                self.stretch += 1;
            }
            self.of.insert(commit, self.stretch);
        }
        (self.of[&commit], self.early.remove(&commit).unwrap_or_default())
    }
}

/// Reads the whole log for this one question. It is kept nowhere: whoever asks does so a few times an hour, and an answer that a
/// release stands on is read from the first row.
fn read(log: &Path, whole_on: &[Pattern]) -> Result<AnsweredState, Fault> {
    let fault = |e: std::io::Error| Fault(format!("{}: {e}", log.display()));
    let mut file = File::open(log).map_err(fault)?; // fail-open-allow: the error goes out with the path
    let mut state = AnsweredState { close: Some(Close { whole_on: whole_on.to_vec(), ..Close::default() }), ..AnsweredState::default() };
    let mut read_to = 0;
    // The engine may be in the middle of a write: a last line that is still cut a second later is cut.
    for look in 0..5 {
        scan_answered_delta(log, &mut file, &mut read_to, &mut state)?;
        if file.metadata().map_err(fault)?.len() == read_to {
            return if read_to == 0 { Err(Fault(format!("{}: it is empty", log.display()))) } else { Ok(state) };
        }
        if look < 4 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    Err(Fault(format!("{}: its last line is cut, at byte {read_to}", log.display())))
}

/// The files of a commit, as git names them. None: it did not.
type FilesAt<'a> = &'a dyn Fn(&Oid) -> Option<HashSet<String>>;

/// [`One::tests_sha256`] and [`One::tests_no_file`] of the listed tests, each with whether it is answered.
fn files_told<'a>(tests: impl Iterator<Item = (&'a TestId, bool)>, tree: &HashSet<String>) -> (Option<String>, Vec<String>) {
    let (mut listed, mut answered, mut no_file, mut twice) = (HashSet::new(), BTreeSet::new(), vec![], false);
    for (test, has_answer) in tests {
        let path = format!("{}/{}", test.part(), test.name());
        if !tree.contains(&path) {
            no_file.push(test.to_string());
            continue;
        }
        if has_answer {
            answered.insert(format!("{path}\n"));
        }
        twice |= !listed.insert(path);
    }
    no_file.sort();
    let text: String = answered.into_iter().collect();
    ((!twice && !text.is_empty()).then(|| sha256_hex(text.as_bytes())), no_file)
}

/// [`One`] of `commit`, or with None of the newest head that stands green, by the log at `log` of this project.
pub fn one(log: &Path, project: &Project, commit: Option<&Oid>, files_at: FilesAt, now_ms: u64) -> One {
    let named = commit.map_or("", Oid::as_str);
    told(log, project, commit, files_at, now_ms).unwrap_or_else(|why| One::not(&project.name, named, State::LogUnreadable, why.0, now_ms))
}

fn told(log: &Path, project: &Project, commit: Option<&Oid>, files_at: FilesAt, now_ms: u64) -> Result<One, Fault> {
    let state = read(log, &project.tests_whole_on)?;
    let last_ms = state.close.as_ref().map_or(0, |c| c.last_ms);
    let not = |commit: &str, s: State, why: String| One { log_ms: last_ms, ..One::not(&project.name, commit, s, why, now_ms) };
    let silent = now_ms.saturating_sub(last_ms) > SILENT_MS;
    let still = || format!("the engine of {} wrote nothing for {} min", project.name, now_ms.saturating_sub(last_ms) / 60_000);
    let required = RequiredChecks::from_project(project);
    let Some(commit) = commit else {
        if silent {
            return Ok(not("", State::EngineNotRunning, still()));
        }
        let Some(green) = newest(log, &state, required)? else {
            return Ok(not("", State::NoneGreen, format!("none of the newest {HEADS_BACK} listed heads of {} has every answer and none red", project.name)));
        };
        return told_of(log, &state, project, &green, files_at, not);
    };
    if silent {
        return Ok(not(commit.as_str(), State::EngineNotRunning, still()));
    }
    told_of(log, &state, project, commit, files_at, not)
}

/// The newest listed head of main that has every answer and none red.
pub(super) fn newest(log: &Path, state: &AnsweredState, required: RequiredChecks) -> Result<Option<Oid>, Fault> {
    let mut heads: Vec<(usize, u32)> = state.listed_last.iter().filter(|(c, _)| state.landed.contains(c)).map(|(c, at)| (*at, *c)).collect();
    heads.sort_unstable_by(|a, b| b.cmp(a));
    heads.truncate(HEADS_BACK);
    let names: Vec<String> = heads.iter().map(|(_, c)| state.oids[*c as usize].to_string()).collect();
    let stands = render_answered(log, state, &names, required, &[])?.stands;
    Ok(heads.iter().zip(&names).find(|(_, n)| stands.get(*n).is_some_and(|s| s.red.is_empty() && s.open.is_empty())).map(|((_, c), _)| state.oids[*c as usize].clone()))
}

/// The newest green head of a log of which only its path is known, or its project too.
pub(crate) fn newest_green(log: &Path, project: Option<&Project>) -> Result<Option<Oid>, Fault> {
    let state = read(log, project.map_or(&[], |p| &p.tests_whole_on))?;
    newest(log, &state, project.map(RequiredChecks::from_project).unwrap_or_default())
}

fn told_of(log: &Path, state: &AnsweredState, project: &Project, commit: &Oid, files_at: FilesAt, not: impl Fn(&str, State, String) -> One) -> Result<One, Fault> {
    let sha = commit.as_str();
    let required = RequiredChecks::from_project(project);
    let said = render_answered(log, state, &[sha.to_owned()], required, &[])?;
    let cid = state.oid_idx.get(commit).copied().filter(|_| said.landed.contains(sha));
    let Some(cid) = cid else {
        return Ok(not(sha, State::NotLanded, format!("the log of {} names no landing of it", project.name)));
    };
    let Some(&last) = state.listed_last.get(&cid) else {
        return Ok(not(sha, State::NotListed, "no round has listed its tests: the rounds stop at the newest heads".into()));
    };
    let Some(stand) = said.stands.get(sha) else {
        let old = closed_ms(log)?.is_some_and(|at| state.listed_deltas[last].at_ms < at.saturating_sub(YOUNG_MS));
        let (of, why) = if old { (State::TooOld, "the log has left out rows of its time") } else { (State::NotListed, "its listing names no test") };
        return Ok(not(sha, of, why.into()));
    };

    let mut one = not(sha, State::Unfinished, String::new());
    (one.tests, one.listed_ms) = (stand.tests, state.listed_deltas[last].at_ms);
    // What each test reads there, for those whose pass came from elsewhere.
    let mut elsewhere: HashMap<(u32, u32), (Option<u32>, u64)> = HashMap::new();
    let stretch = state.stretch(cid);
    for (test, input) in state.reads_at(last) {
        let part = one.parts.entry(state.tests[test as usize].part().to_owned()).or_default();
        part.tests += 1;
        match (state.here.get(cid, test).verdict(), state.on_same(stretch, input, test).verdict()) {
            (Verdict::Red, _) | (_, Verdict::Red) => part.red += 1,
            (Verdict::Green, _) => {
                (part.ran, one.ran) = (part.ran + 1, one.ran + 1);
            }
            (_, Verdict::Green) => {
                (part.carried, one.carried) = (part.carried + 1, one.carried + 1);
                elsewhere.insert((test, input), (None, 0));
            }
            (Verdict::Open, Verdict::Open) => part.unanswered += 1,
        }
    }
    for (word, name, asked) in [("types", CHECK_TYPES, required.types), ("lints", CHECK_LINTS, required.lints), ("secrets", CHECK_SECRETS, required.secrets)] {
        let has = |list: &[String]| list.iter().any(|n| n == name);
        one.checks.insert(word, if has(&stand.red) { "red" } else if has(&stand.open) { "unanswered" } else if asked { "passed" } else { "none" });
    }

    // Once more over the log, for how each of these answers came. It only adds words: what is red or open is said already.
    let (mut held, mut skips): (HashMap<String, bool>, HashMap<u32, bool>) = Default::default();
    let mut told_ms: Vec<u64> = Vec::new();
    let mut pass = |proof: &Proof, at_ms: u64| {
        let Check::Test(t) = &proof.check else { return };
        let Some(&test) = state.test_idx.get(t) else { return };
        skips.insert(test, proof.answer.is_skipped());
        let on = state.oid_idx.get(&proof.place.commit).copied();
        if on == Some(cid) && !matches!(proof.answer, Answer::NotAnswered(_)) {
            told_ms.push(at_ms);
        } else if proof.answer == Answer::Passed && on.is_some_and(|c| state.stretch(c).is_some() && state.stretch(c) == stretch) {
            let input = proof.inputs.as_ref().and_then(|i| state.input_idx.get(i)).copied().unwrap_or(NO_INPUT);
            if let Some(from) = elsewhere.get_mut(&(test, input)) {
                *from = (on, at_ms);
            }
        }
    };
    Tail::default().fold(log, |row| {
        if let Event::Hunted { test, end, .. } = &row.event {
            held.insert(test.to_string(), *end == Ending::Held);
        }
        row.event.for_each_proof(|p| pass(&p, row.at_ms));
    })?;
    for (from, at_ms) in elsewhere.values() {
        *one.carried_from.entry(from.map_or_else(|| "unknown".into(), |c| state.oids[c as usize].to_string())).or_default() += 1;
        told_ms.push(*at_ms);
    }
    one.answered_ms = told_ms.iter().copied().max().unwrap_or(0);
    one.oldest_answer_ms = told_ms.iter().copied().min().unwrap_or(0);

    let is_check = |n: &str| [CHECK_TYPES, CHECK_LINTS, CHECK_SECRETS].contains(&n);
    one.red = stand.red.iter().map(|n| RedOne { name: n.clone(), held: held.get(n).copied().unwrap_or(false) }).collect();
    let (open_checks, open): (Vec<&String>, Vec<&String>) = stand.open.iter().partition(|n| is_check(n));
    one.unanswered = open.len();
    one.unanswered_names = open.into_iter().take(NAMED).cloned().collect();
    one.skipped = state.reads_at(last).into_keys().filter(|t| skips.get(t) == Some(&true)).map(|t| state.tests[t as usize].to_string()).filter(|n| stand.open.binary_search(n).is_ok()).collect();
    one.skipped.sort();
    if let Some(tree) = files_at(commit) {
        let answered = |t: &TestId| stand.open.binary_search(&t.to_string()).is_err();
        let listed = state.reads_at(last);
        let (digest, no_file) = files_told(listed.keys().map(|t| &state.tests[*t as usize]).map(|t| (t, answered(t))), &tree);
        (one.tests_sha256, one.tests_no_file) = (digest, Some(no_file));
    }
    one.complete = stand.open.is_empty();
    one.state = match (one.complete, stand.red.is_empty()) {
        (true, true) => State::Green,
        (true, false) => State::Red,
        (false, _) => State::Unfinished,
    };
    let checks_red = stand.red.iter().filter(|n| is_check(n)).count();
    // Two counts of one thing, made apart. Where they differ, neither is an answer.
    if one.ran + one.carried + (stand.red.len() - checks_red) + one.unanswered != one.tests {
        return Err(Fault(format!("{}: the {} tests of {sha} do not add up", log.display(), one.tests)));
    }
    one.why = format!("{} of {} tests answered there ({} ran, {} carried), {} red, {} without an answer", one.tests - one.unanswered, one.tests, one.ran, one.carried, stand.red.len(), one.unanswered);
    for name in open_checks {
        one.why += &format!("; {name} has no answer yet");
    }
    Ok(one)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heads;
    use serde_json::{json, Value};
    use std::path::PathBuf;

    const NOW: u64 = 1_000_000;

    fn sha(n: u8) -> String {
        format!("{n:02x}").repeat(20)
    }
    fn place(n: u8) -> Value {
        json!({"commit": sha(n), "tree": sha(n), "parent": sha(n + 100)})
    }
    fn test(name: &str) -> Value {
        json!([if name.starts_with("web") { "web" } else { "api" }, "s", name])
    }
    fn landed(n: u8, paths: &[&str]) -> Value {
        json!({"landed": {"change": format!("lane/{n}"), "author": "a", "place": place(n), "touched": {"paths": paths, "parts": ["api"]},
            "chosen": [], "asked_at_ms": 1, "waited": []}})
    }
    fn listed(n: u8, reads: &[(&str, &str)]) -> Value {
        json!({"listed": {"place": place(n), "reads": reads.iter().map(|(t, r)| json!([test(t), r])).collect::<Vec<_>>()}})
    }
    fn said(n: u8, check: Value, answer: &str, inputs: Option<&str>) -> Value {
        json!({"answered": {"check": check, "place": place(n), "answer": answer, "inputs": inputs, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}})
    }
    fn ran(n: u8, name: &str, reads: &str, answer: &str) -> Value {
        said(n, json!({"test": test(name)}), answer, Some(reads))
    }
    fn checks(n: u8) -> [Value; 2] {
        [said(n, json!({"types": ["api"]}), "passed", None), said(n, json!("secrets"), "passed", None)]
    }

    /// A project that types and scans, with a log of these rows; the tests of a lock file's landing all run again.
    struct Toy(PathBuf);
    impl Toy {
        fn new(tag: &str, rows: &[Value]) -> Self {
            let dir = std::env::temp_dir().join(format!("one-commit-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let project = json!({"name": "toy", "url": "u", "trunk": "main", "secrets": ["s"], "types": ["t"], "test": ["x"], "parts": [],
                "door_core_ms": 1, "chosen_core_ms": 1, "tests_whole_on": ["lock.yaml", "scripts/ci*"]});
            std::fs::write(dir.join("toy.json"), json!({"project": project, "log": dir.join("toy.jsonl")}).to_string()).unwrap();
            let toy = Self(dir);
            toy.write(rows);
            toy
        }
        fn write(&self, rows: &[Value]) {
            let text: String = rows.iter().enumerate().map(|(n, e)| json!({"seq": n + 1, "at_ms": NOW - 1000 + n as u64, "event": e}).to_string() + "\n").collect();
            std::fs::write(self.log(), text).unwrap();
        }
        fn log(&self) -> PathBuf {
            self.0.join("toy.jsonl")
        }
        fn at(&self, n: u8) -> One {
            heads::at(&self.0.join("toy.json"), Some(&sha(n).try_into().unwrap()), NOW)
        }
        fn newest(&self) -> One {
            heads::at(&self.0.join("toy.json"), None, NOW)
        }
    }
    impl Drop for Toy {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn first_green() -> Vec<Value> {
        let mut rows = vec![landed(1, &["api/a"]), listed(1, &[("one", "d1"), ("two", "d2"), ("web_a", "d3")])];
        rows.extend(checks(1));
        rows.extend([ran(1, "one", "d1", "passed"), ran(1, "two", "d2", "passed"), ran(1, "web_a", "d3", "passed")]);
        rows
    }

    /// danger: release: a commit with one test unanswered is taken as complete, and an untested change ships
    #[test]
    fn one_unanswered_test_or_check_is_not_complete() {
        let mut rows = first_green();
        let toy = Toy::new("open", &rows);
        let one = toy.at(1);
        assert_eq!((one.state, one.complete, one.tests, one.ran, one.carried), (State::Green, true, 3, 3, 0), "{one:?}");
        // The next head: "one" reads the same and is carried, "two" ran, the web's test has changed and nobody asked it yet.
        rows.extend([landed(2, &["web/w"]), listed(2, &[("two", "e2"), ("web_a", "e3")]), ran(2, "two", "e2", "passed")]);
        rows.extend(checks(2));
        toy.write(&rows);
        let one = toy.at(2);
        assert_eq!((one.state, one.complete, one.tests, one.ran, one.carried, one.unanswered), (State::Unfinished, false, 3, 1, 1, 1), "{one:?}");
        assert_eq!(one.unanswered_names, ["web s web_a"]);
        assert_eq!(one.carried_from, BTreeMap::from([(sha(1), 1)]));
        assert_eq!((one.parts["web"].unanswered, one.parts["api"].ran, one.parts["api"].carried), (1, 1, 1));
        assert_eq!(toy.newest().commit, sha(1), "the newest green head is the one before");
        // A word that it skipped itself is no answer.
        rows.push(said(2, json!({"test": test("web_a")}), "x", None));
        rows.last_mut().unwrap()["answered"]["answer"] = json!({"not_answered": "skipped by itself: no browser here"});
        toy.write(&rows);
        let one = toy.at(2);
        assert_eq!((one.state, one.skipped), (State::Unfinished, vec!["web s web_a".to_owned()]));
        rows.push(ran(2, "web_a", "e3", "passed"));
        toy.write(&rows);
        let one = toy.at(2);
        assert_eq!((one.state, one.ran, one.carried, one.answered_ms), (State::Green, 2, 1, NOW - 1000 + rows.len() as u64 - 1), "{one:?}");
        assert_eq!((toy.newest().commit, heads::whole_green(&toy.0.join("toy.json")).unwrap().unwrap().to_string()), (sha(2), sha(2)));
        // Every test answered, and nobody typed it.
        rows.extend([landed(3, &["api/a"]), listed(3, &[])]);
        toy.write(&rows);
        let one = toy.at(3);
        assert_eq!((one.state, one.complete, one.checks["types"], one.checks["lints"]), (State::Unfinished, false, "unanswered", "none"), "{one:?}");
        // The number, the names and the words say one thing: a check is no test.
        assert!(one.unanswered == 0 && one.unanswered_names.is_empty(), "{one:?}");
        assert!(one.why.contains(" 0 without an answer") && one.why.contains("its type check has no answer yet"), "{one:?}");
    }

    /// danger: release: one file is missing among the answered tests and another is counted twice, the sum is right and it ships
    #[test]
    fn the_digest_is_that_of_the_answered_files_or_is_not_there() {
        // The paths of the toy's tests are PART/NAME; "web_a" has no file in the first tree.
        let sum = |paths: &[&str]| Some(sha256_hex(paths.iter().map(|p| format!("{p}\n")).collect::<String>().as_bytes()));
        let toy = Toy::new("digest", &first_green());
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(toy.0.join("toy")).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        assert_eq!((toy.at(1).tests_sha256, toy.at(1).tests_no_file), (None, None), "no store, no digest");
        std::fs::create_dir_all(toy.0.join("toy/api")).unwrap();
        git(&["init", "-q"]);
        for name in ["two", "one", "no test"] {
            std::fs::write(toy.0.join("toy/api").join(name), "").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let head = git(&["rev-parse", "HEAD"]);
        // The log speaks of that commit now.
        let on_head = |rows: &[Value]| {
            toy.write(rows);
            let text = std::fs::read_to_string(toy.log()).unwrap().replace(&sha(1), &head);
            std::fs::write(toy.log(), text).unwrap();
            heads::at(&toy.0.join("toy.json"), Some(&head.clone().try_into().unwrap()), NOW)
        };
        let one = on_head(&first_green());
        assert_eq!((one.state, &one.tests_sha256, one.tests_no_file), (State::Green, &sum(&["api/one", "api/two"]), Some(vec!["web s web_a".to_owned()])));
        // A test that is listed alone is not in it, a red one is.
        let mut rows = vec![landed(1, &["api/a"]), listed(1, &[("one", "d1"), ("two", "d2")]), ran(1, "two", "d2", "failed")];
        rows.extend(checks(1));
        let one = on_head(&rows);
        assert_eq!((one.unanswered, one.red.len(), one.tests_sha256), (1, 1, sum(&["api/two"])), "{}", one.why);
        // Two programs over one file: the digest cannot say that both answered.
        let other = json!(["api", "other", "one"]);
        let mut rows = first_green();
        rows[1]["listed"]["reads"].as_array_mut().unwrap().push(json!([other, "d1"]));
        rows.push(said(1, json!({"test": other}), "passed", Some("d1")));
        let one = on_head(&rows);
        assert_eq!((one.state, one.tests, one.tests_sha256), (State::Green, 4, None));
        // Git does not know the commit.
        toy.write(&first_green());
        assert_eq!((toy.at(1).state, toy.at(1).tests_sha256), (State::Green, None));
    }

    /// danger: release: a red whose change stays on main on somebody's word is passed over as known, and it ships
    #[test]
    fn a_held_red_is_red() {
        let mut rows = first_green();
        rows.push(ran(1, "two", "d2", "failed"));
        rows.push(json!({"hunted": {"test": test("two"), "first_red": sha(1), "end": "held", "guilty": "lane/1", "why": "it stays"}}));
        let toy = Toy::new("held", &rows);
        let one = toy.at(1);
        assert_eq!((one.state, one.complete, one.state.exit_code()), (State::Red, true, 1), "{one:?}");
        assert_eq!(one.red, [RedOne { name: "api s two".into(), held: true }]);
        // One green after a red is chance: it takes two. And a head that reads the same has the same red.
        rows.extend([ran(1, "two", "d2", "passed"), landed(2, &["web/w"]), listed(2, &[])]);
        rows.extend(checks(2));
        toy.write(&rows);
        assert_eq!((toy.at(1).state, toy.at(2).state, toy.newest().state), (State::Red, State::Red, State::NoneGreen));
    }

    /// danger: release: an answer from before the lock file changed is carried over the change, and nobody ran the tests on it
    #[test]
    fn no_answer_is_carried_over_a_change_of_how_the_tests_run() {
        // The runner's list says that every test reads the same as before, which is what is not believed here.
        let mut rows = first_green();
        rows.extend([landed(2, &["lock.yaml"]), listed(2, &[])]);
        rows.extend(checks(2));
        let toy = Toy::new("lock", &rows);
        let one = toy.at(2);
        assert_eq!((one.state, one.carried, one.unanswered), (State::Unfinished, 0, 3), "{one:?}");
        assert_eq!(toy.at(1).state, State::Green, "the commit before it stands as it stood");
        // An answer told before the row of its landing counts on that landing's side.
        let mut early = first_green();
        early.extend([ran(2, "one", "d1", "passed"), landed(2, &["lock.yaml"]), listed(2, &[]), ran(2, "two", "d2", "passed"), ran(2, "web_a", "d3", "passed")]);
        early.extend(checks(2));
        early.extend([landed(3, &["web/w"]), listed(3, &[])]);
        early.extend(checks(3));
        toy.write(&early);
        assert_eq!((toy.at(2).state, toy.at(2).ran), (State::Green, 3));
        let one = toy.at(3);
        assert_eq!((one.state, one.carried, one.carried_from), (State::Green, 3, BTreeMap::from([(sha(2), 3)])));
        // A landing that does not say what it changed may have changed the lock file, and an answer off main is from nowhere.
        early.extend([landed(4, &[]), listed(4, &[]), ran(9, "one", "d1", "passed")]);
        early.extend(checks(4));
        toy.write(&early);
        assert_eq!((toy.at(4).state, toy.at(4).unanswered), (State::Unfinished, 3));
        // The runner's word that it did not look is no digest.
        rows.extend([landed(5, &["web/w"]), listed(5, &[("one", "*")]), ran(5, "two", "d2", "passed"), ran(5, "web_a", "d3", "passed"), landed(6, &["web/w"]), listed(6, &[]), ran(5, "one", "*", "passed")]);
        rows.extend(checks(6));
        toy.write(&rows);
        assert_eq!(toy.at(6).unanswered_names, ["api s one"]);
    }

    /// danger: release: the log is cut before the row that says red, or does not read, and what is left of it is all green
    #[test]
    fn a_log_that_is_cut_or_does_not_read_is_no_answer() {
        let toy = Toy::new("cut", &first_green());
        let whole = std::fs::read_to_string(toy.log()).unwrap();
        assert_eq!(toy.at(1).state, State::Green);
        let lines: Vec<&str> = whole.lines().collect();
        let without = |n: usize| lines.iter().enumerate().filter(|(i, _)| *i != n).map(|(_, l)| format!("{l}\n")).collect::<String>();
        let next = whole.clone() + &json!({"seq": lines.len() + 1, "at_ms": NOW, "event": {"new_kind": {}}}).to_string() + "\n";
        for (what, text) in [
            ("its last line is cut", next[..next.len() - 9].to_owned()),
            ("a row is gone", without(3)),
            ("the first row is gone", without(0)),
            ("a line does not read", whole.replacen("\"passed\"", "\"pas", 1)),
            ("a row of an engine this one does not know", next),
            ("nothing", String::new()),
        ] {
            std::fs::write(toy.log(), text).unwrap();
            let (one, newest) = (toy.at(1), toy.newest());
            assert_eq!((one.state, one.complete, newest.state, newest.complete), (State::LogUnreadable, false, State::LogUnreadable, false), "{what}: {one:?}");
            assert!(heads::whole_green(&toy.0.join("toy.json")).is_err(), "{what}");
        }
        std::fs::remove_file(toy.log()).unwrap();
        assert_eq!(toy.at(1).state, State::LogUnreadable);
    }

    /// danger: release: a word for "nobody knows" reads as a yes, or ends with 0
    #[test]
    fn every_other_way_has_its_own_word_and_no_yes() {
        let mut rows = first_green();
        rows.push(landed(2, &["web/w"]));
        let toy = Toy::new("words", &rows);
        let settings = toy.0.join("toy.json");
        let of = |at: One| (at.state, at.complete);
        assert_eq!(of(toy.at(2)), (State::NotListed, false));
        assert_eq!(of(toy.at(7)), (State::NotLanded, false));
        assert_eq!(of(heads::at(&toy.0.join("other.json"), Some(&sha(1).try_into().unwrap()), NOW)), (State::UnknownProject, false));
        assert_eq!(of(heads::at(&toy.log(), Some(&sha(1).try_into().unwrap()), NOW)), (State::UnknownProject, false));
        for commit in [Some(sha(1).try_into().unwrap()), None] {
            assert_eq!(of(heads::at(&settings, commit.as_ref(), NOW + SILENT_MS + 1)), (State::EngineNotRunning, false));
        }
        // The log was closed since, and began again without what no reader of main asks for.
        std::fs::write(toy.0.join(format!("toy.jsonl.until-{}.zst", NOW + YOUNG_MS)), "").unwrap();
        assert_eq!(of(toy.at(1)), (State::TooOld, false));
        for state in [State::Red, State::Unfinished, State::NotListed, State::NoneGreen, State::TooOld, State::NotLanded, State::UnknownProject, State::LogUnreadable, State::EngineNotRunning] {
            let one = serde_json::to_value(One::not("toy", "", state, String::new(), NOW)).unwrap();
            assert!(state.exit_code() != 0 && one["complete"] == json!(false) && !one["state"].as_str().unwrap().contains("complete"), "{one}");
        }
        assert_eq!(State::Green.exit_code(), 0);
    }
}
