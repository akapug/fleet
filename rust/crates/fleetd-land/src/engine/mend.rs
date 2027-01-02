//! Main that does not build stops everybody, so what broke it goes out before anything else.
//!
//! The newest head is asked whether it builds, whenever what landed was not checked as it stands. That takes a place from those
//! who want in, so while they fill the places a head whose landings all passed at the door stands unasked for a while
//! ([Engine::may_stand]), and one question then answers for all that landed. A head that does not build is searched at once,
//! though others landed while it was checked:
//!   1. The compiler names files and names. The landings since the last head that built are held against its words, and main
//!      is checked without each of the few likeliest, side by side. In the same round the red is asked again on another box.
//!   2. Nobody is named, or none of the named is it: main is checked with the oldest few of them, then with some more, a few
//!      such heads a round, until the first landing is found with which it does not build.
//!
//! Two that each build alone can break main together, and then the later one goes, whomever the compiler named. Two that each
//! break it by itself make every trial without one of them red: so the first round also asks main without all of the few, and
//! without all of them but each one. Those that keep it red when they alone of the few stay go together.
//!
//! Main moves on while this runs, and a search does not begin again for it. But what goes out goes for main as it stands at
//! that moment: it does not build there, and without what goes it does. When a cure landed meanwhile nobody goes. Two known
//! boxes have said that main does not build, or the change is only named; and what deleted data or migrated one way is only
//! named too: no commit takes that back.

use super::{Board, Engine, Named, BUILD_WORD};
use crate::joined::Builds;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, Oid, Place, Proof};
use crate::log::Event;
use crate::said::{faults, likeliest, names, names_a_file_of, without_warnings};
use crate::seams::{Ask, Cure, Enter, For, Since};
use crate::take_out::{may_be_the_cure, Made, ASKS_AT_THE_PUSH};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Main that does not build and has nobody to blame is searched again after this long, or at once on a new head.
const AGAIN_MS: u64 = 300_000;
/// So soon after the landing that broke it two boxes should have said that main does not build.
const BELIEVED_MS: u64 = 180_000;

/// What one search asks, and what it knows of the head it is about.
struct Search<'a> {
    engine: &'a Engine<'a>,
    head: &'a Place,
    parts: &'a BTreeSet<String>,
    /// The landings that can have broken it, the oldest first.
    suspects: Vec<&'a Landed>,
    /// Every answer that main does not build: the first, and one of another box.
    red: Vec<Proof>,
    /// Green answers on the actual removal tree (on one-machine estates, two distinct non-empty green jobs are required).
    green: Vec<Proof>,
    /// This head with its first `n` suspects and without the others.
    with_first: BTreeMap<usize, Proof>,
}

/// What the trials without one change each came to.
enum Tried {
    /// This head builds without it, and does not with nothing that came later (with its removal tree, proof, and whether non-empty `not_on` was used).
    Guilty(usize, Box<(Place, Proof)>, bool),
    /// It builds only without several of them: each of these breaks it by itself.
    Several(Vec<usize>),
    /// It builds without one of them, and it also did before a later one came.
    WithALater,
    Nobody,
}

/// Which evidence the search already has about the proposed removal.
enum Basis {
    Single,
    Several,
    Prefix,
}

/// Why a search ends before it has found anybody.
enum Stop {
    /// A newer head no longer needs the same set of removals.
    Changed,
    /// Main builds after all: another box says so, or a cure landed.
    Builds,
    /// It is known why nobody goes out.
    Nobody(String),
    Fault(Fault),
}
impl From<Fault> for Stop {
    fn from(f: Fault) -> Self {
        Self::Fault(f)
    }
}

