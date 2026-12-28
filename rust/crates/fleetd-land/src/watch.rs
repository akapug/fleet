//! Which part has gone silent. Read from the log alone: a part that stopped can not say so itself, and every landing system
//! before this one died of a part that had stopped without a word.
//!
//! A part is judged by the work it shows, never by a round that ended: one listing and one round can last longer than any
//! limit that is of use here, so whoever is at a long step says so meanwhile ([Busy]).

use crate::behind::{NO_ANSWER_FROM, NO_ROUND, OWN, PART, SILENT, WAIT};
use crate::clocks::Clocks;
use crate::desk::branch_of;
use crate::kinds::{Answer, Change, ChangeId, Check, Oid, Refusal, TestId};
use crate::log::{Ended, Entry, Event, Line as Row, Log};
use crate::readers::{counts, enough, Reader};
use crate::seams::Time;
use crate::take_out::has_said_all;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// So long a part may owe something before it is named.
/// Named within ten minutes of its stop: this, a look a minute, and what it still had to do.
pub const SILENT_MS: u64 = 480_000;

/// So long one git may take to answer what is on main.
const GIT_LIMIT: Duration = Duration::from_secs(60);

/// So many changes in a row without one chosen test are no accident.
const NONE_CHOSEN: usize = 8;

/// The word of a part that lives and has done nothing yet.
pub const BEGINS: &str = "begins";
/// A change that passed and that main did not take, and why.
pub const NOT_IN: &str = "passed and not on main";
/// Main as it is now could not be asked for, and why.
pub const NOT_READ: &str = "main is not read";
/// The hunts, by their beats.
pub const TAKE_OUT: &str = "take_out";
/// The check behind main and the look at what came past the door: parts of an engine whose project has them.
pub const LINTS: &str = "lints";
pub const SCANS: &str = "scans";
/// The word of a part that this engine does not run: it owes no beat.
pub const OFF: &str = "off";
const STILL: &str = "still ";
/// The word of a hunt's beat while a job answers it: a build can take longer than a part may be silent.
pub const AWAITED: &str = "answers are awaited";
/// How long the one who speaks for a long step sleeps between two looks at the clock.
const NAP: Duration = Duration::from_millis(5);

/// A part at a long step.
pub struct Busy<'a> {
    pub part: &'a str,
    pub round: u64,
    pub log: &'a dyn Log,
    pub time: &'a dyn Time,
    pub beat_ms: u64,
    /// After this long it says nothing more: a step that never ends is a stop.
    pub longest_ms: u64,
}

impl Busy<'_> {
    /// Does the work and says meanwhile that the part is still at it, and how far.
    pub fn at<R>(&self, step: impl Fn() -> String + Sync, work: impl FnOnce() -> R) -> R {
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let from = self.time.now_ms();
                let mut last = from;
                while !over.load(Ordering::SeqCst) {
                    std::thread::sleep(NAP);
                    let now = self.time.now_ms();
                    let age = now.saturating_sub(from);
                    if now.saturating_sub(last) >= self.beat_ms && age <= self.longest_ms {
                        last = now;
                        // fail-open-allow: a beat that can not be written is a missing beat, which is what it has to show
                        let _ = self.log.append(now, Event::Beat { part: self.part.into(), round: self.round, did: format!("{STILL}{}, {} s", step(), age / 1000), ended: None });
                    }
                }
            });
            let _done = Done(&over);
            work()
        })
    }
}

/// The word of a part that has gone round, to the end.
pub(crate) fn went_round(did: &str) -> bool {
    !did.starts_with(STILL) && !did.starts_with(NO_ROUND) && !did.starts_with(BEGINS) && !did.starts_with(WAIT)
}

/// The last work that a part has shown.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Work {
    last_ms: u64,
    /// Its last try came to nothing. Until it does something, that it is at it again counts for nothing.
    failed: bool,
}

