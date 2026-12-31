//! Who checks types now, and who waits for it. A change that finds a free check goes alone and at once. Plain changes that come
//! while no check is free wait, and the first of them that gets one takes along the others that wait: each is merged onto the
//! one before it, a commit of its own, and one type check of the last answers for all.
//!
//! Where a check waits for a room too ([Run::room](crate::seams::Run::room)), a free place is not enough: main's own check may
//! have the next room. The first in line asks for the room before anybody is taken along, one of them at a time and with no
//! lock held, and stays in the line meanwhile. When the room is there, or none came in time, those that wait then go together,
//! the first in line first. Until then their commits are made on main as the log has it, so the room does not stand and wait
//! for Git. Is one there that goes alone and before them, a take-out for one, it gets the place and the room goes back.
//!
//! A green check says that each of them has passed. Where joins are checked behind main ([Joined::Behind]) nobody stands still
//! for a group: as many are checked at once as there are free places, and their commits are merged onto main as it is by
//! then, in their order and with one push, by the rules that hold for one that passed alone ([join_all](crate::enter_merge)).
//! One of a green group that does not go onto main any more goes its own way. The others stood on it, so they are put together
//! again without it on main as it is by then and are checked at once, in the place that their group holds.
//! Where the door checks the joins there is one group at a time and main stands still for it: what was checked together goes
//! in with one push of exactly the checked commit, or all of it begins again.
//!
//! Red, or no answer: the lower half is asked, and so on. Each half that is green goes in at once. The one that turned it red
//! is out, and those above it wait for the next check.
//!
//! Before that the compiler's words are used, as where main does not build ([crate::said]): those that it speaks of stand aside
//! and one check answers for the others. A crate that fails hides those built on it, so this goes on as long as the words name
//! somebody new; else the halves are asked. Who stood aside is not refused for that: each is checked by itself on main with
//! the others in it, and goes in when that says so. Those that pass at the same time are checked once more on top of the
//! first of them, so of two that only fail together the later one is out.

use super::{held, history, parts::Parts, wait, Door, Made, Step, Way};
use crate::enter_merge::{Before, Gone, Merge, Merged, Pass, Sent, Stood, Take};
use crate::kinds::*;
use crate::log::Event;
use crate::said::{faults, likeliest, names_a_file_of, quoted, taken_away, without_warnings};
use crate::seams::{Ask, For, Room};
use crate::words;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// At most so many are looked at only because their lines hold a name that the compiler speaks of.
const BY_NAMES: usize = 3;
/// How often it is looked who has come while a group stands for a room.
const LOOK: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(super) struct Line {
    now: Mutex<Now>,
    moved: Condvar,
}

#[derive(Default)]
struct Now {
    seq: u64,
    checking: usize,
    /// One of those that wait has a place at the checks and asks for a room for them.
    stands: bool,
    /// So many of these check one that the compiler's words name.
    named: usize,
    /// The last place went to one of those.
    named_last: bool,
    /// Who waits, by its rank and then by the time the change was asked. Those that may go with others say who they are.
    waits: BTreeMap<Spot, Option<Member>>,
    group: bool,
    told: BTreeMap<Spot, Told>,
}

/// Who goes before whom at the checks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Rank {
    /// It mends main.
    First,
    Plain,
    /// The compiler's words name it, so its answer is mostly for its own author. While others wait, those have one place at most
    /// and never two in a row, and else they leave one free for who comes. So the search holds nobody up, and it comes to an
    /// end under any load.
    Named,
}

/// Its rank, asked at, and a number of its own.
type Spot = (Rank, u64, u64);

#[derive(Clone)]
struct Member {
    change: ChangeId,
    take: Take,
    /// Its last merge, onto main or onto the one before it.
    merged: Merged,
    chosen: (Vec<TestId>, Option<NoneOwed>),
    from_ms: u64,
    /// The change, where its push may have to wait for its reader ([Door::reader_until]).
    reader: Option<Change>,
}

/// Those that wait, the first first.
type Waits = Vec<(Spot, Member)>;

/// One of a group, merged onto the one before it.
struct One {
    seat: Spot,
    who: Member,
    merged: Merged,
    touched: Touched,
}

/// What became of one that was taken along. One that has to go once more waits again where it stood.
enum Told {
    /// It is on main as this commit.
    In(Merged),
    /// It is red on main as it is.
    Red(Proof),
    /// Merge again on main, not on the head it saw before waiting.
    Again,
    /// It passed as this merge on the others, which are in, and goes on main by itself: its reader has not answered.
    Passed(Box<(Merged, Made)>),
    /// It finds out by itself.
    Alone,
    /// The same, and the compiler's words name it.
    Named,
    /// One box says that it does not build by itself on main as it is. It asks another one, and nobody waits for that.
    Doubted(Box<Ask>, Proof),
    Unknown(String),
    /// It does the work for all of these, itself the last of them.
    Leads(Work),
}

/// What one of a group does for all of it. That is the last one, which is mostly the last to hear: whoever does it can not
/// answer its own author before the end.
struct Work {
    who: Waits,
    /// They stood aside in their group, and each is checked by itself first. They have no place at the checks yet.
    aside: bool,
    found: Found,
}

/// What waiting for a room brought.
#[derive(Default)]
struct Found {
    /// Its first check runs here. None: rooms are not waited for.
    room: Option<Box<dyn Room>>,
    /// Those that wait were merged one onto the other meanwhile, on main as the log has it.
    made: bool,
    /// Main has moved meanwhile from under the one that asked.
    moved: bool,
}

enum Turn<'a> {
    Alone(Checking<'a>),
    Together(Group<'a>, Work),
    Told(Told),
}

/// A free place at the checks, until this is dropped, with the rank it was taken with and the room that is there for its first check.
pub(super) struct Checking<'a>(&'a Line, Rank, Option<Box<dyn Room>>);

impl Checking<'_> {
    pub(super) fn room(&mut self) -> Option<Box<dyn Room>> {
        self.2.take()
    }
}

impl Drop for Checking<'_> {
    fn drop(&mut self) {
        let mut now = self.0.lock();
        now.checking -= 1;
        now.named -= usize::from(self.1 == Rank::Named);
        drop(now);
        self.0.moved.notify_all();
    }
}

/// Ends the making when the wait for a room is over, also by a panic: else [Door::stand] never leaves its scope.
struct There<'a>(&'a AtomicBool, &'a Line);

