//! What the landing engines heard of each test, held between two failed tests.
//!
//! An engine's log is 200 MB and grows by the minute, and this answers inside a hook: a log is read whole once, and from
//! then on only what was written since. Kept is who answered what on which commit, and which commits a job was asked on.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use fleetd_infra::heap::Reading;
use fleetd_land::kinds::{Answer, Check, Proof};
use fleetd_land::log::Tail;

/// One test on one commit, the last answer's time. None: red and green there.
#[derive(Clone, Copy)]
struct Row {
    part: u32,
    sha: u32,
    at_ms: u64,
    green: Option<bool>,
}

/// Names by number: a commit stands in thousands of rows.
#[derive(Default)]
struct Names {
    ids: HashMap<Box<str>, u32>,
    all: Vec<Box<str>>,
}

impl Names {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = u32::try_from(self.all.len()).unwrap_or(u32::MAX);
        self.all.push(name.into());
        self.ids.insert(name.into(), id);
        id
    }

    fn of(&self, id: u32) -> &str {
        self.all.get(id as usize).map_or("", |name| name)
    }
}

#[derive(Default)]
pub(super) struct Index {
    parts: Names,
    shas: Names,
    tests: HashMap<Box<str>, Vec<Row>>,
    jobs: HashMap<Box<str>, Vec<u32>>,
}

impl Index {
    fn take(&mut self, proof: &Proof) {
        let sha = self.shas.id(proof.place.commit.as_str());
        let of = self.jobs.entry(proof.job.as_str().into()).or_default();
        if !of.contains(&sha) {
            of.push(sha);
        }
        let Check::Test(id) = &proof.check else { return };
        let green = match proof.answer {
            Answer::Passed => true,
            Answer::Failed => false,
            Answer::NotAnswered(_) => return,
        };
        let [part, _, name]: [String; 3] = id.clone().into();
        let row = Row { part: self.parts.id(&part), sha, at_ms: proof.ended_ms, green: Some(green) };
        let rows = self.tests.entry(name.into()).or_default();
        match rows.iter_mut().find(|r| (r.part, r.sha) == (row.part, row.sha)) {
            Some(r) => *r = Row { green: r.green.filter(|g| *g == green), ..row },
            None => rows.push(row),
        }
    }

    /// The answers of a test's name by part of the workspace: the part, the commit, when, and what.
    pub(super) fn of<'a>(&'a self, test: &str) -> impl Iterator<Item = (&'a str, &'a str, f64, Option<bool>)> {
        let rows = self.tests.get(test).into_iter().flatten();
        rows.map(|r| (self.parts.of(r.part), self.shas.of(r.sha), r.at_ms as f64 / 1000.0, r.green))
    }

    /// The commits a job was asked on.
    pub(super) fn asked_in<'a>(&'a self, job: &str) -> impl Iterator<Item = &'a str> {
        self.jobs.get(job).into_iter().flatten().map(|sha| self.shas.of(*sha))
    }

    fn rows(&self) -> usize {
        self.tests.values().map(Vec::len).sum()
    }

    fn bytes(&self) -> usize {
        let names = [&self.parts, &self.shas].into_iter().flat_map(|n| &n.all).map(|n| 2 * n.len() + 48).sum::<usize>();
        let keys = self.tests.keys().chain(self.jobs.keys()).map(|k| k.len() + 48).sum::<usize>();
        names + keys + self.rows() * std::mem::size_of::<Row>() + self.jobs.values().map(|v| 4 * v.len()).sum::<usize>()
    }
}

static LOGS: Mutex<BTreeMap<PathBuf, (Tail, Index)>> = Mutex::new(BTreeMap::new());

/// What `ask` finds in this log. None: it does not read, so nothing is said of it and it is read whole the next time.
pub(super) fn with<T>(log: &Path, ask: impl FnOnce(&Index) -> T) -> Option<T> {
    let mut logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
    let (tail, index) = logs.entry(log.to_owned()).or_default();
    // Another file under the name voids what was held, and that is known only after its first row.
    let mut new = Vec::new();
    let whole = index.jobs.is_empty();
    let read = tail.fold(log, |entry| entry.event.for_each_proof(|proof| if whole { index.take(&proof) } else { new.push(proof) }));
    match read {
        Ok((anew, _)) => {
            if anew && !whole {
                *index = Index::default();
            }
            new.iter().for_each(|proof| index.take(proof));
            Some(ask(index))
        }
        // fail-open-allow: an unread log has no row, and no row is no sentence
        Err(_) => {
            logs.remove(log);
            None
        }
    }
}

pub(super) fn census() -> Reading {
    Reading::new("hooks.pa_hint.heard", "pa_hint/heard.rs:LOGS", "one row for each test and commit of the landing logs")
        .read(&LOGS, |r, logs| r.entries(logs.values().map(|(_, i)| i.rows()).sum()).bytes(logs.values().map(|(_, i)| i.bytes() as u64).sum()))
}