impl Work {
    fn done(&mut self, at_ms: u64) {
        *self = Self { last_ms: at_ms, failed: false };
    }
    fn says(&mut self, at_ms: u64, did: &str) {
        if [NO_ROUND, SILENT].iter().any(|no| did.starts_with(no)) {
            self.failed = true;
        } else if (did.starts_with(STILL) || did.starts_with(WAIT)) && !self.failed {
            self.last_ms = at_ms;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Silent {
    /// "enter", "choose", "behind" or "take out".
    pub part: &'static str,
    /// Since when it owes something.
    pub since_ms: u64,
    pub why: String,
}

/// Incremental state for [`unanswered`]: folds [`Entry`] rows one by one without retaining the log.
#[derive(Debug, Default)]
pub(crate) struct UnansweredState {
    last: Option<(u64, Ended, String)>,
    zero_since_ms: Option<u64>,
}

impl UnansweredState {
    pub(crate) fn take(&mut self, e: &Entry) {
        if let Event::Beat { ended: Some(ended), did, .. } = &e.event {
            if ended.answered == 0 {
                if self.zero_since_ms.is_none() {
                    self.zero_since_ms = Some(e.at_ms);
                }
            } else {
                self.zero_since_ms = None;
            }
            self.last = Some((e.at_ms, *ended, did.clone()));
        }
    }

    pub(crate) fn say(&self, now_ms: u64) -> Option<String> {
        let (at_ms, Ended { asked, answered }, did) = self.last.as_ref()?;
        let ago = |ms: u64| now_ms.saturating_sub(ms) / 60_000;
        if *answered == 0 {
            let since_ms = self.zero_since_ms.unwrap_or(*at_ms);
            return Some(format!("RED: asked {asked}, answered 0 by the round that ended {} min ago, and so since {} min: nothing is proven by it: {did}", ago(*at_ms), ago(since_ms)));
        }
        let named = did.split_once(NO_ANSWER_FROM).map(|(_, first)| format!(": no answer from {first}")).unwrap_or_default();
        (*answered < *asked).then(|| format!("asked {asked}, answered {answered} by the round that ended {} min ago: the others prove nothing and are asked again{named}", ago(*at_ms)))
    }
}

/// What the last round of the tests behind left without an answer, in words. None: it answered all it asked, or none has ended
/// yet; one that still runs is not told, for it may answer still.
pub fn unanswered(rows: &[Entry], now_ms: u64) -> Option<String> {
    let mut state = UnansweredState::default();
    for e in rows {
        state.take(e);
    }
    state.say(now_ms)
}

/// Incremental state for [`left`]: tracks only open refused branches and reads on their tips
/// without retaining every historical change row in memory.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct LeftState {
    last: HashMap<String, (Change, Option<(u64, Refusal)>)>,
    reads: HashMap<Oid, Vec<Reader>>,
    /// Branches whose landing was taken out of main and has not landed again since.
    /// A `NOTHING` refusal on such a branch still rings because its author believes it is in.
    taken_out: HashSet<String>,
}

fn is_nothing(why: &Refusal) -> bool {
    matches!(why, Refusal::NotAllowed(s) if s == crate::words::NOTHING)
}

impl LeftState {
    pub(crate) fn take(&mut self, e: &Entry) {
        match &e.event {
            Event::Asked(c) => drop(self.last.insert(branch_of(&c.id).to_owned(), (c.clone(), None))),
            Event::Refused { change, why, .. } => {
                let branch = branch_of(change);
                if let Some((c, no)) = self.last.get_mut(branch) {
                    if is_nothing(why) && !self.taken_out.contains(branch) {
                        *no = None;
                    } else {
                        *no = (c.id == *change).then_some((e.at_ms, why.clone()));
                    }
                }
            }
            Event::Landed(l) => {
                let branch = branch_of(&l.change);
                self.last.remove(branch);
                self.taken_out.remove(branch);
            }
            Event::Through { change, .. } => {
                let branch = branch_of(change);
                self.last.remove(branch);
                self.taken_out.remove(branch);
            }
            Event::TakenOut { change, .. } => {
                self.taken_out.insert(branch_of(change).to_owned());
            }
            Event::Read { tip, by, family } => {
                let all = self.reads.entry(tip.clone()).or_default();
                all.push((by.clone(), family.clone()));
                for (_, no) in self.last.values_mut().filter(|(c, _)| c.tip == *tip && counts(by, family, &c.author, &c.author_family) && enough(&c.author, &c.author_family, all)) {
                    *no = None;
                }
            }
            Event::Beat { did, .. } => {
                if let Some(g) = crate::words::giveup(did) {
                    let lane = branch_of(&crate::kinds::ChangeId(g.lane)).to_owned();
                    self.last.remove(&lane);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn left(&self, now_ms: u64, after_ms: u64) -> Vec<(u64, Change, Refusal)> {
        let since = |at: u64| (after_ms..after_ms.saturating_add(86_400_000)).contains(&now_ms.saturating_sub(at));
        let mut out: Vec<_> = self
            .last
            .values()
            .filter_map(|(c, no)| no.as_ref().filter(|(at, _)| since(*at)).map(|(at, why)| (*at, c.clone(), why.clone())))
            .collect();
        out.sort_by_key(|(at, ..)| *at);
        out
    }

    /// Resolves `lane` (exact branch name, `branch~N`, or unique `/<lane>` suffix) among currently refused lanes.
    pub(crate) fn open_refusal(&self, lane: &str) -> Result<Option<(String, Change)>, crate::kinds::Fault> {
        let wanted = lane.split('~').next().unwrap_or(lane);
        if let Some((c, Some(_))) = self.last.get(wanted) {
            return Ok(Some((wanted.to_owned(), c.clone())));
        }
        if !wanted.contains('/') {
            let suffix = format!("/{wanted}");
            let mut hits: Vec<(&String, &Change)> = self
                .last
                .iter()
                .filter_map(|(b, (c, no))| (no.is_some() && b.ends_with(&suffix)).then_some((b, c)))
                .collect();
            hits.sort_by_key(|(b, _)| *b);
            match hits.as_slice() {
                [(b, c)] => return Ok(Some(((*b).clone(), (*c).clone()))),
                [first, ..] => {
                    let all: Vec<&str> = hits.iter().map(|(b, _)| b.as_str()).collect();
                    return Err(crate::kinds::Fault(format!(
                        "{wanted} is the end of {} refused lanes' names: {}. Nothing was given up. Next, with the whole name: fleet land giveup {} WHY",
                        all.len(),
                        all.join(", "),
                        first.0
                    )));
                }
                [] => {}
            }
        }
        Ok(None)
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>()
            + self.last.capacity() * std::mem::size_of::<(String, (Change, Option<(u64, Refusal)>))>()
            + self.reads.capacity() * std::mem::size_of::<(Oid, Vec<Reader>)>()
            + self.taken_out.capacity() * std::mem::size_of::<String>()) as u64
    }
}

/// The changes that were refused longer ago than `after_ms`, and less than a day more, and that neither their author nor a
/// reader has come back to.
pub fn left(rows: &[Entry], now_ms: u64, after_ms: u64) -> Vec<(u64, &Change, &Refusal)> {
    // By branch: what was asked last, and since when it is refused and nobody has read it.
    type Last<'a> = (&'a Change, Option<(u64, &'a Refusal)>);
    let mut last: HashMap<&str, Last> = HashMap::new();
    let mut reads: HashMap<&Oid, Vec<Reader>> = HashMap::new();
    let mut taken_out: HashSet<&str> = HashSet::new();
    for e in rows {
        match &e.event {
            Event::Asked(c) => drop(last.insert(branch_of(&c.id), (c, None))),
            Event::Refused { change, why, .. } => {
                let branch = branch_of(change);
                if let Some((c, no)) = last.get_mut(branch) {
                    if is_nothing(why) && !taken_out.contains(branch) {
                        *no = None;
                    } else {
                        *no = (c.id == *change).then_some((e.at_ms, why));
                    }
                }
            }
            Event::Landed(l) => {
                let branch = branch_of(&l.change);
                last.remove(branch);
                taken_out.remove(branch);
            }
            Event::Through { change, .. } => {
                let branch = branch_of(change);
                last.remove(branch);
                taken_out.remove(branch);
            }
            Event::TakenOut { change, .. } => {
                taken_out.insert(branch_of(change));
            }
            Event::Read { tip, by, family } => {
                let all = reads.entry(tip).or_default();
                all.push((by.clone(), family.clone()));
                for (_, no) in last.values_mut().filter(|(c, _)| c.tip == *tip && counts(by, family, &c.author, &c.author_family) && enough(&c.author, &c.author_family, all)) {
                    *no = None;
                }
            }
            Event::Beat { did, .. } => {
                if let Some(g) = crate::words::giveup(did) {
                    let lane = g.lane.split('~').next().unwrap_or(&g.lane);
                    last.remove(lane);
                }
            }
            _ => {}
        }
    }
    let since = |at: u64| (after_ms..after_ms.saturating_add(86_400_000)).contains(&now_ms.saturating_sub(at));
    let mut left: Vec<_> = last.into_values().filter_map(|(c, no)| no.filter(|(at, _)| since(*at)).map(|(at, why)| (at, c, why))).collect();
    left.sort_by_key(|(at, ..)| *at);
    left
}

/// The tips of refused changes that owe nobody anything, asked of the store's own main: an ancestor of it, a tip with nothing of
/// its own but merges, or one whose every other commit is on main as the same patch. One git process for each of these questions,
/// never one for a change. A tip that git says nothing of is not done, so it is still told.
pub fn done_on(store: &Path, main: &str, tips: &[&Oid]) -> HashSet<Oid> {
    let asked: String = tips.iter().map(|t| format!("{}\n", t.as_str())).collect();
    let Some(there) = git(store, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], asked.as_bytes()) else { return HashSet::new() };
    let there = String::from_utf8_lossy(&there);
    let tips: Vec<&Oid> = tips.iter().copied().filter(|t| there.lines().any(|l| l.strip_suffix(" commit") == Some(t.as_str()))).collect();
    // What the tips hold that main has not: each commit with its time and its parents.
    let mut revs: String = tips.iter().map(|t| format!("{}\n", t.as_str())).collect();
    revs.push_str(&format!("^{main}\n"));
    let Some(own) = git(store, &["log", "--stdin", "--format=%H %ct %P"], revs.as_bytes()) else { return HashSet::new() };
    let own = String::from_utf8_lossy(&own);
    let own: HashMap<&str, (u64, Vec<&str>)> = own
        .lines()
        .filter_map(|l| {
            let mut words = l.split(' ');
            Some((words.next()?, (words.next()?.parse().ok()?, words.collect())))
        })
        .collect();
    // By tip: its own commits that are no merge. An ancestor of main has no own commit at all.
    let changes: Vec<(&Oid, Vec<&str>)> = tips
        .iter()
        .map(|&tip| {
            let (mut next, mut seen, mut changes) = (vec![tip.as_str()], HashSet::new(), Vec::new());
            while let Some(at) = next.pop() {
                let Some((_, parents)) = own.get(at).filter(|_| seen.insert(at)) else { continue };
                if parents.len() < 2 {
                    changes.push(at);
                }
                next.extend(parents);
            }
            (tip, changes)
        })
        .collect();
    let wanted: HashSet<&str> = changes.iter().flat_map(|(_, c)| c.iter().copied()).collect();
    let on_main = same_patch(store, main, &wanted, wanted.iter().filter_map(|c| own.get(c).map(|(at, _)| *at)).min());
    changes.into_iter().filter(|(_, c)| c.iter().all(|c| on_main.contains(*c))).map(|(tip, _)| tip.clone()).collect()
}

/// Those of `own` whose patch a commit of main since `since_s` has too.
fn same_patch<'a>(store: &Path, main: &str, own: &HashSet<&'a str>, since_s: Option<u64>) -> HashSet<&'a str> {
    let Some(since_s) = since_s else { return HashSet::new() };
    // An hour of room for the clocks of those who commit. A day of it read 3300 commits of main in 21 s, an hour 1100 in 5 s.
    let since = format!("--since=@{}", since_s.saturating_sub(3_600));
    let mut revs: Vec<&str> = own.iter().copied().collect();
    revs.push(main);
    revs.sort_unstable();
    let mut log: Vec<&str> = vec!["log", "-p", "--no-merges", "--no-ext-diff", "--no-textconv", since.as_str()];
    log.extend(revs);
    let Some(ids) = git_pipe(store, &log, &["patch-id", "--stable"]) else { return HashSet::new() };
    let ids = String::from_utf8_lossy(&ids);
    let ids: Vec<(&str, &str)> = ids.lines().filter_map(|l| l.split_once(' ')).collect();
    let main: HashSet<&str> = ids.iter().filter(|(_, c)| !own.contains(c)).map(|(id, _)| *id).collect();
    ids.iter().filter(|(id, _)| main.contains(id)).filter_map(|(_, c)| own.get(*c).copied()).collect()
}

/// What git answers in the store. None: it did not.
fn git(store: &Path, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut cmd = std::process::Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] {
        cmd.env_remove(name);
    }
    cmd.arg("--git-dir").arg(store).args(args);
    // fail-open-allow: no answer means not done, and what is not done is told
    let out = fleetd_infra::child::bounded(&mut cmd, Some(input), GIT_LIMIT).ok()?;
    out.status.is_some_and(|s| s.success()).then_some(out.out)
}

fn git_pipe(store: &Path, producer: &[&str], consumer: &[&str]) -> Option<Vec<u8>> {
    let command = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] {
            cmd.env_remove(name);
        }
        cmd.arg("--git-dir").arg(store).args(args);
        cmd
    };
    let (mut prod, mut cons) = (command(producer), command(consumer));
    // fail-open-allow: no answer means not done, and what is not done is told
    let out = fleetd_infra::child::bounded_pipe(&mut prod, &mut cons, GIT_LIMIT).ok()?;
    out.status.is_some_and(|s| s.success()).then_some(out.out)
}