impl Drop for There<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.moved.notify_all();
    }
}

/// The one that stands for a room. By a panic there it leaves the line and frees its place, so the next one stands.
struct Standing<'a>(&'a Line, Spot);

impl Drop for Standing<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut now = self.0.lock();
            now.stands = false;
            now.checking -= 1;
            now.waits.remove(&self.1);
            drop(now);
            self.0.moved.notify_all();
        }
    }
}

/// Those that are checked together, the place at the checks that they have, and the rank they wait for one with. Whoever has heard nothing when this ends
/// finds out by itself, so nobody waits for ever.
struct Group<'a>(&'a Line, RefCell<BTreeSet<Spot>>, RefCell<Option<Checking<'a>>>, Rank);

impl Group<'_> {
    /// The first word counts.
    fn tell(&self, who: Spot, told: Told) {
        if self.1.borrow_mut().remove(&who) {
            self.0.lock().told.insert(who, told);
            self.0.moved.notify_all();
        }
    }

    /// Those that have heard nothing wait for the next check, each where it stood.
    fn back(&self, rest: impl Iterator<Item = (Spot, Member)>) {
        let mut open = self.1.borrow_mut();
        self.0.lock().waits.extend(rest.filter(|(at, _)| open.remove(at)).map(|(at, who)| (at, Some(who))));
        self.0.moved.notify_all();
    }

    /// Those that stood aside go on by themselves: who has gone in need not wait for them. They wait for a place of their own.
    fn hand_over(&self, who: Waits) {
        let mut open = self.1.borrow_mut();
        for (at, _) in &who {
            open.remove(at);
        }
        self.0.lock().leads(Work { who, aside: true, found: Found::default() });
        self.0.moved.notify_all();
    }

    /// Re-acquires a place at the checks if it was given up while waiting behind a take-out or a road.
    fn hold(&self, at_once: &dyn Fn() -> usize) {
        if self.2.borrow().is_none() {
            let place = self.0.wait(at_once, self.3, 0);
            *self.2.borrow_mut() = Some(place);
        }
    }
}

impl Drop for Group<'_> {
    fn drop(&mut self) {
        let rest = self.1.borrow().clone();
        rest.into_iter().for_each(|who| self.tell(who, Told::Alone));
        self.0.lock().group = false;
        self.0.moved.notify_all();
    }
}

/// One of a group on its way to main, as [Before] sees one that has passed.
pub(super) struct Passed<'a> {
    door: &'a Door<'a>,
    change: &'a ChangeId,
    made: Made,
    /// Top commit of the checked slice, whose part graph governed the group type check.
    checked_tip: Oid,
    passed_on: Place,
    /// Latest commit OID inserted into `door.made` by `going`; cleared once handed off to a landed/unknown push.
    inserted: Mutex<Option<Oid>>,
}

impl<'a> Passed<'a> {
    pub(super) fn new(door: &'a Door<'a>, change: &'a ChangeId, made: Made, checked_tip: Oid, passed_on: Place) -> Self {
        Self { door, change, made, checked_tip, passed_on, inserted: Mutex::default() }
    }

    pub(super) fn keep_made(&self) {
        held(&self.inserted).take();
    }

    fn seen(&self, merged: &Merged) -> Result<(Touched, Arc<Parts>), Fault> {
        let parts = self.door.parts_at(&merged.place.commit)?;
        Ok((self.door.touched(merged.paths.clone(), &parts, &merged.place), parts))
    }
}

impl Drop for Passed<'_> {
    fn drop(&mut self) {
        if let Some(commit) = held(&self.inserted).take() {
            held(&self.door.made).remove(&commit);
        }
    }
}

impl Before for Passed<'_> {
    /// It has passed, and nothing asks again.
    fn pass(&self, _: &Merged) -> Pass {
        Pass::Again
    }

    /// A no or sticky read-first that came since: then each goes alone, and this one is refused there.
    fn expired(&self, _: &Merged) -> Result<bool, String> {
        self.door.read_log().map_err(|e| e.0)?;
        let (handed, asked) = {
            let book = self.door.book();
            (book.handed.get(self.change).cloned(), book.asked_change.get(self.change).cloned())
        };
        let Some((tip, author, family)) = handed else { return Ok(false) };
        let (read_first, sticky) = match asked {
            Some(c) => {
                let sticky = self.door.sticky_read_first(&c).map_err(|e| e.0)?;
                let rf = c.read_first
                    || !sticky.is_empty()
                    || self.made.touched.dangers.iter().any(|d| d.always_read_first())
                    || (self.door.project.dangers_mode == DangersMode::ReadFirst && !self.made.touched.dangers.is_empty());
                (rf, sticky)
            }
            None => (
                self.made.touched.dangers.iter().any(|d| d.always_read_first())
                    || (self.door.project.dangers_mode == DangersMode::ReadFirst && !self.made.touched.dangers.is_empty()),
                Vec::new(),
            ),
        };
        Ok(!sticky.is_empty() || self.door.noes(&tip, &author, &family, read_first, &sticky).map_err(|e| e.0)?.iter().any(|held| held.counts))
    }

    fn apart(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        let Ok((touched, parts)) = self.seen(merged) else { return false };
        if !merged.stale.is_empty() || touched != self.made.touched || !parts.touched(theirs).is_disjoint(&touched.parts) {
            return false;
        }
        if merged.place.commit == self.checked_tip {
            return true;
        }
        let Ok(tip_parts) = self.door.parts_at(&self.checked_tip) else { return false };
        tip_parts.touched(theirs).is_disjoint(&tip_parts.touched(&merged.paths))
    }

    fn changes_parts(&self, was: &Merged) -> bool {
        match (self.door.parts_at(&was.place.parent), self.door.parts_at(&was.place.commit)) {
            (Ok(before), Ok(after)) => before != after,
            _ => true,
        }
    }

    fn crosses(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        self.door.crosses(&merged.paths, theirs).unwrap_or_else(|| self.stands_back(merged, theirs))
    }

    fn looks_at_once(&self) -> Option<usize> {
        self.door.looks_at_once()
    }

    fn counts(&self, was: &Merged, next: &Merged, theirs: &BTreeSet<String>, strange: bool) -> bool {
        if !strange && next.paths == was.paths && next.paths.is_disjoint(theirs) && self.apart(next, theirs) {
            return true;
        }
        let lost = match self.door.lost_by(false, Some(&self.made.touched.dangers), next, strange, || Ok(self.seen(next)?.0)) {
            Ok(None) => return true,
            Ok(Some(why)) => why.into(),
            Err(e) => e.0,
        };
        let did = words::say_pass_lost(self.change, &next.place.parent, &lost);
        let _ = self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None });
        false
    }

    /// The secrets of what others changed beside it, before main has it.
    fn scan(&self, merged: &Merged) -> Pass {
        if self.door.project.secrets.is_empty() {
            return Pass::Yes;
        }
        match self.door.answers(&[self.door.asks(self.change, Check::Secrets, &merged.place)], true, None) {
            Ok(said) if said.iter().all(|p| p.answer == Answer::Passed) => Pass::Yes,
            // By itself it hears why.
            Ok(_) => Pass::Again,
            Err(e) => Pass::Unknown(e.0),
        }
    }

    fn scan_changed(&self, theirs: &BTreeSet<String>) -> bool {
        self.door.scan_changed(theirs)
    }

    fn rescan_same_lines(&self, paths: &BTreeSet<String>, theirs: &BTreeSet<String>) -> bool {
        self.door.rescan_same_lines(paths, theirs)
    }

    fn name(&self) -> String {
        self.change.0.clone()
    }

    fn behind(&self, who: &str, take_out: bool) {
        self.door.stands(self.change, Step::Behind(words::behind(who, take_out)));
    }

    fn waited(&self, who: &str, ms: u64) {
        self.door.say_waited(self.change, who, ms);
    }

    fn going(&self, merged: &Merged) {
        let prev = held(&self.inserted).replace(merged.place.commit.clone());
        if let Some(old) = prev.filter(|o| *o != merged.place.commit) {
            held(&self.door.made).remove(&old);
        }
        let touched = self.seen(merged).map_or_else(|_| self.made.touched.clone(), |(touched, _)| touched);
        let looked_at = self.door.looked_at(&self.passed_on, &merged.place);
        held(&self.door.made).insert(merged.place.commit.clone(), Made { touched, looked_at, ..self.made.clone() });
    }
}

