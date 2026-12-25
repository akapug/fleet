//! Changes that are ready stand in a line, each a commit of its own on the one before it, and one push makes all of them
//! main. Whoever stands there while nobody pushes does it, for everybody. A push takes longer than a merge, so those that
//! come meanwhile stand on what is on its way and go with the next one.

use super::{held, Called, Merger, Said};
use crate::kinds::Oid;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sent {
    In,
    /// Main is another one: nothing of it is there, and each merges again.
    Again,
    /// Main is as it was and did not take all of these at once. Each merges again and they go in smaller loads, so that the
    /// one it does not take is found and the others go.
    Split,
    /// The guard refuses the one change of this load: the answer is its author's.
    Refused(String),
    Unknown(String),
}

/// Those that one push takes, by the number each has on its way, and what became of it.
#[derive(Default)]
pub(super) struct Load {
    who: Mutex<Vec<u64>>,
    pub sent: OnceLock<Sent>,
}

#[derive(Default)]
pub(super) struct Line {
    /// Main as we saw it last or made it. None: it is to be asked.
    main: Option<Oid>,
    /// The last commit of the line and the push it goes with. None: nobody has stood here since main was seen.
    last: Option<(Oid, Arc<Load>)>,
    /// The next push.
    next: Arc<Load>,
    pushing: bool,
    /// So many go with one push after main refused more. None: as many as stand there.
    most: Option<usize>,
}

impl Line {
    /// The next push takes so many commits of this one, not one: main that does not take them has not said which.
    pub(super) fn holds(&self, me: &Coming, commits: usize) {
        held(&self.next.who).extend(std::iter::repeat_n(me.1, commits.saturating_sub(1)));
    }

    pub(super) fn full(&self) -> bool {
        self.most.is_some_and(|most| held(&self.next.who).len() >= most)
    }
}

#[derive(Default)]
pub(super) struct Lines {
    line: Mutex<Line>,
    /// Who has passed and does not stand there yet. A push waits for those that were on their way when it was due.
    coming: Mutex<BTreeSet<u64>>,
    moved: Condvar,
    gate: Mutex<Gate>,
    opens: Condvar,
}

/// Where the door checks the joins: while many are checked together on main as it is, nobody else moves main but a take-out.
#[derive(Default)]
struct Gate {
    shut: bool,
    /// So many have passed and are on their way to main, and so many of those are done with it.
    on_the_way: usize,
    done: u64,
}

/// One that has passed and is on its way to main, until this is dropped.
pub struct Passing<'a>(&'a Lines);

impl Drop for Passing<'_> {
    fn drop(&mut self) {
        let mut gate = held(&self.0.gate);
        gate.on_the_way -= 1;
        gate.done += 1;
        drop(gate);
        self.0.opens.notify_all();
    }
}

/// Main stands still for those that are checked together, until this is dropped.
pub(crate) struct Still<'a>(&'a Lines);

impl Drop for Still<'_> {
    fn drop(&mut self) {
        held(&self.0.gate).shut = false;
        self.0.opens.notify_all();
    }
}

/// One change on its way from its check to the line.
pub(super) struct Coming<'a>(&'a Merger, u64);

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        if held(&self.0.lines.coming).remove(&self.1) {
            // Under the line's lock, so that nobody looks before this and falls asleep after it.
            let _line = held(&self.0.lines.line);
            self.0.lines.moved.notify_all();
        }
    }
}

impl Coming<'_> {
    fn stands(&self) {
        held(&self.0.lines.coming).remove(&self.1);
        self.0.lines.moved.notify_all();
    }
}

