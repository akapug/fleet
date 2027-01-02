//! The log goes on for ever and is read whole at every start, so what no reader asks for any more is left out of it from time
//! to time. A round writes one answer for each of the project's tests, and of the greens of a test that was never red only the
//! newest says anything, and the one before it where the newest may still prove unsteady: which is why only the others, and
//! what older listings said of such a test, are left out.
//!
//! What stays: for each test its newest green, however old, which is the lower end of a hunt, and the green on the head before,
//! which is that end when the newest falls (none of the last hours stands in for it); every red and every answer that
//! is none, and all that was ever said of a test that was red once; every answer of a tree that is not main's
//! own, which is a hunt's; every other row that is no answer; and all rows of the last hours. Age alone decides what may go: a
//! part that stands still holds nothing back.
//!
//! Older line rows that nobody follows go. A landing keeps its first choice for the author and names still owed a retry:
//! only a pass on a later head, not a listing, retires a choice. A pass is written as a batch of one, which is shorter.

use crate::kinds::{Answer, Check, Oid, Proof, TestId};
use crate::log::{Entry, Event, PassedBatch, PassedTest};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// So long all rows stay: a round, its hunts and a restart look back this far.
pub(crate) const YOUNG_MS: u64 = 2 * 3_600_000;

struct Green {
    head: usize,
    row: usize,
    before: Option<usize>,
}

impl Green {
    fn is_in(&self, row: usize) -> bool {
        self.row == row || self.before == Some(row)
    }
}

/// Every test that this row says passed on a head of main, with that head.
fn for_each_pass<'a>(e: &'a Entry, heads: &HashMap<&Oid, usize>, mut take: impl FnMut(&'a TestId, usize)) {
    match &e.event {
        Event::Answered(Proof { check: Check::Test(t), answer: Answer::Passed, place, .. }) => {
            if let Some(&head) = heads.get(&place.commit) {
                take(t, head);
            }
        }
        Event::PassedBatch(b) => {
            if let Some(&head) = heads.get(&b.place.commit) {
                b.tests.iter().for_each(|item| take(&item.test, head));
            }
        }
        _ => {}
    }
}

