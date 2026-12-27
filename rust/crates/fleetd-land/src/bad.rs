//! Who was named to go out and is still on main, since when and why; and which tests name a danger no more. Read from the log
//! alone, so a restart finds the same. Whoever is named goes out by its own way: nothing here decides that.

use crate::kinds::{ChangeId, Fault, Oid, TestId};
use crate::log::{Entry, Event, LandedRef, Log};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// So long it is said that a test names a danger no more: it may have been meant.
const LEFT_MS: u64 = 86_400_000;

/// A row that drops a named undo ([crate::desk::withdraw]): the landing system's own name, which every reader of a `Stays`
/// row already leaves alone, an older process too, and this beginning of its words.
pub(crate) const WITHDRAWN: &str = "withdrawn by ";

pub(crate) fn is_withdrawal(by: &str, why: &str) -> bool {
    by == crate::engine::FALL_WORD && why.starts_with(WITHDRAWN)
}

#[derive(Debug, Default)]
pub struct Bad {
    read_to: u64,
    seq: HashMap<Oid, u64>,
    landed: BTreeMap<u64, LandedRef>,
    landed_ms: BTreeMap<u64, u64>,
    /// Main's listed heads.
    heads: BTreeSet<u64>,
    /// From this listing on: whether the test names a danger.
    guards: BTreeMap<TestId, BTreeMap<u64, bool>>,
    /// Of those, the ones that the newest listing does not have.
    no_test: BTreeSet<TestId>,
    /// Landings that are out of main.
    gone: BTreeSet<u64>,
    /// By whom, since when, and why; until the change is out, or has landed again with its repair.
    named: BTreeMap<ChangeId, (String, u64, String)>,
    /// Named undos whose caller asked `--read-first`.
    named_read_first: BTreeSet<ChangeId>,
}

impl Bad {
    /// The changes named to go out that are still on main: by whom, since when, and why.
    pub fn named(&self) -> &BTreeMap<ChangeId, (String, u64, String)> {
        &self.named
    }

    /// Whether the pending named undo for `change` asked `--read-first`.
    pub fn is_read_first(&self, change: &ChangeId) -> bool {
        self.named_read_first.contains(change)
    }

    pub fn follow(&mut self, log: &dyn Log) -> Result<(), Fault> {
        self.read(&log.after(self.read_to, usize::MAX)?);
        Ok(())
    }

    pub fn read(&mut self, rows: &[Entry]) {
        for e in rows {
            if e.seq <= self.read_to {
                continue;
            }
            self.read_to = e.seq;
            match &e.event {
                Event::Landed(l) if !self.seq.contains_key(&l.place.commit) => {
                    self.seq.insert(l.place.commit.clone(), e.seq);
                    match &l.undoes {
                        Some(change) => self.goes(change, e.seq),
                        None => {
                            self.named.remove(&l.change);
                            self.named_read_first.remove(&l.change);
                        }
                    }
                    self.landed.insert(e.seq, LandedRef::from_entry(e).expect("Event::Landed"));
                    self.landed_ms.insert(e.seq, e.at_ms);
                }
                Event::TakenOut { change, commit, .. } => {
                    let by = self.seq.get(commit).copied().unwrap_or(u64::MAX);
                    self.goes(change, by);
                }
                Event::Stays { change, by, why, .. } if is_withdrawal(by, why) => {
                    self.named.remove(change);
                    self.named_read_first.remove(change);
                }
                Event::Stays { change, by, since_ms, why, read_first } => {
                    // A machine notice (e.g. repair-forward) is tracked by its red test. One that is out already is no longer to go.
                    if !crate::engine::is_own_word(by) && self.landed.iter().any(|(n, l)| l.change == *change && l.undoes.is_none() && !self.gone.contains(n)) {
                        self.named.insert(change.clone(), (by.clone(), *since_ms, why.clone()));
                        if *read_first {
                            self.named_read_first.insert(change.clone());
                        }
                    }
                }
                Event::Listed { place, reads, guards, gone } => {
                    let known = self.seq.get(&place.commit).copied();
                    let head = known.or_else(|| self.landed.keys().next_back().copied()).unwrap_or_default();
                    for (test, _) in reads {
                        self.no_test.remove(test);
                    }
                    for (test, on) in guards {
                        self.guards.entry(test.clone()).or_default().insert(head, *on);
                    }
                    for test in gone {
                        if let Some(on) = self.guards.get_mut(test) {
                            on.insert(head, false);
                            self.no_test.insert(test.clone());
                        }
                    }
                    self.heads.extend(known);
                }
                _ => {}
            }
        }
    }

    /// The newest landing of the change before this entry is out of main.
    fn goes(&mut self, change: &ChangeId, before: u64) {
        self.named.remove(change);
        self.named_read_first.remove(change);
        self.gone.extend(self.landed.range(..before).rev().find(|(_, l)| l.change == *change && l.undoes.is_none()).map(|(n, _)| *n));
    }

    /// What somebody has to know of it, in words.
    pub fn say(&self, now_ms: u64) -> Vec<String> {
        let ago = |at_ms: u64| format!("{} min ago", now_ms.saturating_sub(at_ms) / 60_000);
        let mut out: Vec<String> = self.named.iter().map(|(change, (by, since_ms, why))| format!("RED: {} was named by {by} {} and is still on main: {why}", change.0, ago(*since_ms))).collect();
        let at_ms = |head: u64| self.landed_ms.get(&head).copied().unwrap_or_default();
        // The changes that came between a listing and the one before it.
        let with = |head: u64| {
            let before = self.heads.range(..head).next_back().map_or(0, |h| h + 1);
            self.landed.range(before..=head).map(|(_, l)| l.change.0.as_str()).collect::<Vec<_>>().join(" ")
        };
        let (mut none, mut last) = (vec![], 0);
        for (test, on) in &self.guards {
            let Some((head, false)) = on.iter().next_back() else { continue };
            if !on.values().any(|on| *on) || now_ms.saturating_sub(at_ms(*head)) > LEFT_MS {
                continue;
            }
            if self.no_test.contains(test) {
                none.push(test.to_string());
                last = last.max(*head);
            } else {
                out.push(format!("RED: {test} no longer names a danger, since {}, with one of {}", ago(at_ms(*head)), with(*head)));
            }
        }
        // A test that is gone has no mark that anybody could set right: one line for all of them.
        if !none.is_empty() {
            const SHOWN: usize = 5;
            let (tests, name) = if none.len() == 1 { ("test", "names") } else { ("tests", "name") };
            let more = none.len().checked_sub(SHOWN).filter(|n| *n > 0).map_or(String::new(), |n| format!(" and {n} more"));
            let (n, names) = (none.len(), none[..none.len().min(SHOWN)].join(", "));
            out.push(format!("{n} {tests} no longer {name} a danger ({names}{more}), the last since {}, with one of {}: removed or renamed; look once whether that was meant", ago(at_ms(last)), with(last)));
        }
        out
    }
}