impl Merger {
    /// Waits until nobody is checked together any more.
    pub(super) fn on_the_way(&self) -> Passing<'_> {
        let mut gate = self.lines.opens.wait_while(held(&self.lines.gate), |g| g.shut).unwrap_or_else(PoisonError::into_inner);
        gate.on_the_way += 1;
        Passing(&self.lines)
    }

    /// The same for one whose check has just passed, before its place at the checks is free: the next that gets that place may
    /// begin with many, and would keep it out for all of their check. None: there are some already.
    pub(crate) fn has_passed(&self) -> Option<Passing<'_>> {
        let mut gate = held(&self.lines.gate);
        gate.on_the_way += usize::from(!gate.shut);
        (!gate.shut).then(|| Passing(&self.lines))
    }

    /// Waits until as many are in as are on their way now, and holds nobody up: whoever comes meanwhile goes on.
    pub(crate) fn settle(&self) {
        let gate = held(&self.lines.gate);
        let until = gate.done + gate.on_the_way as u64;
        drop(self.lines.opens.wait_while(gate, |g| g.done < until && g.on_the_way > 0).unwrap_or_else(PoisonError::into_inner));
    }

    /// Waits for those that are on their way, and lets nobody else go. One at a time asks for it.
    pub(crate) fn still(&self) -> Still<'_> {
        let mut gate = held(&self.lines.gate);
        gate.shut = true;
        let still = Still(&self.lines);
        drop(self.lines.opens.wait_while(gate, |g| g.on_the_way > 0).unwrap_or_else(PoisonError::into_inner));
        still
    }

    /// One push of exactly this commit onto exactly that main, or nothing. A take-out that stands in the line goes first.
    pub(crate) fn push_whole(&self, main: &Oid, tip: &Oid) -> Sent {
        let mut line = self.lines.moved.wait_while(held(&self.lines.line), |l| l.pushing).unwrap_or_else(PoisonError::into_inner);
        if line.last.as_ref().is_some_and(|(_, load)| load.sent.get().is_none()) {
            return Sent::Again;
        }
        line.pushing = true;
        drop(line);
        let sent = self.swap(main, tip).map_or_else(Sent::Unknown, |(sent, _)| sent);
        let mut line = held(&self.lines.line);
        line.pushing = false;
        // Whoever came to stand there meanwhile stands on what main was.
        self.once_more(&mut line, Sent::Again);
        line.main = (sent == Sent::In).then(|| tip.clone());
        drop(line);
        self.lines.moved.notify_all();
        sent
    }

    /// Another hand makes one change main, and nobody pushes meanwhile. The line ends at main itself. Whoever comes to stand
    /// there during the call stands on what main was, and merges again.
    pub(super) fn called<'a>(&'a self, mut line: MutexGuard<'a, Line>, call: impl FnOnce() -> Said<Called>) -> (MutexGuard<'a, Line>, Said<Called>) {
        if line.pushing {
            line = self.lines.moved.wait_while(line, |l| l.pushing).unwrap_or_else(PoisonError::into_inner);
            return (line, Ok(Called::Again));
        }
        line.pushing = true;
        drop(line);
        let said = call();
        let mut line = held(&self.lines.line);
        line.pushing = false;
        self.once_more(&mut line, Sent::Again);
        if let Ok(Called::In(merged)) = &said {
            line.main = Some(merged.place.commit.clone());
        }
        self.lines.moved.notify_all();
        (line, said)
    }

    /// Those that came during a push stand on commits that are not main. All of them go together once more.
    fn once_more(&self, line: &mut Line, sent: Sent) {
        let after = std::mem::take(&mut line.next);
        held(&self.lines.coming).extend(held(&after.who).iter());
        (line.main, line.last) = (None, None);
        let _ = after.sent.set(sent);
    }

    pub(super) fn comes(&self) -> (Coming<'_>, MutexGuard<'_, Line>) {
        let id = self.temp.fetch_add(1, Ordering::Relaxed);
        held(&self.lines.coming).insert(id);
        (Coming(self, id), held(&self.lines.line))
    }

    /// What the next commit stands on, and the push that has to go through before that is main. `mine` is where the change
    /// was merged last: when nobody stands in the line and that is not main as we know it, main itself is asked.
    pub(super) fn end_of(&self, line: &mut Line, mine: &Oid) -> Said<(Oid, Option<Arc<Load>>)> {
        if let Some((commit, load)) = &line.last {
            if load.sent.get() != Some(&Sent::In) {
                return Ok((commit.clone(), Some(load.clone())));
            }
        }
        line.last = None;
        if line.main.as_ref() != Some(mine) {
            line.main = None;
            line.main = Some(self.head()?);
        }
        Ok((line.main.clone().ok_or("main was not read")?, None))
    }

    /// Puts a commit made on `end_of` at the end and answers when it is main, or is not.
    pub(super) fn stand<'a>(&'a self, mut line: MutexGuard<'a, Line>, me: &Coming, commit: &Oid) -> (MutexGuard<'a, Line>, Sent) {
        let load = line.next.clone();
        held(&load.who).push(me.1);
        line.last = Some((commit.clone(), load.clone()));
        self.settled(line, me, &load)
    }

    /// Waits until that push has ended, and pushes when nobody does.
    pub(super) fn settled<'a>(&'a self, mut line: MutexGuard<'a, Line>, me: &Coming, load: &Load) -> (MutexGuard<'a, Line>, Sent) {
        me.stands();
        let mut due = None;
        loop {
            if let Some(sent) = load.sent.get() {
                let sent = sent.clone();
                return (line, sent);
            }
            let late = |due: &mut Option<u64>| {
                let due = *due.get_or_insert_with(|| self.temp.load(Ordering::Relaxed));
                held(&self.lines.coming).first().is_some_and(|id| *id < due)
            };
            if line.pushing || late(&mut due) {
                if line.pushing {
                    due = None;
                }
                line = self.lines.moved.wait(line).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let (Some(old), Some((new, _))) = (line.main.clone(), line.last.clone()) else {
                // Cannot be: a load that is not sent yet has a last commit. Nobody waits for it for ever.
                let _ = load.sent.set(Sent::Again);
                continue;
            };
            line.pushing = true;
            let going = std::mem::take(&mut line.next);
            drop(line);
            let many = held(&going.who).len();
            let sent = match self.swap(&old, &new) {
                // Main is as it was and answers. When the guard says no to it again, it is the change.
                Ok((Sent::Split, why)) if many < 2 => match self.hook_says(&old, &new, &self.repo.store) {
                    Ok(Some(words)) => Sent::Refused(words),
                    _ => Sent::Unknown(why),
                },
                Ok((sent, _)) => sent,
                Err(why) => Sent::Unknown(why),
            };
            line = held(&self.lines.line);
            line.pushing = false;
            match sent {
                Sent::In => line.most = line.most.map(|most| most.saturating_mul(2)),
                Sent::Split => line.most = Some(many / 2),
                _ => {}
            }
            if sent == Sent::In {
                line.main = Some(new);
            } else {
                if !matches!(sent, Sent::Unknown(_) | Sent::Refused(_)) {
                    held(&self.lines.coming).extend(held(&going.who).iter());
                }
                self.once_more(&mut line, if sent == Sent::Again { Sent::Again } else { Sent::Split });
            }
            let _ = going.sent.set(sent);
            self.lines.moved.notify_all();
        }
    }
}