impl One {
    /// As it waited.
    fn back(self) -> (Spot, Member) {
        (self.seat, self.who)
    }
}

impl Line {
    fn lock(&self) -> MutexGuard<'_, Now> {
        held(&self.now)
    }

    fn comes(&self, rank: Rank, asked_at_ms: u64, who: Option<Member>) -> Spot {
        let mut now = self.lock();
        now.seq += 1;
        let me = (rank, asked_at_ms, now.seq);
        now.waits.insert(me, who);
        me
    }

    /// Until a check is free for this one, and it is its turn.
    pub(super) fn wait(&self, at_once: &dyn Fn() -> usize, rank: Rank, asked_at_ms: u64) -> Checking<'_> {
        let me = self.comes(rank, asked_at_ms, None);
        let mut now = self.moved.wait_while(self.lock(), |now| !now.turn_of(at_once, &me)).unwrap_or_else(PoisonError::into_inner);
        now.waits.remove(&me);
        now.takes(rank);
        self.moved.notify_all();
        Checking(self, rank, None)
    }

    /// The same for one that may go with others, up to so `many`. Whoever stands in a chain of main needs main as it is, so
    /// nobody is taken along while there is one. `stand` waits for a room, and who goes along is settled after it.
    fn turn(&self, me: Spot, at_once: &dyn Fn() -> usize, many: usize, one_group: bool, chained: &dyn Fn() -> bool, stand: &dyn Fn() -> Found) -> Turn<'_> {
        let mut now = self.lock();
        loop {
            now = self.moved.wait_while(now, |now| !now.told.contains_key(&me) && (now.stands || !now.turn_of(at_once, &me))).unwrap_or_else(PoisonError::into_inner);
            match now.told.remove(&me) {
                Some(Told::Leads(mut work)) => {
                    let (place, rank) = if work.aside { (None, Rank::Named) } else { (Some(Checking(self, Rank::Plain, work.found.room.take())), Rank::Plain) };
                    return Turn::Together(Group(self, RefCell::new(work.who.iter().map(|m| m.0).collect()), RefCell::new(place), rank), work);
                }
                Some(told) => return Turn::Told(told),
                None => {}
            }
            now.takes(Rank::Plain);
            now.stands = true;
            drop(now);
            let found = {
                let _standing = Standing(self, me);
                stand()
            };
            now = self.lock();
            now.stands = false;
            self.moved.notify_all();
            let spots: Vec<Spot> = now.waits.iter().filter(|(_, who)| who.is_some()).map(|(at, _)| *at).take(many).collect();
            let alone = (one_group && now.group) || chained() || (spots.len() < 2 && !found.moved);
            // Who came before it meanwhile has the place, and all that go alone have it one by one.
            if now.waits.first_key_value().is_some_and(|(at, who)| who.is_none() || (alone && *at != me)) {
                now.checking -= 1;
                drop(now);
                drop(found);
                now = self.lock();
                continue;
            }
            if alone {
                now.waits.remove(&me);
                return Turn::Alone(Checking(self, Rank::Plain, found.room));
            }
            let who: Waits = spots.into_iter().filter_map(|at| Some((at, now.waits.remove(&at)??))).collect();
            now.group = true;
            now.leads(Work { who, aside: false, found });
        }
    }

    /// The first so `many` of those that may go together, as they wait now.
    fn first(&self, many: usize) -> Waits {
        self.lock().waits.iter().filter_map(|(at, who)| Some((*at, who.clone()?))).take(many).collect()
    }

    fn made(&self, who: Spot, merged: Merged) {
        if let Some(Some(who)) = self.lock().waits.get_mut(&who) {
            who.merged = merged;
        }
    }

    /// Up to so many more free places for those that are named, without waiting for one: none that another waits for.
    fn more(&self, at_once: usize, want: usize) -> Vec<Checking<'_>> {
        let mut now = self.lock();
        let free = if now.others_wait() { 0 } else { at_once.saturating_sub(now.checking).min(for_named(at_once).saturating_sub(now.named)).min(want) };
        (0..free).for_each(|_| now.takes(Rank::Named));
        (0..free).map(|_| Checking(self, Rank::Named, None)).collect()
    }

    pub(super) fn waiting(&self) -> usize {
        self.lock().waits.values().flatten().count()
    }

    /// Whether somebody already waits in the line, or no check place is free.
    fn busy(&self, at_once: usize) -> bool {
        let now = self.lock();
        !now.waits.is_empty() || now.stands || now.checking >= at_once.max(1)
    }
}

