//! Changes that are ready stand in a line, each a commit of its own on the one before it, and one push makes all of them
//! main. Whoever stands there while nobody pushes does it, for everybody. A push takes longer than a merge, so those that
//! come meanwhile stand on what is on its way and go with the next one.

use super::{held, only_blind, Called, Merger, Said, AUTHORS};
use crate::kinds::Oid;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

const SOON: Duration = Duration::from_millis(100);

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

/// One push: when it began and ended, how many changes it took, and whether main has them.
pub(crate) struct Push {
    pub began: Instant,
    pub ended: Instant,
    pub changes: usize,
    pub landed: Option<bool>,
}

impl Push {
    fn record(began: Instant, changes: usize, end: &Said<(Sent, String, Option<Oid>)>) -> Self {
        // A lost push reply followed by a failed head or ancestry read proves neither outcome.
        let landed = match end {
            Ok((Sent::In, ..)) => Some(true),
            Ok((Sent::Again | Sent::Split | Sent::Refused(_), ..)) => Some(false),
            Ok((Sent::Unknown(_), ..)) | Err(_) => None,
        };
        Self { began, ended: Instant::now(), changes, landed }
    }
}

#[test]
fn push_log_distinguishes_a_lost_answer_from_a_rejection() {
    let line = |end| {
        let p = Push::record(Instant::now(), 2, &end);
        crate::words::say_pushed(10, 20, p.changes, p.landed)
    };
    let sent = |s| Ok((s, String::new(), None));
    let base = "push: began 10, ended 20, changes 2";
    assert_eq!(line(sent(Sent::In)), base);
    for no in [Sent::Split, Sent::Again, Sent::Refused("guard".into())] {
        assert_eq!(line(sent(no)), format!("{base}, main did not take it"));
    }
    for unknown in [Err("push answer lost; main did not read".into()), sent(Sent::Unknown("no answer".into()))] {
        assert_eq!(line(unknown), format!("{base}, whether main took it is UNKNOWN"));
    }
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
    pub(super) main: Option<Oid>,
    /// Sequence of the newest `head()` or push observation stored in `main`, preventing older polls from clobbering newer ones.
    main_seq: u64,
    /// The last commit of the line and the push it goes with. None: nobody has stood here since main was seen.
    pub(super) last: Option<(Oid, Arc<Load>)>,
    /// The next push.
    next: Arc<Load>,
    pushing: bool,
    /// So many go with one push after main refused more. None: as many as stand there.
    most: Option<usize>,
}

impl Line {
    fn set_main(&mut self, main: Option<Oid>, seq: u64) {
        self.main = main;
        self.main_seq = seq;
    }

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
    pub(super) line: Mutex<Line>,
    /// Monotonic sequence for ordering `head()` polls and push completions against `Line::main`.
    head_seq: AtomicU64,
    /// The newest look at main that the line has not taken over yet. Nobody takes another lock with this one in hand.
    seen: Mutex<Option<(u64, Oid)>>,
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

    /// [Merger::swap], noted for the log.
    fn push(&self, main: &Oid, tip: &Oid, changes: usize) -> Said<(Sent, String, Option<Oid>)> {
        let began = Instant::now();
        let end = match self.kept() {
            Ok(None) => self.swap(main, tip),
            Ok(Some(words)) => Ok((Sent::Refused(words), String::new(), None)),
            Err(why) => Err(why),
        };
        held(&self.pushes).push(Push::record(began, changes, &end));
        end
    }

    pub(crate) fn take_pushes(&self) -> Vec<Push> {
        std::mem::take(&mut held(&self.pushes))
    }

