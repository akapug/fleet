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
    said: BTreeMap<Oid, Said>,
}

/// What the answers about one head said.
#[derive(Debug, Default)]
struct Said {
    passed: u32,
    failed: u32,
    /// The job of the last failure, and when the first one ended.
    job: String,
    since_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Red<'a> {
    /// The first head they failed on since they passed.
    pub first: &'a Oid,
    pub job: &'a str,
    pub since_ms: u64,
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
                Answer::Passed => said.passed += 1,
                Answer::Failed => {
                    if said.failed == 0 {
                        said.since_ms = e.at_ms;
                    }
                    said.failed += 1;
                    said.job.clone_from(&p.job);
                }
                Answer::NotAnswered(_) => {}
            }
        }
        self.read_to = entries.last().map_or(self.read_to, |e| e.seq.max(self.read_to));
    }

    /// Main's heads with an answer, the oldest first. One that said both is no red.
    fn answered(&self) -> impl DoubleEndedIterator<Item = (usize, &Landed, bool, &Said)> {
        self.builds.line.iter().enumerate().filter_map(|(n, l)| {
            let said = self.said.get(&l.place.commit).filter(|s| s.passed + s.failed > 0)?;
            Some((n, &**l, said.passed == 0, said))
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

    /// The red that stands now, once two answers since the last pass failed: of one head or of two.
    pub fn red(&self) -> Option<Red<'_>> {
        let mut first = None;
        let mut from = None;
        let mut failed = 0;
        for (n, l, red, said) in self.answered().rev() {
            if !red {
                from = Some(n + 1);
                break;
            }
            first = Some((n, l, said));
            failed += said.failed;
        }
        let (n, l, said) = first.filter(|_| failed > 1)?;
        let since = from.and_then(|from| self.builds.line.get(from..=n)).unwrap_or_default();
        Some(Red { first: &l.place.commit, job: &said.job, since_ms: said.since_ms, since })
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
        let landed = |c: char, author: &str| Event::Landed(Landed { change: ChangeId(c.into()), author: author.into(), place: place(c), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false });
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
        // The second look had no answer: the next head's red is the second.
        for c in ['1', '2'] {
            tell(&mut lints, landed(c, "fay"));
            tell(&mut lints, said(c, Answer::Failed));
        }
        assert_eq!(lints.red().map(|r| r.first), Some(&oid('1')));
    }
}