/// The rows without those that say nothing any more. They keep their numbers.
pub(crate) fn fold(rows: &[Entry], now_ms: u64) -> Vec<Entry> {
    let mut heads: HashMap<&Oid, usize> = HashMap::new();
    let mut red = HashSet::<&TestId>::new();
    for (n, e) in rows.iter().enumerate() {
        match &e.event {
            Event::Landed(l) => drop(heads.entry(&l.place.commit).or_insert(n)),
            Event::Answered(Proof { check: Check::Test(t), answer: Answer::Failed, .. }) => drop(red.insert(t)),
            _ => {}
        }
    }
    let young = rows.iter().position(|e| e.at_ms.saturating_add(YOUNG_MS) > now_ms).unwrap_or(rows.len());
    let (old, new) = rows.split_at(young);
    // By test: the newest head it passed on, the row that says so, and the row of the newest before that, as [crate::clocks].
    let mut green: HashMap<&TestId, Green> = HashMap::new();
    for (n, e) in old.iter().enumerate() {
        for_each_pass(e, &heads, |t, head| {
            if red.contains(t) {
                return;
            }
            let g = green.entry(t).or_insert(Green { head, row: n, before: None });
            match head.cmp(&g.head) {
                Ordering::Greater => *g = Green { head, row: n, before: Some(g.row) },
                Ordering::Equal => g.row = n,
                Ordering::Less => {}
            }
        });
    }
    for e in new {
        for_each_pass(e, &heads, |t, head| {
            if let Some(g) = green.get_mut(t).filter(|g| head > g.head) {
                g.before = None;
            }
        });
    }
    // What it read there: the last listing on or before that head.
    let mut listed: HashMap<&TestId, usize> = HashMap::new();
    for (n, e) in old.iter().enumerate() {
        let Event::Listed { place, reads, .. } = &e.event else { continue };
        let Some(&head) = heads.get(&place.commit) else { continue };
        listed.extend(reads.iter().map(|(t, _)| t).filter(|t| green.get(t).is_some_and(|g| head <= g.head)).map(|t| (t, n)));
    }
    let mut kept: Vec<Entry> = Vec::new();
    for (n, e) in old.iter().enumerate() {
        match &e.event {
            Event::Line(_) => {}
            Event::Landed(l) if l.chosen.len() > 1 => {
                // `behind::State::skips` looks past listings for a chosen retry. A later green
                // supersedes that skip. The newest landing keeps its full first-round order.
                let first = &l.chosen[0];
                let count = l.chosen_count();
                let mut l = l.clone();
                l.chosen.retain(|t| t == first || green.get(t).is_none_or(|g| g.head <= n));
                l.touched.unnamed = count - l.chosen.len() as u64;
                kept.push(Entry::new(e.seq, e.at_ms, Event::Landed(l)));
            }
            Event::Answered(Proof { check: Check::Test(t), answer: Answer::Passed, place, .. }) if heads.contains_key(&place.commit) && green.get(t).is_some_and(|g| !g.is_in(n)) => {}
            Event::PassedBatch(b) if heads.contains_key(&b.place.commit) => {
                let tests: Vec<_> = b.tests.iter().filter(|item| green.get(&item.test).is_none_or(|g| g.is_in(n))).cloned().collect();
                if !tests.is_empty() {
                    if tests.len() == b.tests.len() {
                        kept.push(e.clone());
                    } else {
                        kept.push(Entry::new(e.seq, e.at_ms, Event::PassedBatch(PassedBatch { tests, ..b.clone() })));
                    }
                }
            }
            Event::Answered(Proof { check: Check::Test(t), answer: Answer::Passed, place, inputs, runner, job, started_ms, ended_ms, core_ms, tests_ms: _ }) if heads.contains_key(&place.commit) => {
                let tests = vec![PassedTest { test: t.clone(), inputs: inputs.clone(), core_ms: None }];
                let batch = PassedBatch { place: place.clone(), runner: runner.clone(), job: job.clone(), started_ms: *started_ms, ended_ms: *ended_ms, core_ms: *core_ms, tests };
                kept.push(Entry::new(e.seq, e.at_ms, Event::PassedBatch(batch)));
            }
            Event::Listed { place, reads, guards, gone } => {
                let reads = reads.iter().filter(|(t, _)| listed.get(t).is_none_or(|from| *from <= n)).cloned().collect();
                kept.push(Entry::new(e.seq, e.at_ms, Event::Listed { place: place.clone(), reads, guards: guards.clone(), gone: gone.clone() }));
            }
            _ => kept.push(e.clone()),
        }
    }
    kept.extend_from_slice(new);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Landed, Place, Touched};

    // danger: reached-people: a late pass for an older head after a newer head was listed drops the older head's reads from the
    // folded log, and nobody can trace back to where the test was green
    #[test]
    fn late_pass_keeps_the_listing_of_its_head_when_a_newer_head_was_listed_first() {
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = |n: u64| Place { commit: oid(n + 100), tree: oid(n + 200), parent: oid(n + 99) };
        let test = TestId::try_from(["crate-a".to_string(), "suite".into(), "late_green".into()]).unwrap();
        let land = |n: u64| Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "a".into(), place: place(n), touched: Touched::default(), chosen: vec![], asked_at_ms: n, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None });
        let listed = |n: u64, r: &str| Event::Listed { place: place(n), reads: vec![(test.clone(), Some(r.into()))], guards: vec![], gone: vec![] };
        let passed = |n: u64, r: &str, at: u64| Event::Answered(Proof { check: Check::Test(test.clone()), place: place(n), answer: Answer::Passed, inputs: Some(r.into()), runner: "box".into(), job: format!("j{n}"), started_ms: at, ended_ms: at, core_ms: 1 , tests_ms: 0 });
        let events = vec![
            land(1),
            listed(1, "r1"),
            passed(1, "r1", 2),
            land(2),
            listed(2, "r2"),
            land(3),
            listed(3, "r3"),
            passed(2, "r2", 7),
            land(4),
        ];
        let rows: Vec<Entry> = events.into_iter().enumerate().map(|(i, event)| Entry::new(i as u64 + 1, i as u64, event)).collect();
        let kept = fold(&rows, YOUNG_MS + 100);
        let reads_at = |n: u64| {
            kept.iter().find_map(|e| match &e.event {
                Event::Listed { place: p, reads, .. } if p.commit == place(n).commit => Some(reads.clone()),
                _ => None,
            })
        };
        assert_eq!(reads_at(1), Some(vec![]));
        assert_eq!(reads_at(2), Some(vec![(test.clone(), Some("r2".into()))]));
        assert_eq!(reads_at(3), Some(vec![(test, Some("r3".into()))]));
    }
}