impl Engine<'_> {
    /// Asks of the newest head whether it builds: one question at a time, and the heads that came meanwhile are asked in one.
    pub(super) fn builds(&self, board: &Board) -> Result<(), Fault> {
        let mut builds = Builds::default();
        let mut rests: Option<(Oid, u64)> = None;
        let mut silent = 0u32;
        // How often in a row main moved under a take-out before its push, and the head seen broken the last time.
        let mut moved: (u8, Option<Oid>) = (0, None);
        while !(self.over)() {
            // Others push past the door, and the round behind main, which looks too, can take half an hour. This loop is a
            // work part (the type check of main) and asks of main as it always did: only the idle polling behind
            // ([Engine::behind]) rests between asks.
            self.follow_raw()?;
            builds.follow(self.log)?;
            let Some((head, parts)) = builds.owes().map(|(l, parts)| (l.place.clone(), parts)) else {
                self.pause(self.conf.look_ms);
                continue;
            };
            if rests.as_ref().is_some_and(|(at, until)| *at == head.commit && self.time.now_ms() < *until) {
                self.pause(self.conf.look_ms);
                continue;
            }
            if self.may_stand(&builds, &parts) {
                self.pause(self.conf.look_ms);
                continue;
            }
            let said = self.build(&builds, &head, &parts)?;
            let rest = match said.answer {
                Answer::Passed => {
                    moved = (0, None);
                    board.hunts_nudge.store(true, std::sync::atomic::Ordering::SeqCst);
                    None
                }
                Answer::Failed => match self.mend(board, &mut builds, &said, &parts, &mut moved) {
                    Ok(true) => None,
                    Ok(false) => Some(AGAIN_MS),
                    // An answer is missing, and main still stops everybody: soon again, later each time.
                    Err(Fault(why)) => {
                        (self.say)(&why);
                        Some(self.conf.look_ms.saturating_mul(1 << silent.min(6)))
                    }
                },
                Answer::NotAnswered(why) => {
                    (self.say)(&format!("nobody says whether main builds at {}: {why}", head.commit));
                    // No command will not come by asking again: said once, and this head is asked no more.
                    Some(if why == crate::far::NO_COMMAND { u64::MAX } else { self.conf.look_ms })
                }
            };
            silent = rest.map_or(0, |_| silent + 1);
            rests = rest.map(|ms| (head.commit, self.time.now_ms().saturating_add(ms)));
        }
        Ok(())
    }

    /// Whether the newest head can go unasked until the next look: nothing speaks against it, and nobody is served by asking
    /// sooner. It stands for the whole of its belief ([BELIEVED_MS]), and not two checks less: taking that off left it barely
    /// waiting under load, while the changes at the door stood behind it. Where nobody waits at the door it stands too, for
    /// the 30 core-seconds a landing spent on a question nobody needed. A time is known for such a check, or the head goes
    /// first at once, as it does when anybody has said red since, or one of them was not by the door.
    fn may_stand(&self, builds: &Builds, parts: &BTreeSet<String>) -> bool {
        let Some(since) = builds.unproven_since() else { return false };
        if self.types.usual_ms(&Check::Types(parts.clone().into())).is_none() { return false }
        let until = since.saturating_add(BELIEVED_MS);
        self.time.now_ms().saturating_add(self.conf.look_ms) < until
    }

    fn build(&self, builds: &Builds, head: &Place, parts: &BTreeSet<String>) -> Result<Proof, Fault> {
        if let Some(said) = builds.said(&head.commit).filter(|p| matches!(&p.check, Check::Types(of) if parts.is_subset(of))) {
            return Ok(said.clone());
        }
        let ask = Ask { check: Check::Types(parts.clone().into()), place: head.clone(), why: For::Main, change: None, wall_ms: self.types_wall_ms };
        let said = self.types.run(std::slice::from_ref(&ask)).into_iter().find(|p| p.check == ask.check && p.place == ask.place).ok_or_else(|| Fault("a type check was asked and nobody answered".into()))?;
        self.log.append(self.time.now_ms(), Event::Answered(said.clone()))?;
        Ok(said)
    }

    /// True: what broke main went out, or main builds after all.
    fn mend(&self, board: &Board, builds: &mut Builds, said: &Proof, parts: &BTreeSet<String>, moved: &mut (u8, Option<Oid>)) -> Result<bool, Fault> {
        let head = &said.place;
        builds.follow(self.log)?;
        if builds.cured_since(&head.commit, parts) {
            (self.say)(&format!("main did not build at {}, and a cure has landed since. Nobody goes out", head.commit));
            return Ok(true);
        }
        // How long this has been and who is suspected, once for each search. The bound is the door's; this line needs no more.
        if let Some(note) = builds.note(self.time.now_ms(), Default::default()) {
            (self.say)(&note);
        }
        let mut search = Search { engine: self, head, parts, suspects: builds.suspects(&head.commit, parts), red: vec![said.clone()], green: Vec::new(), with_first: BTreeMap::new() };
        let guilty = match search.guilty() {
            Ok(guilty) => guilty,
            Err(Stop::Changed) => {
                (self.say)("A cure landed for part of the break. Search the newer head before taking anybody out");
                return Ok(true);
            }
            Err(Stop::Builds) => {
                (self.say)(&format!("main was said not to build at {}, and it does. Nobody goes out", head.commit));
                return Ok(true);
            }
            Err(Stop::Nobody(why)) => {
                (self.say)(&format!("main does not build at {} and nobody goes out: {why}", head.commit));
                return Ok(false);
            }
            Err(Stop::Fault(fault)) => return Err(fault),
        };
        let why = format!("main does not build with it: {} {}", said.runner, said.job);
        let names: Vec<&str> = guilty.iter().map(|l| l.change.0.as_str()).collect();
        let boxes: BTreeSet<&str> = search.red.iter().filter_map(|p| crate::take_out::box_of(&p.runner)).collect();
        let one_place = self.types.one_place();
        let distinct_jobs = |ps: &[Proof]| ps.iter().filter(|p| !p.job.is_empty()).map(|p| p.job.as_str()).collect::<BTreeSet<_>>().len();
        let red_confirmed = if one_place { distinct_jobs(&search.red) >= 2 } else { boxes.len() >= 2 };
        let green_confirmed = !one_place
            || (!search.green.is_empty()
                && search.green.iter().all(|p| p.answer == Answer::Passed && p.place.tree == search.green[0].place.tree)
                && distinct_jobs(&search.green) >= 2);
        let confirmed = red_confirmed && green_confirmed;
        let only_named = if !red_confirmed {
            Some(if one_place { "only one job says so".to_owned() } else { format!("only one known box says so {boxes:?}") })
        } else if !green_confirmed {
            Some("only one green job says so".to_owned())
        } else {
            let word = || guilty.iter().find_map(|l| Some(format!("{} {}, and that needs somebody's word", l.change.0, l.touched.needs_a_word()?)));
            word().or_else(|| guilty.iter().find_map(|l| Some(format!("{} {}", l.change.0, self.conf.out.by_row(l)?))))
        };
        if let Some(not) = only_named {
            if let Some((l, kept)) = guilty.iter().find_map(|l| Some((l, self.conf.out.by_row(l)?))).filter(|_| confirmed) {
                self.kept_by_row(&l.change, &format!("{why}. It {kept}. Next: enter its cure, or fleet land undo {} WHY", l.change.0))?;
            }
            (self.say)(&format!("!!!! {} BROKE MAIN AND STAYS, ONLY NAMED: {not}. {why}", names.join(" and ")));
            return Ok(false);
        }
        // What main takes after the head that was last seen broken may be the cure, and nothing is pushed over it unasked.
        let words = self.types.words(said).map(|said| without_warnings(&said)).unwrap_or_default();
        let red_on = search.red.last().map_or(&head.commit, |p| &p.place.commit);
        let held = SinceBroken { enter: self.enter, red_on, words, guilty: &guilty, stopped: AtomicBool::new(false) };
        let enter: &dyn Enter = if moved.0 < ASKS_AT_THE_PUSH {
            &held
        } else if moved.1.as_ref() == Some(red_on) {
            // No newer head was asked since the last stop: what stopped it is still unasked, and nothing goes over it.
            (self.say)(&format!("main does not build at {red_on} and nobody goes out yet: {ASKS_AT_THE_PUSH} times its push stopped, and no newer head was asked"));
            // The next try is held again: what stopped it may never reach main, and then only the door can say so.
            *moved = (0, None);
            return Ok(false);
        } else {
            (self.say)(&format!("main moved {ASKS_AT_THE_PUSH} times under this take-out, which goes now without another look"));
            self.enter
        };
        // The newest first: what stands on another goes before it.
        for l in guilty.iter().rev() {
            (self.say)(&format!("{} goes out: {why}", l.change.0));
            // Not named in the record: a cure on main frees it without this change going out.
            let went = self.named(enter, &board.going, &l.change, &Named::own(BUILD_WORD), &why, false);
            if held.stopped.load(Ordering::SeqCst) {
                *moved = (moved.0.saturating_add(1), Some(red_on.clone()));
                (self.say)(&format!("what may cure it has landed since it was seen broken at {red_on}: nothing is pushed, and it is asked again"));
                return Ok(true);
            }
            went?;
        }
        *moved = (0, None);
        Ok(true)
    }
}