/// So many of these places at most are for those that are named while nobody else waits.
fn for_named(places: usize) -> usize {
    places.saturating_sub(1).max(1)
}

impl Now {
    /// The last of them does it, and hears of it as of everything else.
    fn leads(&mut self, work: Work) {
        if let Some(last) = work.who.last().map(|(at, _)| *at) {
            self.told.insert(last, Told::Leads(work));
        }
    }

    fn turn_of(&self, at_once: &dyn Fn() -> usize, me: &Spot) -> bool {
        let places = at_once().max(1);
        let Some(first) = self.waits.first_key_value().map(|(first, _)| first) else { return false };
        let named = self.waits.range((Rank::Named, 0, 0)..).next().map(|(named, _)| named);
        let next = match first.0 {
            Rank::First => Some(first),
            Rank::Plain => named.filter(|_| self.named == 0 && !self.named_last).or(Some(first)),
            Rank::Named => named.filter(|_| self.named < for_named(places)),
        };
        self.checking < places && next == Some(me)
    }

    /// Somebody waits whom the compiler does not speak of.
    fn others_wait(&self) -> bool {
        self.waits.first_key_value().is_some_and(|(first, _)| first.0 != Rank::Named)
    }

    fn takes(&mut self, rank: Rank) {
        self.checking += 1;
        self.named += usize::from(rank == Rank::Named);
        self.named_last = rank == Rank::Named;
    }
}

