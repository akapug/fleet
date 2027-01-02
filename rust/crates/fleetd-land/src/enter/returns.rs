//! A change that went out and comes back, also under another name or in the history of another branch. What counts is what
//! main gets: whether the lines that the take-out took are in the merged tree and not on main now. A branch that holds the old
//! commit and the one that took it out brings nothing back, so nothing is said of it.

use super::{branch_of, held, history, Door, Look, Stay, Way, MENDED};
use crate::engine::is_own_word;
use crate::kinds::*;
use crate::enter_merge::{Before, Merged};
use crate::log::Event;
use crate::seams::{Ask, Enter, For};
use crate::words;
use crate::words::ProofAgain;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// So many of the newest take-outs on the same files are held against a change.
const LOOKED_AT: usize = 20;

/// So many tests are asked before a change comes back. One fault can turn hundreds red, and so many are never all answered in
/// the time that the door waits: the change then went in again with the same fault, unasked.
pub const PROOF_MOST: usize = 16;

/// One landing that went out, with all that comes back of it now.
pub(super) struct Back {
    pub stay: Stay,
    pub because: Because,
    /// The tests that proved it red, or were red with it when a person took it out. None: somebody's word alone took it out.
    pub proved: BTreeSet<TestId>,
    /// Those of them that no proof laid on it.
    pub suspected: BTreeSet<TestId>,
    /// True when the take-out holds this lane read-first until another family reads the new tip.
    pub read_first: bool,
    /// The file that says so.
    pub file: String,
    /// The files of its own branch's landing of which nothing comes back: a merge of main took them out as the newer word.
    pub missing: Vec<String>,
}

/// What the tests that took it out say of the change now.
pub(super) enum Again {
    Green,
    Red(Box<Proof>),
    /// These have not said it.
    Silent(Vec<TestId>),
}

/// What of the lines that a landing made, and the take-out unmade, a new tree makes again.
#[derive(Default)]
struct Lines {
    /// Not on main now, and of those in the new tree.
    gone: usize,
    again: usize,
    /// The same of the lines alone that the landing wrote: what another change deletes too is not this one's.
    wrote: usize,
    wrote_again: usize,
    /// Of the lines the landing alone brought in or took away whole: so many it made, so many come again.
    /// A line that the file has elsewhere too ("return None;") says nothing of who wrote it.
    own: [usize; 2],
}

impl Lines {
    fn of(before: &[u8], landed: &[u8], main: &[u8], new: &[u8]) -> Self {
        let mut count: BTreeMap<&[u8], [usize; 4]> = BTreeMap::new();
        for (n, text) in [before, landed, main, new].into_iter().enumerate() {
            // A lone bracket is in every file.
            for line in text.split(|b| *b == b'\n').map(<[u8]>::trim_ascii).filter(|l| l.iter().any(|b| b.is_ascii_alphanumeric() || !b.is_ascii())) {
                count.entry(line).or_default()[n] += 1;
            }
        }
        let mut all = Self::default();
        for [before, landed, main, new] in count.into_values() {
            let wrote = landed.saturating_sub(main).min(landed.saturating_sub(before));
            let wrote_again = new.saturating_sub(main).min(wrote);
            let deleted = main.saturating_sub(landed).min(before.saturating_sub(landed));
            let deleted_again = main.saturating_sub(new).min(deleted);
            let whole = (before == 0) != (landed == 0);
            all.own[0] += usize::from(whole);
            if whole {
                all.own[1] += wrote_again + deleted_again;
            }
            all.gone += wrote + deleted;
            all.again += wrote_again + deleted_again;
            all.wrote += wrote;
            all.wrote_again += wrote_again;
        }
        all
    }

    /// Half of a file, with something that the landing wrote. Where it had lines of its own, one of those has to come back: main
    /// can have them all again by another landing, and what is left are lines that anybody writes. Of a change's own branch any line will do: it may bring the cure too.
    fn are_back(&self, own: bool) -> bool {
        self.again > 0 && (own || ((self.own[0] == 0 || self.own[1] > 0) && self.again * 2 >= self.gone && (self.wrote == 0 || self.wrote_again > 0)))
    }
}