/// The way out of a change that broke main, as the engine itself takes it: stopped at its push by what a take-out for a test is
/// stopped by ([may_be_the_cure]), the red's own files being those the compiler names. Not by any landing: main moves faster
/// than a search, and it would never be mended. A person's word does not come this way.
struct SinceBroken<'a> {
    enter: &'a dyn Enter,
    red_on: &'a Oid,
    words: String,
    guilty: &'a [&'a Landed],
    stopped: AtomicBool,
}

impl Enter for SinceBroken<'_> {
    fn enter(&self, change: &Change) -> Result<Entered, Fault> {
        self.enter.enter(change)
    }
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        self.enter.undo(change, because)
    }
    fn undo_at_read_first(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool) -> Result<Option<Entered>, Fault> {
        let stops = |_: &Oid, since: &[Since]| {
            let own = |paths: &BTreeSet<String>| names_a_file_of(&self.words, paths);
            let found = self.guilty.iter().any(|of| may_be_the_cure(since, &own, of).is_some());
            self.stopped.store(found, Ordering::SeqCst);
            found
        };
        let end = self.enter.undo_unless(change, commit, because, read_first, &Cure { red_on: self.red_on, stops: &stops, by_heads: false });
        // It can have been stopped by one that never landed, and have gone after all, or have failed by itself.
        self.stopped.fetch_and(matches!(end, Ok(None)), Ordering::SeqCst);
        end
    }
    fn reenter(&self, change: &ChangeId, commit: &Oid) -> Result<Option<Entered>, Fault> {
        self.enter.reenter(change, commit)
    }
}