impl Door<'_> {
    /// So many type checks run at once: what the settings say, and no more than there are rooms where those that wait are checked
    /// together. Else they wait for a room themselves: who waited here would let a check behind main have every second turn.
    /// None: each starts as it comes.
    pub(super) fn at_once(&self) -> Option<usize> {
        self.limits.checks_at_once.into_iter().chain(self.others.run.at_once().filter(|_| self.limits.together > 1)).min()
    }

    /// Whether a group's commits are merged onto main as it is by then. Else main stands still for it.
    fn joins_behind(&self) -> bool {
        self.project.joined == Joined::Behind
    }

    /// Waits for a room, for whoever waits here when it is there. `on`: the main that the one who asks was merged onto.
    fn stand(&self, on: &Oid) -> Found {
        if self.others.run.at_once().is_none() {
            return Found::default();
        }
        let there = AtomicBool::new(false);
        std::thread::scope(|s| {
            let made = s.spawn(|| self.joins_behind() && self.make_ready(&there));
            let room = {
                let _there = There(&there, &self.line);
                self.others.run.room(For::Door, self.limits.check_ms)
            };
            let made = made.join().unwrap_or(false) && room.is_some();
            Found { room, made, moved: made && *held(&self.main) != *on }
        })
    }

    /// Merges those that wait one onto the other, and again when somebody has come or main has moved, until the room is there.
    /// Whether it was done once.
    fn make_ready(&self, there: &AtomicBool) -> bool {
        let mut made = None;
        while !there.load(Ordering::SeqCst) {
            let (main, all) = (held(&self.main).clone(), self.line.first(self.limits.together));
            let next = Some((main.clone(), all.iter().map(|(at, _)| *at).collect::<Vec<Spot>>()));
            if next != made {
                let mut below = main;
                for (at, who) in all {
                    if there.load(Ordering::SeqCst) {
                        return made.is_some();
                    }
                    // What does not fit is left out when the group is made, and hears so then.
                    let Ok(Some((merged, _))) = self.on(&below, &who) else { continue };
                    below = merged.place.commit.clone();
                    self.line.made(at, merged);
                }
                made = next;
            }
            drop(self.line.moved.wait_timeout_while(self.line.lock(), LOOK, |_| !there.load(Ordering::SeqCst)));
        }
        made.is_some()
    }

    /// Checks them together and tells each what became of it. A fault: all that have not heard yet find out by themselves.
    /// `made`: they stand on main as the log has it already, and there is a room that waits for them.
    fn many(&self, group: &Group, mut waits: Waits, mut made: bool) -> Result<(), Fault> {
        let _still = (!self.joins_behind()).then(|| self.git.still());
        let mut later = Vec::new();
        loop {
            let mut main = if std::mem::take(&mut made) {
                held(&self.main).clone()
            } else {
                // Those that have passed by now are on main before it is read, so that what is checked here is checked on them.
                if self.joins_behind() {
                    self.git.settle();
                }
                self.git.head().map_err(Fault)?
            };
            let (mut all, unfit) = self.stack(group,&main, waits)?;
            // Who does not fit on main itself hears so now: no check of others changes that, and with nobody else there the same
            // empty group would form forever.
            for (seat, who) in unfit {
                if all.is_empty() || self.on(&main, &who)?.is_none() {
                    group.tell(seat, Told::Again);
                } else {
                    later.push((seat, who));
                }
            }
            if all.is_empty() {
                group.back(later.into_iter());
                return Ok(());
            }
            let Some(mut said) = self.first_look(group, &main, &all)? else {
                group.back(later.into_iter().chain(all.into_iter().map(One::back)));
                return Ok(());
            };
            let mut aside: Waits = Vec::new();
            loop {
                let named = if said.answer == Answer::Failed { self.named(&said, &all, aside.len()) } else { BTreeSet::new() };
                if named.is_empty() {
                    break;
                }
                let (out, rest): (Vec<_>, Vec<_>) = all.into_iter().enumerate().partition(|(n, _)| named.contains(n));
                aside.extend(out.into_iter().map(|(_, one)| one.back()));
                let (fit, unfit) = self.stack(group,&main, rest.into_iter().map(|(_, one)| one.back()).collect())?;
                all = fit;
                // All others stand on those: each finds out by itself.
                if all.is_empty() {
                    group.back(later.into_iter());
                    return Ok(());
                }
                later.extend(unfit);
                let Some(next) = self.first_look(group, &main, &all)? else {
                    group.back(later.into_iter().chain(aside).chain(all.into_iter().map(One::back)));
                    return Ok(());
                };
                said = next;
            }
            if said.answer == Answer::Failed {
                group.hold(&|| self.at_once().unwrap_or(usize::MAX));
                said = self.sure(&self.asks_types(&main, &all)?, said)?;
            }
            let bad = (said.answer != Answer::Passed).then_some(said);
            let Some(good) = self.halves(group, &mut main, &all, bad)? else {
                return Ok(());
            };
            let all_in = good == all.len();
            // All have passed. Who has heard nothing stood on one that main did not take.
            let mut left: Waits = all.into_iter().map(One::back).filter(|(seat, _)| group.1.borrow().contains(seat)).collect();
            if all_in {
                self.follow_main(&mut main)?;
                aside.sort_by_key(|(seat, _)| *seat);
                // Where main stands still for this group it does so until all of them have heard.
                if self.joins_behind() && aside.len() > 1 {
                    group.hand_over(aside);
                } else {
                    later.extend(self.each(group, &mut main, aside)?);
                }
            } else {
                later.append(&mut left);
                later.extend(aside);
            }
            // At least one of them has gone its own way, so this comes to an end.
            if left.is_empty() {
                group.back(later.into_iter());
                return Ok(());
            }
            waits = left;
        }
    }

    /// Those that stood aside in their group, which is in.
    fn one_by_one(&self, group: &Group, aside: Waits) -> Result<(), Fault> {
        let mut main = self.git.head().map_err(Fault)?;
        let later = self.each(group, &mut main, aside)?;
        group.back(later.into_iter());
        Ok(())
    }

    /// Each merged onto the one before it, and those that have to wait: they do not fit, or are not plain there.
    fn stack(&self, group: &Group, main: &Oid, waits: Waits) -> Result<(Vec<One>, Waits), Fault> {
        let (mut all, mut later) = (Vec::<One>::new(), Vec::new());
        // Who may wait for its reader stands on top: the others go in without it.
        let mut waits = waits;
        waits.sort_by_key(|(_, who)| who.reader.is_some());
        for (seat, who) in waits {
            // What it does not fit has to be on main before that is an answer.
            match self.on(all.last().map_or(main, |below| &below.merged.place.commit), &who)? {
                Some((merged, touched)) => {
                    // The prefix may go without this waiter, and waiters can go in either order. Never let
                    // one supply what makes another build. Compare both on the same, unchanged parts graph.
                    if who.reader.is_some() && !all.is_empty() {
                        let parts = self.parts_at(&merged.place.commit)?;
                        if merged.paths != who.merged.paths || parts != self.parts_at(main)? || parts != self.parts_at(&merged.place.parent)?
                            || all.iter().any(|one| !parts.touched(&one.merged.paths).is_disjoint(&touched.parts))
                        {
                            group.tell(seat, Told::Alone);
                            continue;
                        }
                    }
                    all.push(One { seat, who, merged, touched });
                }
                None => later.push((seat, who)),
            }
        }
        Ok((all, later))
    }

    fn on(&self, below: &Oid, who: &Member) -> Result<Option<(Merged, Touched)>, Fault> {
        let made = if *below == who.merged.place.parent { Merge::Clean(who.merged.clone()) } else { self.git.merge(below, &who.take) };
        let Merge::Clean(merged) = made else { return Ok(None) };
        let touched = self.touched(merged.paths.clone(), self.parts_at(&merged.place.commit)?.as_ref(), &merged.place);
        Ok((merged.stale.is_empty() && touched.dangers.is_empty()).then_some((merged, touched)))
    }

    fn asks(&self, change: &ChangeId, check: Check, place: &Place) -> Ask {
        Ask { check, place: place.clone(), why: For::Door, change: Some(change.clone()), wall_ms: self.limits.check_ms }
    }

    /// The type check of the last of these, for all of them.
    fn asks_types(&self, main: &Oid, all: &[One]) -> Result<Ask, Fault> {
        let top = all.last().ok_or_else(|| Fault("nobody is left to check".into()))?;
        let at = &top.merged.place;
        let parts = self.parts_at(&at.commit)?.touched(&self.git.between(main, &at.commit).map_err(Fault)?);
        Ok(self.asks(&top.who.change, Check::Types(parts.into()), at))
    }

    /// The type check of all of them, as one box says it, and a secret scan of each beside it. None: nobody goes in on what
    /// must not leave this machine, and who holds it hears so from its own scan.
    fn first_look(&self, group: &Group, main: &Oid, all: &[One]) -> Result<Option<Proof>, Fault> {
        let mut asks = vec![self.asks_types(main, all)?];
        if !self.project.secrets.is_empty() {
            asks.extend(all.iter().map(|one| self.asks(&one.who.change, Check::Secrets, &one.merged.place)));
        }
        let unstood = { let book = self.book(); asks.iter().any(|a| book.stands(&a.check, &a.place).is_none()) };
        if unstood {
            group.hold(&|| self.at_once().unwrap_or(usize::MAX));
        }
        let room = group.2.borrow_mut().as_mut().and_then(Checking::room);
        let mut said = self.answers(&asks, all.len() == 1, room)?;
        let scans = said.split_off(1);
        let mut clean = true;
        for (one, _) in all.iter().zip(&scans).filter(|(_, scan)| scan.answer != Answer::Passed) {
            group.tell(one.seat, Told::Alone);
            clean = false;
        }
        Ok(said.pop().filter(|_| clean))
    }

    /// Those of them that the compiler speaks of: they touched a file that it names, or took a name away that it misses. Is
    /// that nobody, those that changed a line with such a name. Nobody, where they would be more than half with those that stand `aside` already: that finds nothing.
    fn named(&self, red: &Proof, all: &[One], aside: usize) -> BTreeSet<usize> {
        let Some(words) = self.others.run.words(red).map(|said| without_warnings(&said)) else { return BTreeSet::new() };
        let (touch, rest): (BTreeSet<usize>, BTreeSet<usize>) = (0..all.len()).partition(|&n| names_a_file_of(&words, &all[n].merged.paths));
        let few = |who: &BTreeSet<usize>| 2 * (aside + who.len()) <= aside + all.len();
        if !few(&touch) {
            return BTreeSet::new();
        }
        let said = quoted(&faults(&words));
        let lines: Vec<(usize, Option<String>)> = rest.into_iter().map(|n| (n, self.git.changed_lines(&all[n].merged.place))).collect();
        let took = lines.iter().map(|(n, l)| (*n, l.as_deref().map(taken_away)));
        let mut who: BTreeSet<usize> = likeliest(&said, took, BY_NAMES, false).into_iter().chain(touch.iter().copied()).collect();
        if who.is_empty() {
            who = likeliest(&said, lines.into_iter(), BY_NAMES, false).into_iter().collect();
        }
        if few(&who) { who } else { touch }
    }

    /// Each of those that stood aside, by itself on main as it is now, side by side as far as places are free. The first that
    /// builds goes in as soon as its own check says so, whoever is still checked. Those that pass beside it were not checked
    /// with it: they are checked together on main with it in. What is left waits again.
    fn each(&self, group: &Group, main: &mut Oid, aside: Waits) -> Result<Waits, Fault> {
        // One finds out by itself.
        if let [(seat, _)] = aside[..] {
            group.tell(seat, Told::Named);
        }
        if aside.len() < 2 {
            return Ok(Vec::new());
        }
        let at_once = || self.at_once().unwrap_or(usize::MAX);
        let (mut later, mut rest) = (Vec::new(), VecDeque::from(aside));
        while !rest.is_empty() {
            group.hold(&at_once);
            let places = self.line.more(at_once(), rest.len() - 1);
            let mut ones = Vec::new();
            while ones.len() <= places.len() {
                let Some((seat, mut who)) = rest.pop_front() else { break };
                match self.on(main, &who)? {
                    Some((merged, touched)) => {
                        who.merged = merged.clone();
                        ones.push(One { seat, who, merged, touched });
                    }
                    None => later.push((seat, who)),
                }
            }
            let builds = self.side_by_side(group, main, ones, places, &mut later)?;
            let (all, unfit) = self.stack(group,main, builds)?;
            later.extend(unfit);
            if !all.is_empty() {
                if self.halves(group, main, &all, None)?.is_none() {
                    all.iter().for_each(|one| group.tell(one.seat, Told::Alone));
                }
                self.follow_main(main)?;
                later.extend(all.into_iter().map(One::back));
            }
        }
        Ok(later)
    }

    /// Checks each of these on the same main and hears them as they answer. Those that passed after the first one was sent in.
    fn side_by_side(&self, group: &Group, main: &mut Oid, ones: Vec<One>, mut places: Vec<Checking>, later: &mut Waits) -> Result<Waits, Fault> {
        // Its secrets are looked at beside its types, so that it waits for no room once it has passed.
        let asks = |one: &One| -> Result<Vec<Ask>, Fault> {
            let scan = (!self.project.secrets.is_empty()).then(|| self.asks(&one.who.change, Check::Secrets, &one.merged.place));
            Ok([self.asks_types(main, std::slice::from_ref(one))?].into_iter().chain(scan).collect())
        };
        let asks = ones.iter().map(asks).collect::<Result<Vec<Vec<Ask>>, Fault>>()?;
        if ones.is_empty() {
            return Ok(Vec::new());
        }
        places.truncate(ones.len().saturating_sub(1));
        let mut first = group.2.borrow_mut().take();
        let mut ones: Vec<Option<One>> = ones.into_iter().map(Some).collect();
        let (mut builds, mut sent) = (Vec::new(), false);
        std::thread::scope(|s| -> Result<(), Fault> {
            let (tell, hear) = channel();
            for (n, ask) in asks.iter().enumerate() {
                let (tell, slot) = (tell.clone(), (n == 0).then(|| first.take()).flatten());
                let place = (n > 0).then(|| places.pop()).flatten();
                s.spawn(move || {
                    let said = self.answers(ask, true, None);
                    drop((slot, place));
                    let _ = tell.send((n, said));
                });
            }
            drop((tell, first, places));
            for (n, said) in hear {
                let Some(one) = ones[n].take() else { continue };
                let mut said = said?;
                let types = said.remove(0);
                let clean = said.iter().all(|scan| scan.answer == Answer::Passed);
                match types.answer {
                    Answer::Passed if !clean => group.tell(one.seat, Told::Alone),
                    Answer::Passed if sent => builds.push(one.back()),
                    Answer::Passed => {
                        // One that waits for its reader is not on main, so the next that passes goes in without it.
                        sent = one.who.reader.as_ref().and_then(|c| self.reader_until(c)).is_none();
                        if self.halves(group, main, std::slice::from_ref(&one), None)?.is_none() {
                            group.tell(one.seat, Told::Alone);
                        }
                        self.follow_main(main)?;
                        later.push(one.back());
                    }
                    Answer::Failed => group.tell(one.seat, Told::Doubted(Box::new(asks[n][0].clone()), types)),
                    Answer::NotAnswered(_) => group.tell(one.seat, Told::Alone),
                }
            }
            Ok(())
        })?;
        // In the order they came, whoever answered first.
        builds.sort_by_key(|(seat, _)| *seat);
        Ok(builds)
    }

    /// Main as it is by now, where those that passed are merged onto it. Else it is what they made it.
    fn follow_main(&self, main: &mut Oid) -> Result<(), Fault> {
        if self.joins_behind() {
            *main = self.git.head().map_err(Fault)?;
        }
        Ok(())
    }

    /// Checks all of them, unless it is known that they do not pass, and then the lower half and so on. Each part that passes
    /// goes in at once. So many of the first have passed and were sent to main. None: each that has heard nothing goes alone,
    /// else it waits again.
    fn halves(&self, group: &Group, main: &mut Oid, all: &[One], red: Option<Proof>) -> Result<Option<usize>, Fault> {
        // The first so many are in, and the first so many do not pass.
        let mut heard = red.as_ref().is_some_and(|p| !matches!(p.answer, Answer::NotAnswered(_)));
        let (mut good, mut bad) = (0, red.map(|p| (all.len(), p)));
        // Passed and not on main: those above them were checked on top of them.
        let mut gone = Vec::new();
        let mut moved = false;
        while good < all.len() && bad.as_ref().is_none_or(|(bad, _)| bad - good > 1) {
            let upto = bad.as_ref().map_or(all.len(), |(bad, _)| good + (bad - good) / 2);
            let top = &all[upto - 1].merged.place.commit;
            let types = if bad.is_none() {
                let Some(types) = self.first_look(group, main, all)? else { return Ok(Some(good)) };
                types
            } else {
                group.hold(&|| self.at_once().unwrap_or(usize::MAX));
                let ask = self.asks_types(main, &all[..upto])?;
                self.answers(std::slice::from_ref(&ask), all.len() == 1, None)?.remove(0)
            };
            let types = if types.answer == Answer::Failed {
                group.hold(&|| self.at_once().unwrap_or(usize::MAX));
                self.sure(&self.asks_types(main, &all[..upto])?, types)?
            } else {
                types
            };
            heard |= !matches!(types.answer, Answer::NotAnswered(_));
            if types.answer != Answer::Passed {
                bad = Some((upto, types));
                continue;
            }
            if self.joins_behind() {
                match self.join(group, &all[good..upto], &mut gone, &mut moved)? {
                    None => return Ok(None),
                    Some(false) => break,
                    Some(true) => good = upto,
                }
                continue;
            }
            for one in &all[good..upto] {
                held(&self.made).insert(one.merged.place.commit.clone(), self.made_of(one));
            }
            let sent = self.git.push_whole(main, top, upto - good);
            self.say_pushes();
            for one in &all[good..upto] {
                match &sent {
                    Sent::In => group.tell(one.seat, Told::In(one.merged.clone())),
                    // Main may hold it all the same, and its row is written with what we know of it.
                    Sent::Unknown(why) => group.tell(one.seat, Told::Unknown(why.clone())),
                    Sent::Again | Sent::Split | Sent::Refused(_) => drop(held(&self.made).remove(&one.merged.place.commit)),
                }
            }
            match sent {
                Sent::In => (good, *main) = (upto, top.clone()),
                // Main is as it was and does not take one of them. Each goes alone, and that one hears why.
                Sent::Split | Sent::Refused(_) => return Ok(None),
                Sent::Again | Sent::Unknown(_) => break,
            }
        }
        if let Some((bad, red)) = bad.filter(|(bad, _)| bad - good == 1) {
            let (alone, nobody) = (matches!(red.answer, Answer::NotAnswered(_)), !heard);
            if alone && nobody {
                return Ok(None);
            }
            // Main itself does not build: nobody of them is to blame, and those it concerns are asked alone from now on.
            if alone || good > 0 || all.len() == 1 || !self.main_is_red(&red)? {
                // What was checked under it is not all on main as it was checked, and a red that stood on that says nothing of this one.
                let under_on_main = !alone && gone.is_empty() && !moved && history::holds(&self.git, &self.git.head().map_err(Fault)?, &red.place.parent).map_err(Fault)?;
                group.tell(all[bad - 1].seat, if under_on_main { Told::Red(red) } else { Told::Alone });
            } else {
                all.iter().filter(|one| self.book().builds.red_in(&one.touched.parts)).for_each(|one| group.tell(one.seat, Told::Alone));
            }
        }
        Ok(Some(good))
    }

    fn made_of(&self, one: &One) -> Made {
        let mut waited = Vec::new();
        wait(&mut waited, WaitedOn::Types, self.now().saturating_sub(one.who.from_ms));
        let (chosen, none_owed) = one.who.chosen.clone();
        Made { touched: one.touched.clone(), chosen, none_owed, waited, reader_ms: 0, unread: false, could_not_tell: vec![], tip: None, looked_at: None }
    }

    /// Those of a group that have passed, onto main as it is now. Who stood on one that is not in hears nothing yet. None:
    /// main takes none of them like this, and each goes alone. False: nobody knows what main holds now, and the search ends.
    fn join(&self, group: &Group, some: &[One], gone: &mut Vec<Gone>, moved: &mut bool) -> Result<Option<bool>, Fault> {
        let Some(top) = some.last().map(|one| &one.merged.place.commit) else {
            return Ok(Some(true));
        };
        let due = |one: &One| one.who.reader.as_ref().and_then(|c| self.reader_until(c)).is_some();
        let (some, waiting) = some.split_at(some.iter().position(due).unwrap_or(some.len()));
        // They go on by themselves once all under them are in: till then they wait for the next check with the others.
        let go_on = || {
            for one in waiting {
                group.tell(one.seat, Told::Passed(Box::new((one.merged.clone(), self.made_of(one)))));
            }
        };
        if some.is_empty() {
            if gone.is_empty() {
                go_on();
            }
            return Ok(Some(true));
        }
        let _ = self.parts_at(&some[0].merged.place.parent);
        let passed: Vec<Passed> = some.iter().map(|one| Passed::new(self, &one.who.change, self.made_of(one), top.clone(), one.merged.place.clone())).collect();
        let all: Vec<(&Take, &Merged, &dyn Before)> = some.iter().zip(&passed).map(|(one, p)| (&one.who.take, &one.merged, p as &dyn Before)).collect();
        // Who waits behind a take-out or a road holds no place at the checks meanwhile: the one it waits for may need it.
        let stood = self.git.join_all(&all, gone, &|| drop(group.2.borrow_mut().take())).map_err(Fault);
        self.say_pushes();
        let stood = stood?;
        let Some(stood) = stood else { return Ok(None) };
        for (p, s) in passed.iter().zip(&stood) {
            if matches!(s, Stood::In(_) | Stood::Unknown(_)) {
                p.keep_made();
            }
        }
        let known = !stood.iter().any(|s| matches!(s, Stood::Unknown(_)));
        let under_in = stood.iter().all(|s| matches!(s, Stood::In(_)));
        for (one, stood) in some.iter().zip(stood) {
            if let Stood::In(merged) = &stood {
                *moved |= merged.place.commit != one.merged.place.commit;
            }
            let told = match stood {
                Stood::In(merged) => Told::In(merged),
                Stood::Clashes => Told::Alone,
                Stood::OnOne => continue,
                Stood::Unknown(why) => Told::Unknown(why),
            };
            group.tell(one.seat, told);
        }
        if under_in && gone.is_empty() {
            go_on();
        }
        Ok(Some(known))
    }

    /// One proof for each, in the order asked, and all of them are written down. One that stands is not asked again. A box
    /// that does not answer is asked once more: for a type check of many that is the lower half. A red is what one box says.
    /// The first time they are asked in the `room` that is there for them.
    fn answers(&self, asks: &[Ask], again: bool, mut room: Option<Box<dyn Room>>) -> Result<Vec<Proof>, Fault> {
        let none = |a: &Ask| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::NotAnswered("nobody answered".into()), inputs: None, runner: String::new(), job: String::new(), started_ms: 0, ended_ms: 0, core_ms: 0 , tests_ms: 0 };
        let mut said: Vec<Proof> = asks.iter().map(|a| self.book().stands(&a.check, &a.place).cloned().unwrap_or_else(|| none(a))).collect();
        for time in 0..2 {
            let (now, mut open): (Vec<Ask>, Vec<&mut Proof>) = asks
                .iter()
                .zip(&mut said)
                .filter(|(_, p)| matches!(p.answer, Answer::NotAnswered(_)) && (time == 0 || again || p.check == Check::Secrets))
                .map(|(a, p)| (a.clone(), p))
                .unzip();
            if now.is_empty() {
                break;
            }
            for proof in room.take().map_or_else(|| self.others.run.run(&now), |room| room.run(&now)) {
                let Some((ask, p)) = now.iter().zip(&mut open).find(|(a, _)| a.check == proof.check && a.place == proof.place) else { continue };
                self.append(Event::Answered(proof.clone()))?;
                self.note_put_back(ask, &proof)?;
                **p = proof;
            }
        }
        Ok(said)
    }
}

