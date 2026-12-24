//! The reds that are open now, read from the log row by row while the tests run, so that no hunt waits for the end of a round.

use crate::clocks::{Clocks, LastRed};
use crate::kinds::{ChangeId, Fault, Landed, Oid, TestId};
use crate::desk::branch_of;
use crate::log::{Ending, Entry, Event, Log};
use crate::seams::Red;
use crate::take_out::has_said_all;
use std::collections::HashMap;

/// How the last hunt of a test ended.
struct Ended {
    seq: u64,
    at_ms: u64,
    first_red: Oid,
    how: Ending,
    /// Named by it, and left on main.
    guilty: Option<ChangeId>,
    /// The last landing before it that took a change out.
    out: u64,
    /// Main does not build without the guilty one, and its author was asked for a cure. Until its branch lands again, or any
    /// change goes out, another hunt would come to the same.
    asked: bool,
}

#[derive(Default)]
pub(crate) struct Reds {
    clocks: Clocks,
    ended: HashMap<TestId, Ended>,
    out: u64,
    /// The head listed last.
    listed: Option<Oid>,
    /// The log number of main's newest head.
    newest: u64,
}

impl Reds {
    pub fn follow(&mut self, log: &dyn Log) -> Result<(), Fault> {
        self.read(&log.after(self.clocks.read_to(), usize::MAX)?);
        Ok(())
    }

    fn read(&mut self, rows: &[Entry]) {
        self.clocks.read(rows);
        for e in rows {
            if let Event::Landed(l) = &e.event {
                self.newest = self.clocks.head(&l.place.commit).unwrap_or(self.newest);
                let news = |e: &Ended| l.undoes.is_some() || e.guilty.as_ref().is_some_and(|g| branch_of(g) == branch_of(&l.change));
                self.ended.values_mut().filter(|e| e.asked && news(e)).for_each(|e| e.asked = false);
            }
            match &e.event {
                Event::Landed(l) if l.undoes.is_some() => self.out = e.seq,
                Event::Listed { place, .. } => self.listed = Some(place.commit.clone()),
                Event::Hunted { test, first_red, end, guilty, why } => {
                    let asked = has_said_all(*end, why.as_deref());
                    let ended = Ended { seq: e.seq, at_ms: e.at_ms, first_red: first_red.clone(), how: *end, out: self.out, guilty: guilty.clone(), asked };
                    self.ended.insert(test.clone(), ended);
                }
                _ => {}
            }
        }
    }

    /// Every test that main still has and that is red now, the ones with the fewest suspects first.
    pub fn open(&self) -> Vec<Red> {
        let mut open: Vec<Red> = self.clocks.listed().filter_map(|t| self.clocks.red(t)).collect();
        open.sort_by(|a, b| (a.between.len(), &a.test).cmp(&(b.between.len(), &b.test)));
        open
    }

    /// Found guilty for another red of the same part, and one of the suspects of this red too: one round says whether it is the same
    /// cause, and whoever asks looks first whether it is still on main. The newest word first.
    pub fn known(&self, red: &Red, but: impl Fn(&Landed) -> bool) -> Option<Landed> {
        let others = self.ended.iter().filter(|(t, _)| **t != red.test && t.part() == red.test.part() && self.clocks.red(t).is_some());
        let mut found: Vec<(u64, &Landed)> = others.filter_map(|(_, e)| {
            let guilty = e.guilty.as_ref()?;
            Some((e.seq, red.between.iter().rfind(|l| l.change == *guilty)?))
        }).collect();
        found.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        found.into_iter().map(|(_, l)| l).find(|l| !but(l)).cloned()
    }

    pub fn last(&self, test: &TestId) -> Option<&LastRed> {
        self.clocks.of(test)?.last_red.as_ref()
    }

    /// Whether main's newest head is asked before a hunt. Not where it was red there already, nor when it passed there and came
    /// back red, nor when its change is known and stays on main.
    pub fn asks_main_first(&self, red: &Red) -> bool {
        let Some(last) = self.last(&red.test) else { return false };
        let ended = self.ended.get(&red.test).filter(|e| e.first_red == red.first_red.commit);
        last.head < self.newest && ended.is_none_or(|e| match e.how {
            Ending::Held => false,
            Ending::Cured => last.seq < e.seq,
            _ => true,
        })
    }

    /// The last hunt has said all there is to say of this red so far.
    pub fn is_told(&self, red: &Red, now_ms: u64, again_ms: u64) -> bool {
        let Some(ended) = self.ended.get(&red.test) else { return false };
        match ended.how {
            // A shaky test is named, not hunted for ever. One wrong answer makes a steady red look shaky too: where it was red
            // again and never green for so long, it is searched once more.
            Ending::Unsteady => {
                let steady = now_ms >= ended.at_ms.saturating_add(again_ms) && self.last(&red.test).is_some_and(|r| r.seq > ended.seq);
                ended.first_red == red.first_red.commit && !steady
            }
            // Its change is out, and only a head without it can say whether it is red still: a red there counts at once.
            Ending::TookOut | Ending::Cured => {
                let listed = self.listed.as_ref().and_then(|c| self.clocks.head(c)).unwrap_or(0);
                let red_again = self.last(&red.test).is_some_and(|r| r.seq > ended.seq && r.head > ended.out);
                listed < ended.out || !red_again && now_ms < ended.at_ms.saturating_add(again_ms)
            }
            Ending::Held => ended.asked && ended.first_red == red.first_red.commit,
            _ => false,
        }
    }
}
