//! What the log says of the lints of main's own heads.
//!
//! They were part of every landing once and made each one wait. Now they are asked behind main: of the newest head that has
//! built, one question at a time, so the heads that came meanwhile share the next one. No change waits for them, none goes out
//! for them. A red is told once, to those whose changes landed since the lints last passed.

use crate::joined::Builds;
use crate::kinds::{Answer, Check, Landed, Oid};
use crate::log::{Entry, Event, LandedRef};
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct Lints {
    pub read_to: u64,
    builds: Builds,
    /// By head: passes, failures and the job of the last failure.
    said: BTreeMap<Oid, (u32, u32, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Red<'a> {
    /// The first head they failed on since they passed.
    pub first: &'a Oid,
    pub job: &'a str,
    /// What landed after the head where they passed last, up to that one. Empty: they have never passed here.
    pub since: &'a [LandedRef],
}

impl Lints {
    pub fn read(&mut self, entries: &[Entry]) {
        self.builds.read(entries);
        for e in entries.iter().filter(|e| e.seq > self.read_to) {
            let Event::Answered(p) = &e.event else { continue };
            if p.check != Check::Lints {
                continue;
            }
            let said = self.said.entry(p.place.commit.clone()).or_default();
            match p.answer {
                Answer::Passed => said.0 += 1,
                Answer::Failed => (said.1, said.2) = (said.1 + 1, p.job.clone()),
                Answer::NotAnswered(_) => {}
            }
        }
        self.read_to = entries.last().map_or(self.read_to, |e| e.seq.max(self.read_to));
    }

    /// Main's heads with an answer, the oldest first. One that said both is no red.
    fn answered(&self) -> impl DoubleEndedIterator<Item = (usize, &Landed, bool, &(u32, u32, String))> {
        self.builds.line.iter().enumerate().filter_map(|(n, l)| {
            let said = self.said.get(&l.place.commit).filter(|s| s.0 + s.1 > 0)?;
            Some((n, &**l, said.0 == 0, said))
        })
    }

    /// The newest head that has built, when neither it nor a later one has an answer.
    pub fn owes(&self) -> Option<&Landed> {
        let (n, head) = self.builds.line.iter().enumerate().rev().find(|(_, l)| self.builds.good(&l.place.commit))?;
        self.answered().next_back().is_none_or(|(last, ..)| last < n).then_some(&**head)
    }

    /// Whether their newest answer is a red.
    pub fn is_red(&self) -> bool {
        self.answered().next_back().is_some_and(|(_, _, red, _)| red)
    }

    /// The red that stands now, once it was seen twice on its first head.
    pub fn red(&self) -> Option<Red<'_>> {
        let mut first = None;
        let mut from = None;
        for (n, l, red, said) in self.answered().rev() {
            if !red {
                from = Some(n + 1);
                break;
            }
            first = Some((n, l, said));
        }
        let (n, l, said) = first.filter(|f| f.2.1 > 1)?;
        let since = from.and_then(|from| self.builds.line.get(from..=n)).unwrap_or_default();
        Some(Red { first: &l.place.commit, job: &said.2, since })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Place, Proof, Touched};

    /// danger: reached-people: the lints fell out of landing, and four reds of three authors stood on main for hours with nobody told
    #[test]
    fn a_red_names_what_landed_since_the_lints_passed_and_only_when_it_is_red_twice() {
        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char| Place { commit: oid(c), tree: oid(c), parent: oid('f') };
        let landed = |c: char, author: &str| Event::Landed(Landed { change: ChangeId(c.into()), author: author.into(), place: place(c), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None });
        let said = |c: char, answer: Answer| Event::Answered(Proof { check: Check::Lints, place: place(c), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 0, ended_ms: 0, core_ms: 0 });
        let mut lints = Lints::default();
        let mut seq = 0;
        let mut tell = |lints: &mut Lints, event: Event| {
            seq += 1;
            lints.read(&[Entry::new(seq, 0, event)]);
        };
        tell(&mut lints, landed('a', "ann"));
        assert_eq!(lints.owes().map(|l| l.author.as_str()), Some("ann"));
        tell(&mut lints, said('a', Answer::Passed));
        assert!(lints.owes().is_none());
        for (c, author) in [('b', "bob"), ('c', "cid")] {
            tell(&mut lints, landed(c, author));
        }
        tell(&mut lints, said('c', Answer::Failed));
        assert!(lints.is_red() && lints.red().is_none(), "the box may be at fault");
        tell(&mut lints, said('c', Answer::Failed));
        // One that comes after a red is not named for it, and the red stays the same one.
        tell(&mut lints, landed('d', "dan"));
        tell(&mut lints, said('d', Answer::Failed));
        let red = lints.red().unwrap();
        assert_eq!((red.first, red.since.iter().map(|l| l.author.as_str()).collect::<Vec<_>>()), (&oid('c'), vec!["bob", "cid"]));
        tell(&mut lints, landed('e', "eve"));
        tell(&mut lints, said('e', Answer::Passed));
        assert!(lints.red().is_none() && !lints.is_red());
    }
}