impl Way<'_> {
    /// Its pass, checked with those that wait too. Alone, as before: a danger, one whose author asked for a reading first, what is no
    /// one's part, and where main is red.
    pub(super) fn pass_together(&self, merged: &Merged) -> Result<Pass, Fault> {
        let door = self.door;
        self.back(&merged.place, Some(&merged.paths));
        // One with a judge of its own, or a put-back (guarded under the line lock against a newer ask), is checked alone.
        if !door.project.judge.is_empty() || held(&self.place).is_some() || std::mem::take(&mut held(&self.at).alone) || self.owes_proof() || self.reenter.is_some() {
            return Ok(self.pass_alone(merged));
        }
        let (touched, _) = self.touched(merged)?;
        let sticky = match self.change {
            Some(c) => door.sticky_read_first(c)?,
            None => Vec::new(),
        };
        let read_first = self.is_read_first(&touched, &sticky);
        let plain = touched.dangers.is_empty() && !read_first && merged.stale.is_empty() && super::parts::built(&touched.parts) && !door.project.types.is_empty() && door.project.publish_after != PublishAfter::ChosenTests;
        let reader = self.change.filter(|c| door.reader_until(c).is_some()).cloned();
        // One that a no was said of is checked alone, where it is heard.
        let no = match self.change {
            Some(c) => !door.noes(&c.tip, &c.author, &c.author_family, read_first, &sticky)?.is_empty(),
            None => false,
        };
        let Some((change, at_once)) = self
            .change
            .zip(door.at_once())
            .filter(|_| door.limits.together > 1 && plain && !no && (reader.is_none() || door.joins_behind()) && !door.book().builds.red_in(&touched.parts))
        else {
            return Ok(self.pass_alone(merged));
        };
        if let Some((old, _)) = held(&self.at).passed.take() {
            held(&door.made).remove(&old.place.commit);
        }
        held(&door.ready).remove(&change.id);
        if !door.project.secrets.is_empty() && (door.line.busy(at_once) || door.others.run.full()) {
            let ask = door.asks(&change.id, Check::Secrets, &merged.place);
            let said = door.answers(&[ask], true, None)?.remove(0);
            match said.answer {
                Answer::Passed => {}
                Answer::Failed => {
                    held(&self.at).refused = Some(Refusal::Red(Box::new(said)));
                    return Ok(Pass::Red(String::new()));
                }
                Answer::NotAnswered(why) => return Err(Fault(format!("no answer for [Secrets]: {why}"))),
            }
        }
        let from_ms = door.now();
        let mine = Member { change: change.id.clone(), take: self.take.clone(), merged: merged.clone(), chosen: door.choose(&merged.place, &touched), from_ms, reader };
        door.stands(&change.id, Step::Turn);
        let me = door.line.comes(Rank::Plain, change.asked_at_ms, Some(mine));
        let told = loop {
            match door.line.turn(me, &|| door.at_once().unwrap_or(usize::MAX), door.limits.together, !door.joins_behind(), &|| door.git.chained(), &|| door.stand(&merged.place.parent)) {
                Turn::Told(told) => break told,
                Turn::Alone(mut place) => {
                    wait(&mut held(&self.at).waited, WaitedOn::Types, door.now().saturating_sub(from_ms));
                    // Main has moved while it waited: it is merged anew, and keeps its place at the checks. The room does not
                    // wait for that.
                    let moved = *held(&door.main) != merged.place.parent;
                    if moved {
                        drop(place.room());
                    }
                    *held(&self.place) = Some(place);
                    if moved {
                        return Ok(Pass::Again);
                    }
                    return Ok(self.pass_alone(merged));
                }
                Turn::Together(group, Work { who, aside, found, .. }) => {
                    for (_, m) in &who {
                        door.stands(&m.change, Step::Check("type check, one for it and others that waited with it", m.merged.place.commit.clone()));
                    }
                    // A fault can be of any of them: each finds its own by itself, this one too.
                    let _ = if aside { door.one_by_one(&group, who) } else { door.many(&group, who, found.made) }; // fail-open-allow: nobody goes in by it
                    drop(group);
                }
            }
        };
        // Main has moved by the others, and what it finds out by itself is of main as it is.
        let alone = || {
            held(&self.at).alone = true;
            Pass::Again
        };
        Ok(match told {
            Told::In(merged) => {
                door.stands(&change.id, Step::Passed);
                Pass::In(Box::new(merged))
            }
            Told::Red(red) => {
                held(&self.at).refused = Some(Refusal::Red(Box::new(red)));
                Pass::Red(String::new())
            }
            Told::Again => Pass::Again,
            Told::Passed(passed) => {
                let (merged, made) = *passed;
                door.stands(&change.id, Step::Passed);
                held(&door.ready).insert(change.id.clone(), door.now());
                held(&door.made).insert(merged.place.commit.clone(), made.clone());
                let mut at = held(&self.at);
                (at.waited, at.at_ms, at.on_good) = (made.waited.clone(), door.now(), false);
                at.passed = Some((merged.clone(), made));
                Pass::On(Box::new(merged))
            }
            Told::Alone | Told::Leads(_) => alone(),
            // It is merged anew, and keeps its place at the checks.
            Told::Named => {
                *held(&self.place) = Some(door.line.wait(&|| door.at_once().unwrap_or(usize::MAX), Rank::Named, change.asked_at_ms));
                Pass::Again
            }
            Told::Doubted(ask, red) => {
                let _place = door.line.wait(&|| door.at_once().unwrap_or(usize::MAX), Rank::Named, change.asked_at_ms);
                door.stands(&change.id, Step::Check("type check on another box", ask.place.commit.clone()));
                let said = door.sure(&ask, red)?;
                if said.answer != Answer::Failed {
                    return Ok(alone());
                }
                held(&self.at).refused = Some(Refusal::Red(Box::new(said)));
                Pass::Red(String::new())
            }
            Told::Unknown(why) => Pass::Unknown(why),
        })
    }
}