impl<'a> Search<'a> {
    /// Who goes, the oldest first: more than one where each of them breaks main by itself.
    fn guilty(&mut self) -> Result<Vec<&'a Landed>, Stop> {
        if self.suspects.is_empty() {
            return Err(Stop::Nobody("nothing landed since it last built".into()));
        }
        if let Some(words) = self.engine.types.words(&self.red[0]).map(|said| without_warnings(&said)) {
            let all: Vec<usize> = (0..self.suspects.len()).collect();
            let (touch, rest): (Vec<usize>, Vec<usize>) = all.into_iter().partition(|&n| names_a_file_of(&words, &self.suspects[n].touched.paths));
            for (group, all) in [(touch, true), (rest, false)] {
                let few = self.likeliest(&words, group, all);
                match self.each_out(&few)? {
                    Tried::Guilty(n, cured, used_not_on) => {
                        let (without, first) = *cured;
                        if self.now_as_well(&[n], Basis::Single, Some((without, first, used_not_on)))? {
                            return Ok(vec![self.suspects[n]]);
                        }
                        break;
                    }
                    Tried::Several(all) => {
                        if self.now_as_well(&all, Basis::Several, None)? {
                            return Ok(all.into_iter().map(|n| self.suspects[n]).collect());
                        }
                        break;
                    }
                    Tried::Nobody => {}
                    Tried::WithALater => break,
                }
            }
        }
        let mut out: Vec<usize> = Vec::new();
        while out.len() < self.engine.conf.out.guilty_a_red.max(1) {
            // Without all of these this head builds, so what else main has came later.
            let Some(n) = self.first_break(&out)? else { break };
            out.push(n);
            out.sort_unstable();
            if self.now_as_well(&out, Basis::Prefix, None)? {
                break;
            }
        }
        Ok(out.into_iter().map(|n| self.suspects[n]).collect())
    }

    /// The few whose changed lines hold the rarest of the compiler's words; of equals the newest. `all`: also those with none.
    fn likeliest(&self, words: &str, of: Vec<usize>, all: bool) -> Vec<usize> {
        let few = self.engine.conf.out.each_at_once;
        if all && of.len() <= few {
            return of;
        }
        likeliest(&names(&faults(words)), of.into_iter().map(|n| (n, self.engine.trees.lines(self.suspects[n]))), few, all)
    }

    /// This head without each of these, side by side, and with nothing that landed after each: there it does not build when the
    /// change broke main itself. When it builds there a later one broke it, and that one is searched.
    fn each_out(&mut self, tried: &[usize]) -> Result<Tried, Stop> {
        let mut made: Vec<(usize, bool, Place)> = Vec::new();
        for &n in tried {
            let Some(without) = self.without(&[self.suspects[n]])? else { continue };
            made.push((n, true, without));
            if n + 1 < self.suspects.len() && !self.with_first.contains_key(&(n + 1)) {
                made.extend(self.first_of(n + 1, &[])?.map(|place| (n, false, place)));
            }
        }
        if made.is_empty() {
            return Ok(Tried::Nobody);
        }
        let singles = made.iter().filter(|(_, without, _)| *without).count();
        let mut places: Vec<Place> = made.iter().map(|(_, _, p)| p.clone()).collect();
        // Without all of them, and without all of them but one, in the same round: a second round is what costs.
        let without_but = |kept: Option<usize>| -> Result<Option<Place>, Fault> {
            let away: Vec<&Landed> = tried.iter().rev().filter(|n| Some(**n) != kept).map(|&n| self.suspects[n]).collect();
            self.without(&away)
        };
        let all = if tried.len() > 1 { without_but(None)? } else { None };
        let mut but: Vec<usize> = Vec::new();
        if let Some(all) = &all {
            places.push(all.clone());
            // Of two, the one without the other is the trial above.
            for &n in tried.iter().filter(|_| tried.len() > 2) {
                if let Some(place) = without_but(Some(n))? {
                    but.push(n);
                    places.push(place);
                }
            }
        }
        let used_not_on = self.red.len() == 1 && crate::take_out::box_of(&self.red[0].runner).is_some();
        let mut proofs = self.round(&places)?.into_iter();
        let mut cures: Vec<(usize, Place, Proof)> = Vec::new();
        for ((n, without, place), proof) in made.into_iter().zip(proofs.by_ref()) {
            if without {
                if proof.answer == Answer::Passed {
                    cures.push((n, place, proof));
                }
            } else {
                self.with_first.insert(n + 1, proof);
            }
        }
        if cures.is_empty() && all.is_some() && proofs.next().is_some_and(|p| p.answer == Answer::Passed) {
            // Of two, both only where each could be left in alone: one that does not come out by itself is not shown to be guilty.
            let mut several: Vec<usize> = match tried.len() {
                2 if singles == 2 => tried.to_vec(),
                _ => but.into_iter().zip(proofs).filter(|(_, p)| p.answer == Answer::Failed).map(|(n, _)| n).collect(),
            };
            several.sort_unstable();
            if several.len() > 1 && several.len() <= self.engine.conf.out.guilty_a_red {
                return Ok(Tried::Several(several));
            }
        }
        let any_cure = !cures.is_empty();
        let itself = |(n, _, _): &(usize, Place, Proof)| self.with_first.get(&(n + 1)).is_none_or(|p| p.answer == Answer::Failed);
        Ok(match cures.into_iter().filter(itself).max_by_key(|(n, _, _)| *n) {
            Some((n, place, proof)) => Tried::Guilty(n, Box::new((place, proof)), used_not_on),
            None if !any_cure => Tried::Nobody,
            None => Tried::WithALater,
        })
    }

    /// The head it is about without these. None: later changes stand on one of them.
    fn without(&self, away: &[&Landed]) -> Result<Option<Place>, Fault> {
        Ok(match self.engine.trees.without(self.head, away)? {
            Made::Place(place) => Some(place),
            Made::Clash(_) => None,
        })
    }

    /// This head with its first `n` suspects, those of `out` away as well.
    fn first_of(&self, n: usize, out: &[usize]) -> Result<Option<Place>, Fault> {
        let away: Vec<&Landed> = (0..self.suspects.len()).rev().filter(|i| *i >= n || out.contains(i)).map(|i| self.suspects[i]).collect();
        if away.is_empty() { Ok(Some(self.head.clone())) } else { self.without(&away) }
    }

    /// The first landing with which this head does not build, those of `out` away. None: without them it builds.
    fn first_break(&mut self, out: &[usize]) -> Result<Option<usize>, Stop> {
        let mut said_of = if out.is_empty() { self.with_first.clone() } else { BTreeMap::new() };
        let len = self.suspects.len();
        loop {
            let builds = |n: &usize| said_of[n].answer == Answer::Passed;
            let good = said_of.keys().copied().filter(builds).max();
            let bad = said_of.keys().copied().filter(|n| !builds(n) && Some(*n) > good).min().unwrap_or(len);
            if good == Some(len) {
                return Ok(None);
            }
            if let Some(good) = good.filter(|good| bad - good == 1 && (out.is_empty() || said_of.contains_key(&bad))) {
                return Ok(Some(good));
            }
            if said_of.get(&0).is_some_and(|p| p.answer == Answer::Failed) {
                return Err(Stop::Nobody("it does not build without all that landed since it last did".into()));
            }
            // Without all of them first, or nobody is to blame; and with some of them in the same round.
            let from = good.map_or(1, |good| good + 1);
            let inside = bad.saturating_sub(from);
            let k = self.engine.conf.out.commits_a_round.max(1).min(inside);
            let mut points: BTreeSet<usize> = (1..=k).map(|j| from + j * inside / (k + 1)).collect();
            points.extend(good.is_none().then_some(0));
            points.extend((!out.is_empty() && !said_of.contains_key(&len)).then_some(len));
            let mut made: Vec<(usize, Place)> = Vec::new();
            for n in points {
                made.extend(self.first_of(n, out)?.map(|place| (n, place)));
            }
            if made.is_empty() || good.is_none() && made[0].0 != 0 {
                return Err(Stop::Nobody("the changes since it last built do not come apart".into()));
            }
            let proofs = self.round(&made.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>())?;
            said_of.extend(made.into_iter().map(|(n, _)| n).zip(proofs));
        }
    }

    /// Confirm the proposed removal against the newest head. Ask all the comparisons in the same round.
    fn now_as_well(&mut self, indices: &[usize], basis: Basis, single_green: Option<(Place, Proof, bool)>) -> Result<bool, Stop> {
        let out: Vec<&Landed> = indices.iter().rev().map(|&n| self.suspects[n]).collect();
        let parts: BTreeSet<&String> = out.iter().flat_map(|l| &l.touched.parts).collect();
        let (newest, news) = self.since(&self.head.commit)?;
        if news.iter().any(|l| l.undoes.as_ref().is_some_and(|gone| out.iter().any(|o| o.change == *gone))) {
            return Err(Stop::Builds);
        }
        let changed = news.iter().any(|l| l.touched.parts.iter().any(|p| parts.contains(p)));
        if matches!(basis, Basis::Single) && !changed {
            return match single_green {
                Some((removal, first, used_not_on)) => self.confirm_green(&removal, first, used_not_on),
                None => Ok(true),
            };
        }
        let mut places = vec![newest];
        match self.engine.trees.without(&places[0], &out)? {
            Made::Place(place) => places.push(place),
            // A dependent can go with a proven break, but a clash cannot prove a group.
            Made::Clash(_) if matches!(basis, Basis::Several) => return Ok(false),
            Made::Clash(_) => {}
        }
        let retained = places.len();
        // A later cure can leave just one of several faults. Make sure each removal is still necessary.
        if out.len() > 1 && (changed || matches!(basis, Basis::Several)) {
            for i in 0..out.len() {
                let mut others = out.clone();
                others.remove(i);
                let Made::Place(kept) = self.engine.trees.without(&places[0], &others)? else { return Ok(false) };
                places.push(kept);
            }
        }
        let prefixes = places.len();
        // An unnamed neighbour may be the later half of an interaction. Prove each green -> red transition
        // without the earlier faults, which can mask a green prefix. Otherwise fall back to the prefix search.
        if matches!(basis, Basis::Several) {
            for (i, &n) in indices.iter().enumerate() {
                let Some(before) = self.first_of(n, &indices[..i])? else { return Ok(false) };
                let Some(after) = self.first_of(n + 1, &indices[..i])? else { return Ok(false) };
                places.extend([before, after]);
            }
        }
        let proofs = self.ask(&places, &BTreeSet::new())?;
        if proofs[0].answer == Answer::Passed {
            return Err(Stop::Builds);
        }
        self.red.push(proofs[0].clone());
        if proofs[retained..prefixes].iter().any(|p| p.answer == Answer::Passed) {
            return if changed { Err(Stop::Changed) } else { Ok(false) };
        }
        let (transitions, _) = proofs[prefixes..].as_chunks::<2>();
        let cured = retained == 1 || proofs[1].answer == Answer::Passed;
        let ok = cured && transitions.iter().all(|[before, after]| before.answer == Answer::Passed && after.answer == Answer::Failed);
        if !ok {
            self.green.clear();
            return Ok(false);
        }
        if retained > 1 {
            self.confirm_green(&places[1], proofs[1].clone(), false)
        } else {
            self.green.clear();
            Ok(true)
        }
    }

    /// On a single registered machine, ask a second fresh green check on the actual removal tree (toggling `not_on` so
    /// `ByFab` never replays the first job's idempotency key) so `mend` requires two distinct named green jobs.
    fn confirm_green(&mut self, removal: &Place, first: Proof, used_not_on: bool) -> Result<bool, Stop> {
        self.green.clear();
        if !self.engine.types.one_place() {
            self.green.push(first);
            return Ok(true);
        }
        let not_on = if used_not_on {
            BTreeSet::new()
        } else {
            let who = crate::take_out::box_of(&first.runner).unwrap_or("again");
            BTreeSet::from([who.to_owned()])
        };
        let second = self.ask(std::slice::from_ref(removal), &not_on)?.remove(0);
        if second.answer != Answer::Passed {
            return Ok(false);
        }
        self.green = vec![first, second];
        Ok(true)
    }

    /// Main as it stands, and what landed on it after this commit.
    fn since(&self, commit: &Oid) -> Result<(Place, Vec<Landed>), Fault> {
        (self.engine.follow)()?;
        let mut news: Vec<Landed> = Vec::new();
        let mut newest = self.head.clone();
        for e in self.engine.log.after(0, usize::MAX)? {
            let Event::Landed(l) = &e.event else { continue };
            newest = l.place.clone();
            if l.place.commit == *commit {
                news.clear();
            } else {
                news.push(l.clone());
            }
        }
        Ok((newest, news))
    }

    /// One round beside each other. The first one asks the head itself once more as well, and all of it on another box.
    fn round(&mut self, places: &[Place]) -> Result<Vec<Proof>, Stop> {
        if self.red.len() > 1 {
            return Ok(self.ask(places, &BTreeSet::new())?);
        }
        let all: Vec<Place> = std::iter::once(self.head).chain(places).cloned().collect();
        let mut proofs = self.ask(&all, &[self.red[0].runner.clone()].into())?;
        let head = proofs.remove(0);
        if head.answer == Answer::Passed {
            return Err(Stop::Builds);
        }
        self.red.push(head);
        Ok(proofs)
    }

    /// An answer for each place, asked again as often as allowed where there was none.
    fn ask(&self, places: &[Place], not_on: &BTreeSet<String>) -> Result<Vec<Proof>, Fault> {
        let e = self.engine;
        let mut answers: BTreeMap<usize, Proof> = BTreeMap::new();
        let mut why = "a type check was asked and nobody answered".to_string();
        for _ in 0..=e.conf.out.ask_again {
            let open: Vec<usize> = (0..places.len()).filter(|n| !answers.contains_key(n)).collect();
            if open.is_empty() {
                break;
            }
            // This head once more on another box is the question whether main builds, and that box may be at it already.
            let has_box = not_on.iter().any(|r| crate::take_out::box_of(r).is_some());
            let whom = |n: usize| if has_box && places[n] == *self.head { For::Main } else { For::Out };
            let asks: Vec<Ask> = open.iter().map(|&n| Ask { check: Check::Types(self.parts.clone().into()), place: places[n].clone(), why: whom(n), change: None, wall_ms: e.types_wall_ms }).collect();
            for p in e.types.run_but(&asks, not_on) {
                let Some(at) = (0..asks.len()).find(|&n| asks[n].place == p.place && asks[n].check == p.check && !answers.contains_key(&open[n])) else { continue };
                e.log.append(e.time.now_ms(), Event::Answered(p.clone()))?;
                match &p.answer {
                    Answer::NotAnswered(said) => why.clone_from(said),
                    _ => drop(answers.insert(open[at], p)),
                }
            }
        }
        if answers.len() < places.len() {
            return Err(Fault(format!("whose change broke the build is not answered: {why}")));
        }
        Ok(answers.into_values().collect())
    }
}