/// Incremental state for [`silent`]: folds [`Entry`] rows one by one without retaining the log.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct SilentState {
    /// The runner said last that the project runs its own tests: none is owed here.
    own_tests: bool,
    heads: Vec<(Oid, u64)>,
    at: HashMap<Oid, usize>,
    none_chosen: usize,
    none_since: u64,
    asked: Option<usize>,
    behind: Work,
    // When a round of the tests behind ended.
    rounds: Vec<u64>,
    // The reds of which the last hunt has said all there is: no hunt owes them anything.
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    told: HashMap<TestId, Oid>,
    // The head that the last hunt for it began at as the first red one, and when it ended. One that broke off has no such row,
    // and its red waits like one that nobody has hunted.
    #[serde(serialize_with = "crate::log::ser_pairs_hash", deserialize_with = "crate::log::de_pairs_hash")]
    ended: HashMap<TestId, (Option<usize>, u64)>,
    // The commits that an engine up to 7 made for its line of steps: neither main's nor a hunt's.
    line_commits: HashSet<Oid>,
    // The last sign of any hunt: a red that waits for its turn is not one that nobody works on.
    hunted_ms: u64,
    // When the hunts last said that a job has yet to answer them. They stop saying so when it takes longer than a job may.
    awaited_ms: u64,
    open_asks: HashMap<ChangeId, u64>,
    // The last answer the enter part gave to a check it asks (secrets or types — the door's own checks; a test answer
    // is the round's, not enter's). Its silence runs from here, never from an ask alone — a part that answers is not
    // silent. A beat of its own is no answer: enter beats "went round" whether or not an ask moved, so it cannot say
    // the asks are answered.
    enter_ms: u64,
}