impl Door<'_> {
    /// What the tree at `new`, which changes `paths` of its parent, brings back of what a red test or a person took out.
    fn backs(&self, c: &Change, over: bool, new: &Place, paths: Option<&BTreeSet<String>>) -> Vec<Back> {
        let outs: Vec<Back> = {
            let book = self.book();
            if !book.any_out {
                return Vec::new();
            }
            let on = |stay: &Stay| paths.is_none_or(|paths| !paths.is_disjoint(&stay.landed.touched.paths));
            let because = |stay: &Stay| book.because(&stay.out.as_ref()?.place.commit).filter(|b| !matches!(b, Because::Word { by, .. } if is_own_word(by))).cloned();
            book.outs().filter(|stay| on(stay)).filter_map(|stay| Some(Back { because: because(stay)?, proved: book.proved(stay), suspected: book.suspected(stay), read_first: book.is_sticky_undo(stay), file: String::new(), missing: Vec::new(), stay: stay.clone() })).take(LOOKED_AT).collect()
        };
        // A file that is not there has no lines; a read that fails is not an empty file — what came back cannot be ruled out.
        let text = |commit: &Oid, path: &str| self.git.contents_or_none(&format!("{commit}:{path}")).map(|t| t.unwrap_or_default());
        let has_own = |back: &Back| {
            let was = &back.stay.landed.place;
            back.stay.landed.touched.paths.iter().any(|p| matches!((text(&was.parent, p), text(&was.commit, p)), (Ok(b), Ok(l)) if Lines::of(&b, &l, &b, &l).own[0] > 0))
        };
        let back_in = |back: &Back| {
            let was = &back.stay.landed.place;
            let own = over && branch_of(&back.stay.landed.change) == branch_of(&c.id);
            back.stay.landed.touched.paths.iter().filter(|p| paths.is_none_or(|paths| paths.contains(*p))).find(|p| {
                let (landed, main, new) = match (text(&was.commit, p), text(&new.parent, p), text(&new.commit, p)) {
                    (Ok(l), Ok(m), Ok(n)) => (l, m, n),
                    _ => return true,
                };
                // The same bytes can be a coincidence: what counts is the lines the take-out unmade that this
                // change makes again, not a file that happens to end as the taken-out landing left it.
                new != main
                    && match text(&was.parent, p) {
                        // Where it made no line of its own, it is known by those it made in its other files, if it made any.
                        Ok(before) => { let l = Lines::of(&before, &landed, &main, &new); l.are_back(own) && (own || l.own[0] > 0 || !has_own(back)) }
                        Err(_) => true,
                    }
            }).cloned()
        };
        // Another branch may well want a part of it only.
        let missing = |back: &Back| {
            let was = &back.stay.landed.place;
            let ours = branch_of(&back.stay.landed.change) == branch_of(&c.id);
            back.stay.landed.touched.paths.iter().filter(|p| ours && match (text(&was.parent, p), text(&was.commit, p), text(&new.parent, p), text(&new.commit, p)) {
                (Ok(before), Ok(landed), Ok(main), Ok(new)) => new == main && Lines::of(&before, &landed, &main, &new).gone > 0,
                _ => false,
            }).cloned().collect()
        };
        outs.into_iter().filter_map(|back| Some(Back { file: back_in(&back)?, missing: missing(&back), ..back })).collect()
    }
}

