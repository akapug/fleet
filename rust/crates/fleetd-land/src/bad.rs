//! Who was named to go out and is still on main, since when and why. Read from the log alone, so a restart finds the same.
//! Whoever is named goes out by its own way: nothing here decides that. The danger a test names is the door's own to refuse
//! (scripts/land-secrets-check runs danger-tests on every change), so nothing is said of it here a second time.

use crate::kinds::{ChangeId, Fault, Oid};
use crate::log::{Entry, Event, LandedRef, Log};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// A row that drops a named undo ([crate::desk::withdraw]): the landing system's own name, which every reader of a `Stays`
/// row already leaves alone, an older process too, and this beginning of its words.
pub(crate) const WITHDRAWN: &str = "withdrawn by ";

pub(crate) fn is_withdrawal(by: &str, why: &str) -> bool {
    by == crate::engine::FALL_WORD && why.starts_with(WITHDRAWN)
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Bad {
    read_to: u64,
    seq: HashMap<Oid, u64>,
    landed: BTreeMap<u64, LandedRef>,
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
        self.named.iter().map(|(change, (by, since_ms, why))| format!("RED: {} was named by {by} {} and is still on main: {why}", change.0, ago(*since_ms))).collect()
    }
}