impl SilentState {
    pub(crate) fn take(&mut self, e: &Entry) {
        if let Some(id) = e.event.answers() {
            self.open_asks.remove(id);
        }
        match &e.event {
            Event::Asked(c) if c.through.is_none() => {
                self.open_asks.entry(c.id.clone()).or_insert(e.at_ms);
            }
            Event::Landed(l) => {
                self.at.insert(l.place.commit.clone(), self.heads.len());
                self.heads.push((l.place.commit.clone(), e.at_ms));
                if l.undoes.is_none() && !l.touched.paths.is_empty() {
                    // An empty choice that owed nothing is an answer: the part spoke.
                    if l.chosen_count() == 0 && l.none_owed.is_none() {
                        self.none_since = if self.none_chosen == 0 { e.at_ms } else { self.none_since };
                        self.none_chosen += 1;
                    } else {
                        self.none_chosen = 0;
                    }
                }
            }
            Event::Listed { place, .. } => {
                let head = self.at.get(&place.commit).copied();
                self.asked = self.asked.max(head);
                self.behind.done(e.at_ms);
            }
            Event::Beat { part, did, .. } if part == PART => {
                self.own_tests = did == OWN;
                self.behind.says(e.at_ms, did);
                if went_round(did) {
                    self.rounds.push(e.at_ms);
                }
            }
            Event::Beat { part, did, .. } if part == TAKE_OUT && did.contains(AWAITED) => self.awaited_ms = e.at_ms,
            Event::Line(row) => {
                let (Row::Made { place, .. } | Row::Begun { place, .. } | Row::Proven { place, .. }) = row else { return };
                self.line_commits.insert(place.commit.clone());
            }
            Event::Answered(p) if matches!(p.check, Check::Secrets | Check::Types(_)) => self.enter_ms = e.at_ms,
            Event::Answered(p) => {
                if !matches!(p.check, Check::Test(_)) {
                    return;
                }
                let answered = !matches!(p.answer, Answer::NotAnswered(_));
                // Only a hunt asks on a tree that neither main nor that line had.
                let Some(&head) = self.at.get(&p.place.commit) else {
                    if !self.line_commits.contains(&p.place.commit) {
                        self.hunted_ms = e.at_ms;
                    }
                    return;
                };
                self.asked = self.asked.max(Some(head));
                if answered {
                    self.behind.done(e.at_ms);
                }
            }
            Event::PassedBatch(b) => {
                let Some(&head) = self.at.get(&b.place.commit) else {
                    if !self.line_commits.contains(&b.place.commit) {
                        self.hunted_ms = e.at_ms;
                    }
                    return;
                };
                self.asked = self.asked.max(Some(head));
                self.behind.done(e.at_ms);
            }
            Event::Hunted { test, first_red, end, why, .. } => {
                if has_said_all(*end, why.as_deref()) {
                    self.told.insert(test.clone(), first_red.clone());
                } else {
                    self.told.remove(test);
                }
                self.ended.insert(test.clone(), (self.at.get(first_red).copied(), e.at_ms));
                self.hunted_ms = e.at_ms;
            }
            _ => {}
        }
    }