impl Way<'_> {
    /// What it brings back, looked at once, and written down for its author the first time.
    pub(super) fn back(&self, new: &Place, paths: Option<&BTreeSet<String>>) -> &[Back] {
        let Some(c) = self.change else { return &[] };
        self.back.get_or_init(|| {
            let backs = self.door.backs(c, self.take.over.is_some(), new, paths);
            if !backs.is_empty() {
                let did = words::say_back(c, backs.iter().filter_map(|b| Some((&b.stay.landed.change, b.stay.out.as_deref()?, &b.because, b.read_first, b.file.as_str(), b.missing.as_slice()))));
                // fail-open-allow: the author reads one line less
                let _ = self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None });
            }
            backs
        })
    }

    /// Whether the tests that took out what it brings back are still to be asked. A test the door has asked is dropped once
    /// its window has passed with no red since, so a door that asked it forever goes out again.
    pub(super) fn owes_proof(&self) -> bool {
        !self.proofs().is_empty() && self.door.limits.proof_again_ms > 0 && self.door.others.beside.is_some() && !self.proof_asked.load(Ordering::SeqCst)
    }

    /// All that proved it red, and of those that were only red beside it as many as [PROOF_MOST] leaves room for, from as many
    /// programs as there are.
    fn proofs(&self) -> BTreeSet<&TestId> {
        let (book, now, window) = (self.door.book(), self.door.now(), self.door.limits.proof_retire_ms);
        let all: BTreeSet<&TestId> =
            self.back.get().into_iter().flatten().flat_map(|b| &b.proved).filter(|t| !book.proof_retired(t, now, window)).collect();
        if all.len() <= PROOF_MOST {
            return all;
        }
        let suspects = self.suspects();
        let mut few: BTreeSet<&TestId> = all.difference(&suspects).copied().collect();
        let mut programs: BTreeMap<&[String], Vec<&TestId>> = BTreeMap::new();
        for test in all.intersection(&suspects) {
            programs.entry(test.program()).or_default().push(test);
        }
        let deepest = programs.values().map(Vec::len).max().unwrap_or(0);
        let in_turn = (0..deepest).flat_map(|nth| programs.values().filter_map(move |of| of.get(nth).copied()));
        let room = PROOF_MOST.saturating_sub(few.len());
        few.extend(in_turn.take(room));
        few
    }

    /// Those that only the word of a person laid on what it brings back.
    fn suspects(&self) -> BTreeSet<&TestId> {
        let backs = || self.back.get().into_iter().flatten();
        let proven: BTreeSet<&TestId> = backs().flat_map(|b| b.proved.difference(&b.suspected)).collect();
        backs().flat_map(|b| &b.suspected).filter(|t| !proven.contains(t)).collect()
    }

    /// Asks them on the tree that becomes main, once; the suspects on main without it too, for only red here and green there
    /// keeps it out.
    pub(super) fn ask_proof(&self, on: &Place) -> Option<Look> {
        if !self.owes_proof() {
            return None;
        }
        let run = self.door.others.beside.clone()?;
        let ask = |test: &TestId, at: &Place| self.ask(Check::Test(test.clone()), at, For::Guarded);
        let mut asks: Vec<Ask> = self.proofs().into_iter().map(|t| ask(t, on)).collect();
        // fail-open-allow: main that git does not read says nothing, so its suspects count as silent and run behind it
        if let Some(main) = history::commit(&self.door.git, &on.parent).ok().map(|c| c.place) {
            asks.extend(self.suspects().intersection(&self.proofs()).map(|t| ask(t, &main)));
        }
        Some(std::thread::spawn(move || run.run(&asks)))
    }

    /// Its type check has passed. What they say until the wait is over: a red keeps it out, unless main is red without it too.
    /// Nobody else waits for that: it gives up its place at the checks and its word that it goes in now, and where others are
    /// checked on top of it, or main is kept for it, it does not wait.
    pub(super) fn proved(&self, look: Look, merged: &Merged, on: &Place) -> Result<Again, Fault> {
        drop(held(&self.place).take());
        drop(held(&self.way).take());
        let stood_for = self.exact(merged)
            || self.door.git.in_chain(&self.record.change.0)
            || self.door.road().is_some_and(|r| !r.over && r.who == self.record.change.0);
        let most = Duration::from_millis(if stood_for { 0 } else { self.door.limits.proof_again_ms });
        let from = Instant::now();
        self.door.stands(&self.record.change, super::Step::Check("the test that it went out for", merged.place.commit.clone()));
        while !look.is_finished() && from.elapsed() < most {
            std::thread::sleep(MENDED.min(most));
        }
        let mut silent: BTreeSet<TestId> = self.proofs().into_iter().cloned().collect();
        let (mut red, mut reds) = (None, Vec::new());
        if look.is_finished() {
            let suspects = self.suspects();
            let said = look.join().unwrap_or_default();
            for proof in &said {
                self.door.append(Event::Answered(proof.clone()))?;
            }
            let (main, here): (Vec<Proof>, Vec<Proof>) = said.into_iter().partition(|p| p.place.commit == on.parent);
            for proof in here {
                let Check::Test(test) = &proof.check else { continue };
                // None: nobody can say yet whether it is this change that the test is red with.
                let keeps_out = match proof.answer {
                    Answer::Passed => Some(false),
                    Answer::Failed if !suspects.contains(test) => Some(!self.red_without(test)),
                    Answer::Failed => main.iter().find(|m| m.check == proof.check).and_then(|m| match m.answer {
                        Answer::Passed => Some(true),
                        Answer::Failed => Some(false),
                        _ => None,
                    }),
                    _ => None,
                };
                let Some(keeps_out) = keeps_out else { continue };
                silent.remove(test);
                if keeps_out {
                    reds.push(test.clone());
                    red.get_or_insert(Box::new(proof));
                }
            }
        } else {
            held(&self.door.late).push(look);
        }
        let (end, tests, said) = match red {
            Some(red) => (ProofAgain::Red, reds, Again::Red(red)),
            None if silent.is_empty() => (ProofAgain::Passed, Vec::new(), Again::Green),
            None => {
                let silent: Vec<TestId> = silent.into_iter().collect();
                (ProofAgain::Silent, silent.clone(), Again::Silent(silent))
            }
        };
        if !matches!(said, Again::Red(_)) {
            self.proof_asked.store(true, Ordering::SeqCst);
        }
        if let Some(c) = self.change {
            self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_proof_again(c, end, &tests), ended: None })?;
        }
        Ok(said)
    }

    /// Whether main was red by this test after the take-out: then something else is behind it.
    fn red_without(&self, test: &TestId) -> bool {
        // One that came back and went out again was on main in between, so only what came after the last of them counts.
        let outs: Vec<_> = self
            .back
            .get()
            .into_iter()
            .flatten()
            .filter(|b| b.proved.contains(test))
            .filter_map(|b| b.stay.out.as_deref())
            .collect();
        let book = self.door.book();
        !outs.is_empty() && outs.into_iter().all(|out| book.red_since(test, &out.place.commit))
    }

    /// The same where it does not even merge: by its own commit, which the door would have brought back whole.
    pub(super) fn back_unmerged(&self) {
        if self.take.over.is_some() {
            let main = held(&self.door.main).clone();
            self.back(&Place { commit: self.take.tip.clone(), tree: self.take.tip.clone(), parent: main }, None);
        }
    }
}