    /// One push of exactly this commit onto exactly that main, or nothing. A take-out that stands in the line goes first.
    pub(crate) fn push_whole(&self, main: &Oid, tip: &Oid, changes: usize) -> Sent {
        let mut line = self.lines.moved.wait_while(held(&self.lines.line), |l| l.pushing).unwrap_or_else(PoisonError::into_inner);
        if line.last.as_ref().is_some_and(|(_, load)| load.sent.get().is_none()) {
            return Sent::Again;
        }
        line.pushing = true;
        drop(line);
        let (sent, observed) = match self.push(main, tip, changes) {
            Ok((sent, _, observed)) => (sent, observed),
            Err(why) => (Sent::Unknown(why), None),
        };
        let mut line = held(&self.lines.line);
        line.pushing = false;
        // Whoever came to stand there meanwhile stands on what main was.
        self.once_more(&mut line, Sent::Again);
        let seq = self.next_head_seq();
        match sent {
            Sent::In => line.set_main(Some(observed.unwrap_or_else(|| tip.clone())), seq),
            Sent::Again | Sent::Split => line.set_main(observed, seq),
            _ => {}
        }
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
            let seq = self.next_head_seq();
            line.set_main(Some(merged.place.commit.clone()), seq);
        }
        self.lines.moved.notify_all();
        (line, said)
    }

    /// Those that came during a push stand on commits that are not main. All of them go together once more.
    fn once_more(&self, line: &mut Line, sent: Sent) {
        let after = std::mem::take(&mut line.next);
        held(&self.lines.coming).extend(held(&after.who).iter());
        let seq = self.next_head_seq();
        line.set_main(None, seq);
        line.last = None;
        let _ = after.sent.set(sent);
    }

    pub(super) fn next_head_seq(&self) -> u64 {
        self.lines.head_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Records a remote head read before `seq` when the push line is idle and no newer observation has landed.
    pub(super) fn observe_main(&self, seq: u64, head: &Oid) {
        {
            let mut seen = held(&self.lines.seen);
            if seen.as_ref().is_none_or(|(newest, _)| *newest < seq) {
                *seen = Some((seq, head.clone()));
            }
        }
        // Whoever asks for main can hold the line itself, as a project's judge does that is asked while a change is merged onto
        // its end: it would wait for itself for ever. Then the next one that stands there takes it over, in `end_of`.
        match self.lines.line.try_lock() {
            Ok(mut line) => self.take_seen(&mut line),
            Err(TryLockError::Poisoned(line)) => self.take_seen(&mut line.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
    }

    /// The newest look at main counts from here on, where nothing is on its way there and nothing newer is known.
    fn take_seen(&self, line: &mut Line) {
        let idle = !line.pushing && line.last.as_ref().is_none_or(|(_, l)| l.sent.get() == Some(&Sent::In));
        if !idle {
            return;
        }
        let seen = held(&self.lines.seen).take();
        if let Some((seq, head)) = seen.filter(|(seq, _)| *seq >= line.main_seq) {
            line.last = None;
            line.set_main(Some(head), seq);
        }
    }

    pub(super) fn comes(&self) -> (Coming<'_>, MutexGuard<'_, Line>) {
        let id = self.temp.fetch_add(1, Ordering::Relaxed);
        held(&self.lines.coming).insert(id);
        (Coming(self, id), held(&self.lines.line))
    }

    /// The same for one with a turn, which it had since then: a push that was due after that waits for it.
    pub(super) fn comes_by(&self, turn: Option<u64>) -> (Coming<'_>, MutexGuard<'_, Line>) {
        let Some(id) = turn else { return self.comes() };
        let number = id.checked_sub(AUTHORS).unwrap_or(id);
        held(&self.lines.coming).insert(number);
        held(&self.turns).all.iter_mut().filter(|t| t.id == id).for_each(|t| t.ready = false);
        (Coming(self, number), held(&self.lines.line))
    }

    /// What can keep a push waiting has changed.
    pub(super) fn wake(&self) {
        let _line = held(&self.lines.line);
        self.lines.moved.notify_all();
    }

    /// Waits until what stands in the line now is on main, or is not.
    pub(super) fn line_sent(&self) -> Said<()> {
        let (me, line) = self.comes();
        let (line, _, on_its_way) = self.end_of(line, &me)?;
        if let Some(load) = on_its_way {
            drop(self.settled(line, &me, &load));
        }
        Ok(())
    }

    /// What the next commit stands on, and the push that has to go through before that is main. When nobody stands in the
    /// line, a known `line.main` (maintained by `head()`, `swap()`, `called()`, and `push_whole()`) is reused without polling
    /// the remote; only when `line.main` is unset is `self.head()` queried, with `self.lines.line` and `coming` released so
    /// remote I/O never stalls other pushers.
    pub(super) fn end_of<'a>(&'a self, mut line: MutexGuard<'a, Line>, me: &Coming) -> Said<(MutexGuard<'a, Line>, Oid, Option<Arc<Load>>)> {
        loop {
            if let Some((commit, load)) = &line.last {
                if load.sent.get() != Some(&Sent::In) {
                    let out = (commit.clone(), Some(load.clone()));
                    return Ok((line, out.0, out.1));
                }
            }
            line.last = None;
            self.take_seen(&mut line);
            if let Some(main) = line.main.clone() {
                return Ok((line, main, None));
            }
            let seq_before = line.main_seq;
            let was_coming = held(&self.lines.coming).remove(&me.1);
            if was_coming {
                self.lines.moved.notify_all();
            }
            drop(line);
            let head = self.head()?;
            if was_coming {
                held(&self.lines.coming).insert(me.1);
            }
            line = held(&self.lines.line);
            if line.last.as_ref().is_some_and(|(_, l)| l.sent.get() != Some(&Sent::In)) {
                continue;
            }
            self.take_seen(&mut line);
            if let Some(main) = line.main.clone() {
                return Ok((line, main, None));
            }
            if line.main_seq == seq_before {
                let seq = self.next_head_seq();
                line.set_main(Some(head.clone()), seq);
                return Ok((line, head, None));
            }
        }
    }

    /// Main as it is known, or what is on its way there.
    pub(super) fn line_end(&self) -> Said<Oid> {
        let (me, line) = self.comes();
        let (line, end, _) = self.end_of(line, &me)?;
        drop(line);
        Ok(end)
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
            if line.pushing {
                due = None;
                line = self.lines.moved.wait(line).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let until = *due.get_or_insert_with(|| self.temp.load(Ordering::Relaxed));
            // Asked before who is coming: it counts there before it stops being the next.
            let next_comes = !line.full() && !held(&self.lines.gate).shut && self.next_comes(until);
            if held(&self.lines.coming).first().is_some_and(|id| *id < until) {
                line = self.lines.moved.wait(line).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            // One that waited for these alone goes with them. A take-out, the road or those that are checked together can come
            // in its way, and none of them wakes the line: so it is asked again soon.
            if next_comes {
                line = self.lines.moved.wait_timeout(line, SOON).unwrap_or_else(PoisonError::into_inner).0;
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
            let (sent, observed) = match self.push(&old, &new, many) {
                // Main is as it was and answers. When the guard says no to it again, it is the change.
                Ok((Sent::Split, why, _)) if many < 2 => (
                    match self.hook_says(&old, &new, &self.repo.store) {
                        Ok(Some(words)) if !only_blind(&words) => Sent::Refused(words),
                        // It judged nothing, so this is no word on the change.
                        Ok(Some(words)) => Sent::Unknown(words),
                        _ => Sent::Unknown(why),
                    },
                    None,
                ),
                Ok((sent, _, observed)) => (sent, observed),
                Err(why) => (Sent::Unknown(why), None),
            };
            line = held(&self.lines.line);
            line.pushing = false;
            match sent {
                Sent::In => line.most = line.most.map(|most| most.saturating_mul(2)),
                Sent::Split => line.most = Some(many / 2),
                _ => {}
            }
            if sent == Sent::In {
                // Main holds more than was pushed: whoever stands in the line stands on what main is not.
                if observed.as_ref().is_some_and(|main| *main != new) {
                    self.once_more(&mut line, Sent::Again);
                }
                let seq = self.next_head_seq();
                line.set_main(Some(observed.unwrap_or(new)), seq);
            } else {
                if !matches!(sent, Sent::Unknown(_) | Sent::Refused(_)) {
                    held(&self.lines.coming).extend(held(&going.who).iter());
                }
                self.once_more(&mut line, if sent == Sent::Again { Sent::Again } else { Sent::Split });
                if matches!(sent, Sent::Again | Sent::Split) {
                    let seq = self.next_head_seq();
                    line.set_main(observed, seq);
                }
            }
            let _ = going.sent.set(sent);
            self.lines.moved.notify_all();
        }
    }
}