    pub(crate) fn lines(&self, clocks: &Clocks, now_ms: u64, limit_ms: u64) -> Vec<Silent> {
        let mut out = Vec::new();
        let mut name = |part, since_ms: u64, why: String| {
            if now_ms.saturating_sub(since_ms) > limit_ms {
                out.push(Silent { part, since_ms, why });
            }
        };
        if !self.open_asks.is_empty() {
            // Its silence runs from its last answer, and never from before the oldest ask that waits: a door nobody asked is not silent.
            let since = self.open_asks.values().min().map_or(now_ms, |asked| self.enter_ms.max(*asked));
            name("enter", since, format!("{} changes were asked and have no answer", self.open_asks.len()));
        }
        if self.none_chosen >= NONE_CHOSEN && !self.own_tests {
            name("choose", self.none_since, format!("no test was chosen for the last {} changes", self.none_chosen));
        }
        // The oldest head that is newer than every head a test was asked on. A runner at work on an older one comes to it.
        let waits = self.heads.get(self.asked.map_or(0, |n| n + 1)).filter(|_| !self.own_tests);
        if let Some((_, landed)) = waits {
            let n = self.heads.len() - self.asked.map_or(0, |n| n + 1);
            name("behind", self.behind.last_ms.max(*landed), format!("{n} heads stand on main and no test was asked on any of them"));
        }
        for (test, clock) in clocks.all() {
            // One that began at this head or a later one was for this red.
            let Some(red) = clock.first_red().filter(|r| self.told.get(test).is_none_or(|c| self.at.get(c) < self.at.get(&r.commit))) else { continue };
            // A red is hunted as it comes, whatever the round is at. After a hunt it is the next round that can say something new.
            // A hunt finds earlier heads red, never later ones: one that began before this red was for another one.
            let hunt = self.ended.get(test).filter(|(from, _)| *from >= self.at.get(&red.commit).copied());
            let since = match hunt {
                Some((_, at)) if !self.rounds.is_empty() => self.rounds.iter().copied().find(|end| *end >= red.at_ms.max(*at)),
                _ => Some(red.at_ms.max(self.hunted_ms)),
            };
            let Some(since) = since else { continue };
            name("take out", since.max(self.awaited_ms), format!("{test} is red and nobody works on it"));
        }
        out
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (self.heads.capacity() * std::mem::size_of::<(Oid, u64)>()
            + self.at.capacity() * std::mem::size_of::<(Oid, usize)>()
            + self.rounds.capacity() * std::mem::size_of::<u64>()
            + self.told.capacity() * std::mem::size_of::<(TestId, Oid)>()
            + self.ended.capacity() * std::mem::size_of::<(TestId, (Option<usize>, u64))>()
            + self.line_commits.capacity() * std::mem::size_of::<Oid>()
            + self.open_asks.capacity() * std::mem::size_of::<(ChangeId, u64)>()) as u64
    }
}

/// Every part that owes something for longer than `limit_ms`.
pub fn silent(rows: &[Entry], now_ms: u64, limit_ms: u64) -> Vec<Silent> {
    let mut clocks = Clocks::default();
    clocks.read(rows);
    let mut state = SilentState::default();
    for e in rows {
        state.take(e);
    }
    state.lines(&clocks, now_ms, limit_ms)
}
