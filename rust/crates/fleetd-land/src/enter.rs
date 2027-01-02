//! A. Everything around the merge: what a change must have before main, and what the log says of it after.
//!
//! `enter_merge` merges and swaps. Between the two stands `Way::pass`, outside every lock, and nothing but the change's own
//! secret scan and type check takes time there. No test is asked for one change alone: those chosen for it are named in its
//! row and run behind it, on a newer head. For a change with a danger the first of them start beside the type check: one that is
//! red by the time that has passed, and green on main without the change, keeps it out. Nobody waits for them.
//!
//! What passed before main moved still counts after it as long as the text merges (`Joined::Behind`): the head that comes of it
//! is type-checked behind the change (`joined`, `engine`), or in a busy project a check slower than the landings would never
//! end. Where main does not build now, nobody waits for that: a change is checked on the newest head that did build, plus
//! itself, and that pass counts as on any older main; it is merged onto main as it is and goes in ([crate::joined::RedFlows]
//! bounds it). One that holds commits of main newer than that head, or clashes with it, is checked on main itself; who fails
//! there for another's fault waits until main is mended. So it is for a danger that was read: the read is of its own commit, or of an
//! older one that holds the same change (`same_change`), and does not depend on main. What the newest merge touches is looked at each time, and a danger that was not there before is judged anew.
//!
//! So it is for one that deletes too: when main does not build with it, a person's word takes it out like any other change. Only
//! a migration one way has to pass on the very tree that goes in, or what came between touches none of its parts: what ran
//! once does not run back. The same holds for every change under `Joined::Door`.
//!
//! Main is the truth. The commit message carries what the log needs, and one routine writes the rows, in main's own order,
//! for every commit since the last one the log names: our own landing, another way in, or one we died on.

mod blind;
mod book;
pub(crate) mod history;
pub(crate) mod parts;
mod request;
mod returns;
mod same_change;
pub(crate) mod squash;
mod together;

use crate::danger;
use crate::judge;
use crate::desk::branch_of;
use crate::engine::{is_own_word, FALL_WORD};
use crate::joined::RedFlows;
use crate::enter_merge::{only_blind, Before, Call, Keeps, Merge, Merged, Merger, Pass, Passing, Repo, Take, Went};
use crate::kinds::*;
use crate::kinds::held;
use crate::log::{Event, Log};
use crate::readers::{self, counts, enough, is_other, is_unknown, Reader, PERSON};
use crate::reds::Reds;
use crate::said::{faults, names, names_a_file_of, quoted, taken_away, without_warnings};
use crate::seams::{Ask, Choice, Choose, Cure, Enter, For, Forge, Lack, Picked, Red, Road, Run, Since, Stands, Time};
use crate::take_out::{self, Trees};
use crate::watch::{NOT_IN, NOT_READ};
use crate::words;
use book::{Book, Lost, Stay};
use parts::Parts;
use returns::Again;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use together::{Checking, Line, Rank};

const DROP_MERGES: usize = 20;
/// At most so many files are named on one line, then "and N more".
const DROP_SHOWN: usize = 5;

/// A main that stays unread is written down again after this long, so that whoever watches sees it last.
const UNREAD_AGAIN_MS: u64 = 60_000;
/// So much is kept of why main did not take a change.
const WHY_LEN: usize = 300;
/// So many of the newest counting noes a commit is compared with, to see whether it makes a refused change again.
const NOES_COMPARED: usize = 32;
/// So begins the name of a take-out where a change has its own.
pub const TAKES_OUT: &str = "undo ";
/// Cap on cached commit -> `Arc<Parts>` entries per door so memory stays bounded.
const PARTS_CACHE_MAX: usize = 1024;
/// Cap on distinct raw `parts` command outputs cached for content deduplication.
const PARTS_TEXT_MAX: usize = 32;

#[derive(Default)]
struct PartsCache {
    by_commit: HashMap<Oid, Arc<Parts>>,
    by_text: HashMap<Vec<u8>, Arc<Parts>>,
    whole: Option<Arc<Parts>>,
}

impl PartsCache {
    fn insert_commit(&mut self, commit: Oid, parts: Arc<Parts>) {
        if self.by_commit.len() >= PARTS_CACHE_MAX && !self.by_commit.contains_key(&commit) {
            self.by_commit.clear();
        }
        self.by_commit.insert(commit, parts);
    }
}

/// Settings of the door itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// One door check or chosen test, its wait for a free place with it.
    pub check_ms: u64,
    /// How often main may move under one change before the answer is a fault.
    pub swaps: u32,
    /// How many later landings are looked at to name the one a conflict is with.
    pub names: usize,
    /// So many type checks run at once: what mends main first, then the change that has waited longest. More at once than the
    /// boxes can do only moves the queue to where nobody keeps that order. Never more than there are rooms
    /// ([Run::at_once]). None: every check starts as it comes.
    #[serde(default)]
    pub checks_at_once: Option<usize>,
    /// After so many passed checks lost to main's moving a change has the road: nobody else goes in until it is in or out, or
    /// [Way::road_ms] is over. 0: never.
    #[serde(default = "road_after")]
    pub road_after: u32,
    /// Up to so many plain changes that wait for one of [checks_at_once](Self::checks_at_once) are merged one on the other, and
    /// one type check answers for all of them ([together]). 0: each is checked by itself.
    #[serde(default)]
    pub together: usize,
    /// A change that brings back what went out for a red test, by its proof or by a person while it was red, is asked that test
    /// once more beside its type check, and waits for the answer so long after that check at the most. Then it goes in, and the
    /// test runs first behind it. 0: it is not asked.
    #[serde(default = "proof_again_ms")]
    pub proof_again_ms: u64,
    /// A test the door has asked stops being asked once this long has passed since its last red with no red since, so a door
    /// that asked it forever goes out again. 0: never retired (no limit).
    #[serde(default = "proof_retire_ms")]
    pub proof_retire_ms: u64,
    /// How those that have passed are looked at once more, where others went in beside them.
    #[serde(default)]
    pub looks: Looks,
    /// How long changes go on into a main that does not build, checked on the last head that did.
    #[serde(skip)]
    pub red_flows: RedFlows,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Looks {
    /// So many at once. None: as many as one group can owe, which is [Limits::together], and without groups all that wait.
    #[serde(default)]
    pub at_once: Option<usize>,
    /// Each waits for its look until all before it that touch any of its parts are in or out. The way back to what the door did
    /// before those that wait were looked at side by side.
    #[serde(default)]
    pub wait: bool,
}

pub const ROAD_AFTER: u32 = 2;
fn road_after() -> u32 {
    ROAD_AFTER
}

pub const PROOF_AGAIN_MS: u64 = 60_000;
fn proof_again_ms() -> u64 {
    PROOF_AGAIN_MS
}

/// Fourteen days, the lead's edge (4) from chat row [22234]: a test the door has asked is not asked again once this long
/// has passed since its last red. The door's own default; an owner or a seat may set another, or 0 for no limit.
pub const PROOF_RETIRE_MS: u64 = 14 * 24 * 60 * 60 * 1000;
fn proof_retire_ms() -> u64 {
    PROOF_RETIRE_MS
}

/// The other parts, as the door uses them. Who may hand in is asked before: `right` reads it from the caller's key.
pub struct Others<'a> {
    pub run: Arc<dyn Run + 'a>,
    /// Runs the first chosen tests of a danger beside its type check, and may go on when the change is on main. None: they run
    /// behind it, as every other change's.
    pub beside: Option<Arc<dyn Run>>,
    pub choose: Arc<dyn Choose + 'a>,
    pub log: Arc<dyn Log + 'a>,
    pub time: Arc<dyn Time + 'a>,
}

pub struct Door<'a> {
    project: Project,
    limits: Limits,
    git: Merger,
    others: Others<'a>,
    /// What merges the project's pull requests, where it has them ([request]).
    forge: Option<Arc<dyn Forge + 'a>>,
    /// The newest commit of main that the log names. Held while rows of landings are written.
    main: Mutex<Oid>,
    book: RwLock<Book>,
    /// What we know of a commit that is on its way to main, for its row.
    judged: Mutex<HashMap<Oid, Arc<OnceLock<judge::Said>>>>,
    made: Mutex<HashMap<Oid, Made>>,
    /// The tips whose picked tests were already written to the log ([Way::name_picks]), once a tip.
    tests_named: Mutex<BTreeSet<Oid>>,
    /// Cached project parts per commit, deduplicated by raw output so identical part graphs share one `Arc<Parts>`.
    parts: Mutex<PartsCache>,
    /// The files each commit's change touches, for the commits that a no was compared with.
    changes: Mutex<HashMap<Oid, Arc<Vec<Vec<u8>>>>>,
    line: Line,
    /// Changes that have passed and are not on main yet, and since when.
    ready: Mutex<BTreeMap<ChangeId, u64>>,
    /// Where each change on its way stands now.
    stand: Mutex<BTreeMap<ChangeId, Stand>>,
    /// Chosen tests of dangers that had no answer yet when the type check had one.
    late: Mutex<Vec<Look>>,
    /// When it was last written that main is not read.
    unread_ms: AtomicU64,
    /// What waits until the push check can read again who can see the remote.
    blind: Mutex<Option<blind::Blind>>,
    /// Serializes checking and recording a test's twice-in-a-row cannot-tell notice.
    cannot_tell_lock: Mutex<()>,
    /// Recent direct `Door::enter` changes with a monotonic sequence, bounded by `JUDGED_KEPT`,
    /// so `reenter` preserves `Change` and detects a concurrent `Door::enter` even without `Event::Asked`.
    entered: Mutex<HashMap<ChangeId, (u64, Change)>>,
    entered_seq: AtomicU64,
    /// The other reds of each change's last batch, carried out of the pass that ran them by its id: the log holds every
    /// lane's answers alike, so a batch's other red cannot be read back from it.
    batch: Mutex<BTreeMap<ChangeId, Vec<Proof>>>,
}

#[derive(Clone)]
struct Stand {
    /// So many checks were begun for it: each after the first because main moved, or a box gave no answer.
    checks: u32,
    at: Step,
    since_ms: u64,
}

#[derive(Clone)]
enum Step {
    /// It waits for its turn to be checked.
    Turn,
    /// This check runs, on this commit.
    Check(&'static str, Oid),
    Passed,
    /// This other change goes before it.
    Behind(String),
    /// It waits so many seconds at most for its author's reader.
    Reader(u64),
}

type Look = std::thread::JoinHandle<Vec<Proof>>;
/// So many of its chosen tests are asked beside the type check of a danger, all from the part of the likeliest: each part more
/// is one more to build, and twenty from everywhere build the whole project and answer minutes after the change is in.
const BESIDE: usize = 20;
/// So many of the newest landings are looked at for what a red speaks of, and so many are named.
const LOOKED_AT: usize = 100;
const NAMED: usize = 3;

/// So many commits keep what the project's judge said of them.
const JUDGED_KEPT: usize = 256;

#[derive(Clone)]
struct Made {
    touched: Touched,
    chosen: Vec<TestId>,
    none_owed: Option<NoneOwed>,
    waited: Vec<Waited>,
    reader_ms: u64,
    unread: bool,
    could_not_tell: Vec<TestId>,
    tip: Option<Oid>,
    /// Where the secrets look was made when the change was put on a newer main after its checks. None: the look was made at
    /// the landed place itself, or the swap could alter the added lines (a merge with a real conflict cure), so the landed
    /// commit needs its own look as today. See [Landed::looked_at].
    looked_at: Option<Place>,
}

/// Stands in the message of every commit made here, or in its note where the project squashes ([squash]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    change: ChangeId,
    author: String,
    asked_at_ms: u64,
    #[serde(default)]
    undoes: Option<ChangeId>,
    #[serde(default)]
    because: Option<Because>,
    /// See [Event::TakenOut].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reds: Vec<TestId>,
    /// What it was merged over, when a part of it had been on main before and went out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    over: Option<Oid>,
    /// The author's family, kept where main does not have the author's commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    /// Who said yes to it where no second family could read it first ([PERSON]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yes: Option<String>,
    /// True when `fleet land undo NAME --read-first WHY` asked the door to hold this lane read-first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read_first: bool,
    /// Survives a restart between the swap and the author's notification.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    by_heads: bool,
}
/// How often a change that waits for main to build again looks.
const MENDED: std::time::Duration = std::time::Duration::from_millis(50);
/// How often a change that waits for its reader looks for an answer.
const ANSWERED: std::time::Duration = std::time::Duration::from_millis(200);
/// A longer wait for the turn of another is written down.
const LONG_TURN_MS: u64 = 5_000;
const RECORD: &str = "Land-Record: ";

impl Record {
    /// `gone` names the commits that this landing reverts (a take-out names the landing it takes back; a bring-back names
    /// the take-out commit(s) it undoes so repositories with a landed-revert check accept it). `words` are the author's own,
    /// for a project that squashes.
    fn message(&self, gone: &[Oid], words: Option<&str>) -> Result<String, Fault> {
        let word = |id: &ChangeId| id.0.split_whitespace().collect::<Vec<_>>().join(" ");
        let first = match (&self.undoes, &self.because) {
            (Some(gone), Some(Because::Test(test))) => format!("take out {}: {test} is red", word(gone)),
            (Some(gone), Some(Because::Word { by, .. })) => format!("take out {}: {by} said so", word(gone)),
            _ => format!("land {}", word(&self.change)),
        };
        let row = serde_json::to_string(self).map_err(|e| Fault(e.to_string()))?;
        let reverts = if gone.is_empty() {
            String::new()
        } else {
            let mut s = String::new();
            for c in gone {
                s.push_str(&format!("This reverts commit {c}.\n"));
            }
            s.push('\n');
            s
        };
        let first = words.map_or(first, str::to_string);
        Ok(format!("{first}\n\n{reverts}{RECORD}{row}\n"))
    }
    fn read(c: &history::Commit) -> Option<Self> {
        let said = || c.message.lines().rev().find_map(|l| l.strip_prefix(RECORD));
        serde_json::from_str(c.note.trim()).ok().or_else(|| said().and_then(|row| serde_json::from_str(row).ok()))
    }
}

/// What an in-flight put-back checks under the line lock before swapping onto main:
/// no newer landing, no newer `Event::Asked` after `out`, and no newer direct `Door::enter`.
struct ReenterGuard {
    out: Oid,
    entered_seq: u64,
}

/// What a change that comes back is merged over ([Door::over]).
enum Over {
    /// `first` is the original fork for the record, `base` the tree to merge over now.
    Ready { base: Option<Oid>, first: Option<Oid>, reverts: Vec<Oid> },
    /// Replaying from the original fork would also replay main's intervening changes.
    Clash(Vec<String>),
}

enum PutEnd {
    Entered(Entered),
    Superseded,
}

enum AskEnd {
    Done(Entered),
    Retry,
    Superseded,
}

/// One change on its way: an author's, or one going out (`change` is None).
struct Way<'a> {
    door: &'a Door<'a>,
    record: &'a Record,
    change: Option<&'a Change>,
    take: &'a Take,
    /// The commit on main by which the forge already merged this pull request, threaded from `words_of`.
    merged_by: Option<&'a Oid>,
    /// Set only on an innocent put-back; checked before checks and under the line lock right before swap.
    reenter: Option<&'a ReenterGuard>,
    /// Set only on a take-out for a test: asked under the line lock right before swap.
    cure: Option<&'a Cure<'a>>,
    /// The free place at the checks that it stood for, until its check takes it.
    place: Mutex<Option<Checking<'a>>>,
    /// It has passed, and those that are checked together let it go first.
    way: Mutex<Option<Passing<'a>>>,
    at: Mutex<At>,
    /// How long its own type check took, the last time that it passed.
    own_ms: AtomicU64,
    /// Whether another family read this very change as an older commit, cached per `(sticky, reads_len)`
    /// so a new sticky `--read-first` or new read arriving mid-check never reuses a stale answer.
    read_as: Mutex<Option<(Vec<book::StickyReadFirst>, usize, bool)>>,
    /// Whether `say_read_as` beat has already been appended for this `Way`.
    read_as_beat: AtomicBool,
    /// What of all that went out comes back with it, once it was merged.
    back: OnceLock<Vec<returns::Back>>,
    /// The test that proved it was asked again: once is enough, wherever main moves to.
    proof_asked: AtomicBool,
}

#[derive(Default)]
struct At {
    /// The last tree that passed, and when.
    passed: Option<(Merged, Made)>,
    /// Types ran on the last good head, not the merge waiting to go in.
    on_good: bool,
    at_ms: u64,
    refused: Option<Refusal>,
    waited: Vec<Waited>,
    /// See [Landed::reader_ms].
    reader_ms: u64,
    /// It was checked with others and finds out by itself now.
    alone: bool,
    /// Put-back aborted because a newer ask or landing took over this change.
    superseded: bool,
}

impl<'a> Door<'a> {
    /// Opens the door of one repository over its store. Landings of main that the log does not name are written first; an
    /// empty log starts at the head.
    pub fn open(project: Project, store: &Path, limits: Limits, others: Others<'a>) -> Result<Self, Fault> {
        let own = store.join(".git");
        let store = if own.exists() { own } else { store.to_owned() };
        let (remote, trunk) = (Some(project.url.clone()), project.trunk.clone());
        let guard = project.guard.clone();
        // Both empty: each commit takes the lane's own author ([Repo::name]).
        let by = match &project.person {
            None => Person { name: String::new(), email: String::new() },
            Some(by) if project.commits != Commits::Squash => return Err(Fault(format!("the row of {} names {} as \"person\", which counts only with \"commits\": \"squash\": a merge keeps the lane's commits and their names", project.name, by.name))),
            Some(by) if !by.name.trim().is_empty() && by.email.contains('@') && !format!("{}{}", by.name, by.email).contains(['<', '>', '\n']) => by.clone(),
            Some(by) => return Err(Fault(format!("\"person\" of {} is not a name and an address: {:?} {:?}", project.name, by.name, by.email))),
        };
        let mut git = Merger::new(Repo { store, remote, trunk, joins: project.joins.clone(), name: by.name, email: by.email, swaps: limits.swaps, guard });
        git.road_after = limits.road_after;
        git.looks_wait = limits.looks.wait;
        git.squash = project.commits == Commits::Squash;
        if project.tests_behind == TestsBehind::Own && !project.tests.is_empty() {
            return Err(Fault(format!("the row of {} says its tests are its own and names a command in \"tests\": it can be only one", project.name)));
        }
        if project.tests_behind == TestsBehind::Own && project.publish_after == PublishAfter::ChosenTests {
            return Err(Fault(format!("the row of {} says its tests are its own and \"publish_after\": \"chosen_tests\": it has no chosen tests to wait for", project.name)));
        }
        // Asked now, before any check has run for nothing, and again at every push.
        git.guard().map_err(Fault)?;
        let mut book = Book::default();
        book.read(others.log.after(0, usize::MAX)?);
        let head = git.head().map_err(Fault)?;
        let known = book.last.clone();
        let main = Mutex::new(known.clone().unwrap_or_else(|| head.clone()));
        let door = Self { project, limits, git, others, forge: None, main, book: RwLock::new(book), judged: Mutex::default(), made: Mutex::default(), tests_named: Mutex::default(), parts: Mutex::default(), changes: Mutex::default(), line: Line::default(), ready: Mutex::default(), stand: Mutex::default(), late: Mutex::default(), unread_ms: AtomicU64::new(0), blind: Mutex::default(), cannot_tell_lock: Mutex::new(()), entered: Mutex::default(), entered_seq: AtomicU64::new(0), batch: Mutex::default() };
        if known.is_none() {
            door.write_down(&history::commit(&door.git, &head).map_err(Fault)?)?;
        }
        door.catch_up(&head)?;
        door.remember(&head)?;
        let owed = door.book().owed();
        for commit in owed {
            door.tell_out(&history::commit(&door.git, &commit).map_err(Fault)?)?;
        }
        Ok(door)
    }

    /// Asked before a change is checked for main, and again before each push of it.
    pub fn with_keeper(mut self, keeps: Arc<Keeps>) -> Self {
        self.git.keeps = Some(keeps);
        self
    }

    /// Writes down what is on main and not in the log, and the answers that came too late for the door.
    pub fn follow(&self) -> Result<(), Fault> {
        let ended: Vec<Look> = held(&self.late).extract_if(.., |look| look.is_finished()).collect();
        let late: Vec<Event> = ended.into_iter().flat_map(|look| look.join().unwrap_or_default()).map(Event::Answered).collect();
        if !late.is_empty() {
            self.others.log.append_all(self.now(), late)?;
            self.read_log()?;
        }
        match self.git.head() {
            Ok(head) => self.catch_up(&head),
            Err(why) => {
                let now = self.now();
                if now.saturating_sub(self.unread_ms.load(Ordering::Relaxed)) >= UNREAD_AGAIN_MS {
                    self.unread_ms.store(now, Ordering::Relaxed);
                    self.tried(NOT_READ, &why)?;
                }
                Err(Fault(why))
            }
        }
    }

    /// One row for whoever watches: main took nothing, or gave nothing, and why.
    fn tried(&self, what: &str, why: &str) -> Result<(), Fault> {
        let words: Vec<&str> = why.split_whitespace().collect();
        let did = format!("{what}: {}", words.join(" ").chars().take(WHY_LEN).collect::<String>());
        self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })
    }

    /// The changes that passed longer ago than this and have not landed: the way to main is blocked behind the checks.
    pub fn stalls(&self, over_ms: u64) -> Vec<String> {
        let now = self.now();
        let road = self.road().map_or(String::new(), |r| format!(": {r}"));
        held(&self.ready).iter().filter(|(_, since)| now.saturating_sub(**since) > over_ms).map(|(c, since)| format!("{} passed {} s ago and is not on main{road}", c.0, now.saturating_sub(*since) / 1000)).collect()
    }

    /// What each change on its way waits for now, in words, and since when.
    pub fn waits_on(&self) -> BTreeMap<ChangeId, (String, u64)> {
        let road = self.road().map_or(String::new(), |r| format!(": {r}"));
        let words = |s: &Stand| {
            let now = match &s.at {
                Step::Turn => "waits for its turn to be checked".into(),
                Step::Check(what, on) => self.others.run.at(on).map_or((*what).into(), |at| format!("{what} {at}")),
                Step::Passed => format!("its checks have passed, and it goes on main next{road}"),
                Step::Behind(who) => format!("stands behind {who}"),
                Step::Reader(s) => format!("waits up to {s} s for its reader"),
            };
            if s.checks > 1 { format!("{now} (check {}, main has moved since the first)", s.checks) } else { now }
        };
        let stand = held(&self.stand).clone();
        let waits = self.blind_since().into_iter().map(|(c, since)| (c, (format!("{}it goes in by itself", words::BLIND), since)));
        waits.chain(stand.into_iter().map(|(c, s)| (c, (words(&s), s.since_ms)))).collect()
    }

    fn stands(&self, change: &ChangeId, at: Step) {
        let since_ms = self.now();
        let mut all = held(&self.stand);
        let stand = all.entry(change.clone()).or_insert(Stand { checks: 0, at: Step::Turn, since_ms });
        stand.checks += u32::from(matches!(at, Step::Check(..)));
        (stand.at, stand.since_ms) = (at, since_ms);
    }

    fn now(&self) -> u64 {
        self.others.time.now_ms()
    }

    fn book(&self) -> RwLockReadGuard<'_, Book> {
        self.book.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn append(&self, event: Event) -> Result<(), Fault> {
        self.others.log.append(self.now(), event)?;
        self.read_log()
    }

    /// Active sticky `--read-first` asks that apply to `c`: either the same lane (until that lane has
    /// landed through the door since the ask, or the asked commit itself is on main) or any lane whose
    /// tip contains the asked commit above main.
    ///
    /// Computes the set of commits in `main..c.tip` once (`O(1)` git call, cached) and only calls
    /// `history::holds` for `same_lane` candidates whose tip is not in `main..c.tip`.
    ///
    /// A read of an earlier tip never drops stickiness here — `Way::unread_with` (and `Way::read_before`
    /// for `same_change` merges of main) decides whether `c.tip` itself has been read, so a new unread
    /// commit stacked on top of a read-but-unlanded commit still needs its own read.
    pub(super) fn sticky_read_first(&self, c: &Change) -> Result<Vec<book::StickyReadFirst>, Fault> {
        self.read_log()?;
        let main = held(&self.main).clone();
        let branch = branch_of(&c.id);
        let (rfs, branch_landed) = {
            let book = self.book();
            if book.read_firsts.is_empty() {
                return Ok(Vec::new());
            }
            (book.read_firsts.clone(), book.branch_landed_seq.clone())
        };
        let above = same_change::above(&self.git, &main, &c.tip).map_err(Fault)?;
        let mut active = Vec::new();
        for mut rf in rfs {
            if is_unknown(&rf.author_family) {
                rf.author_family = self.project.family_of(&rf.author, &rf.author_family);
            }
            if above.contains(&rf.tip) {
                active.push(rf);
                continue;
            }
            let same_lane = rf.branch == branch && branch_landed.get(&rf.branch).is_none_or(|&s| s < rf.seq);
            if same_lane && (rf.is_from_undo() || !history::holds(&self.git, &main, &rf.tip).unwrap_or(false)) {
                active.push(rf);
            }
        }
        Ok(active)
    }

    /// Every no that is said of this commit, or of an older one it still holds, and that no later yes of a seat took back:
    /// its row's number, and whether it counts ([readers::counts]). The newest first.
    ///
    /// On a read-first change (`read_first == true`), `--no` binds any tip containing that commit until a counting yes is
    /// said on a tip that contains it (and is contained in `tip`). On every other change it stays as before: it holds the
    /// exact commit and any merge of main that holds the same change (`same_change::same`), so a newer commit lifts it.
    pub(super) fn noes(&self, tip: &Oid, author: &str, family: &str, read_first: bool, sticky: &[book::StickyReadFirst]) -> Result<Vec<Held>, Fault> {
        self.read_log()?;
        let (noes, yeses) = {
            let book = self.book();
            let noes = book.nos.clone();
            let yeses: Vec<(Oid, Reader, u64, bool)> = book
                .reads
                .iter()
                .filter(|(_, by, of, _, _)| of != PERSON && counts(by, of, author, family))
                .map(|(tip, by, of, seq, words)| (tip.clone(), (by.clone(), of.clone()), *seq, *words))
                .collect();
            (noes, yeses)
        };
        let own = |at: &Oid, reader_family: &str| {
            self.book().asked_by(at, |asked| if is_unknown(asked) { !is_unknown(family) } else { !is_other(reader_family, asked) })
        };
        let own_sticky = |by: &str, reader_family: &str| {
            sticky.iter().any(|rf| !counts(by, reader_family, &rf.author, &rf.author_family))
        };
        let main = held(&self.main).clone();
        let contains = |at: &Oid| -> Result<bool, Fault> {
            if at == tip {
                return Ok(true);
            }
            Ok(same_change::under(&self.git, &main, tip, |c| c == at).map_err(Fault)?.is_some())
        };
        let same = |at: &Oid| -> Result<bool, Fault> {
            if at == tip {
                return Ok(true);
            }
            let under = same_change::under(&self.git, &main, tip, |c| c == at).map_err(Fault)?;
            Ok(under.is_some() && same_change::same(&self.git, &main, at, tip).map_err(Fault)?)
        };
        let mut all = Vec::new();
        let mut asked_of_git = 0;
        'noes: for (seq, no) in noes.into_iter().rev() {
            let matches_tip = if read_first { contains(&no.tip)? } else { same(&no.tip)? };
            // Each asks git a few times, and the log holds every no ever said: a change comes back soon or not at all.
            let ask = !matches_tip && asked_of_git < NOES_COMPARED && counts(&no.by, &no.family, author, family);
            asked_of_git += usize::from(ask);
            let again = if ask { self.again(&main, seq, &no.tip, tip) } else { None };
            if !matches_tip && again.is_none() {
                continue;
            }
            let mut later: Vec<readers::ReadSeat> = Vec::new();
            for (yes, reader, at, words) in &yeses {
                // Of the same change made again, a yes on either of the two commits speaks.
                let clears = if again.is_some() {
                    *at > seq && !own(yes, &reader.1) && !own(&no.tip, &reader.1) && !own(tip, &reader.1) && !own_sticky(&reader.0, &reader.1) && (*yes == no.tip || yes == tip)
                } else if read_first {
                    *at > seq
                        && !own(yes, &reader.1)
                        && !own(&no.tip, &reader.1)
                        && !own(tip, &reader.1)
                        && !own_sticky(&reader.0, &reader.1)
                        && contains(yes)?
                        && (*yes == no.tip || *yes == *tip || history::holds(&self.git, yes, &no.tip).unwrap_or(false))
                } else {
                    *at > seq
                        && !own(yes, &reader.1)
                        && !own(&no.tip, &reader.1)
                        && !own(tip, &reader.1)
                        && (*yes == no.tip || same(yes)?)
                };
                if clears {
                    later.push((reader.0.clone(), reader.1.clone(), *words));
                    if readers::takes_back(&no, author, family, &later) {
                        continue 'noes;
                    }
                }
            }
            let no_counts = if read_first {
                !own(&no.tip, &no.family)
                    && (counts(&no.by, &no.family, author, family)
                        || sticky.iter().any(|rf| counts(&no.by, &no.family, &rf.author, &rf.author_family)))
            } else {
                counts(&no.by, &no.family, author, family)
            };
            all.push(Held { seq, no, counts: no_counts, moved: again });
        }
        Ok(all)
    }

    /// [same_change::change_of], asked of git once for each commit: a commit does not change.
    fn change_of(&self, main: &Oid, commit: &Oid) -> Option<Arc<Vec<Vec<u8>>>> {
        if let Some(paths) = held(&self.changes).get(commit) {
            return Some(Arc::clone(paths));
        }
        let paths = Arc::new(same_change::change_of(&self.git, main, commit).ok()?);
        let mut kept = held(&self.changes);
        if kept.len() >= PARTS_CACHE_MAX {
            kept.clear();
        }
        kept.insert(commit.clone(), Arc::clone(&paths));
        Some(paths)
    }

    /// Whether `tip` hands in once more the change that the no of row `seq` was said of on `read`. Then: whether main has changed
    /// a file of it since that row, as far as the landings tell. None also where git does not answer: that refuses nothing.
    fn again(&self, main: &Oid, seq: u64, read: &Oid, tip: &Oid) -> Option<bool> {
        let paths = self.change_of(main, read)?;
        // A commit that touches one file more or less is another change, and that is known before any file is read.
        if paths.is_empty() || paths != self.change_of(main, tip)? || !same_change::read_alike(&self.git, read, tip, &paths).ok()? {
            return None;
        }
        let rows = self.others.log.after(0, usize::MAX).ok()?;
        let then = rows.iter().rev().filter(|e| e.seq < seq).find_map(|e| match &e.event {
            Event::Landed(l) => Some(l.place.commit.clone()),
            _ => None,
        });
        let then = match then {
            Some(then) => then,
            None => Oid::try_from(self.git.git(&["merge-base", main.as_str(), read.as_str()]).ok()?).ok()?,
        };
        same_change::differ(&self.git, &then, main, &paths).ok()
    }

    /// Who has read this commit and counts for the change `c` (and every active sticky `--read-first` on it).
    /// Whoever is of a family that handed that commit in does not: it is of that family too, whoever hands it in now.
    fn readers(&self, at: &Oid, c: &Change, sticky: &[book::StickyReadFirst]) -> Vec<Reader> {
        let book = self.book();
        let own = |target: &Oid, family: &str| {
            family != PERSON
                && book.asked_by(target, |asked| if is_unknown(asked) { !is_unknown(&c.author_family) } else { !is_other(family, asked) })
        };
        let counts_sticky = |by: &str, family: &str, read_seq: u64| {
            sticky.iter().all(|rf| {
                (!rf.is_from_undo() || read_seq > rf.seq)
                    && counts(by, family, &rf.author, &rf.author_family)
                    && !own(&rf.tip, family)
            })
        };
        let of = book.reads.iter().filter(|(tip, by, family, seq, _)| {
            tip == at && counts(by, family, &c.author, &c.author_family) && !own(at, family) && counts_sticky(by, family, *seq)
        });
        of.map(|(_, by, family, _, _)| (by.clone(), family.clone())).collect()
    }

    fn read_log(&self) -> Result<(), Fault> {
        let mut book = self.book.write().unwrap_or_else(PoisonError::into_inner);
        let new = self.others.log.after(book.read_to(), usize::MAX)?;
        book.read(new);
        Ok(())
    }

    /// Writes the row of every commit main took up to this one.
    fn catch_up(&self, to: &Oid) -> Result<(), Fault> {
        let mut main = held(&self.main);
        if self.book().at(to).is_some() {
            return Ok(());
        }
        for c in history::since(&self.git, &main, to).map_err(Fault)? {
            self.write_down(&c)?;
            *main = c.place.commit;
        }
        drop(main);
        self.remember(to)
    }

    /// See [squash::remember]. Under the lock of main's rows, so that no graft is made twice at once.
    fn remember(&self, head: &Oid) -> Result<(), Fault> {
        if !self.git.squash {
            return Ok(());
        }
        let _one = held(&self.main);
        squash::remember(&self.git, head).map_err(Fault)
    }

    fn write_down(&self, c: &history::Commit) -> Result<(), Fault> {
        let own = self.own(c).map_err(Fault)?;
        let (change, author, asked_at_ms, undoes) = match own.or_else(|| Record::read(c)) {
            Some(r) => (r.change, r.author, r.asked_at_ms, r.undoes),
            None => (ChangeId(c.place.commit.to_string()), c.author.clone(), c.at_ms, None),
        };
        let made = held(&self.made).get(&c.place.commit).cloned();
        let made = match made {
            Some(made) => made,
            None => {
                let paths = self.git.between(&c.place.parent, &c.place.commit).map_err(Fault)?;
                let touched = self.by_paths(paths, self.parts_at(&c.place.commit)?.as_ref(), &c.place);
                let (chosen, none_owed) = self.choose(&c.place, &touched);
                let unread = undoes.is_none() && !touched.dangers.is_empty() && !self.was_read(&change, &c.place.commit);
                Made { touched, chosen, none_owed, waited: vec![], reader_ms: 0, unread, could_not_tell: vec![], tip: None, looked_at: None }
            }
        };
        let out = undoes.is_some();
        let Made { touched, chosen, none_owed, waited, reader_ms, unread, could_not_tell, tip, looked_at } = made;
        let none_owed = none_owed.filter(|_| chosen.is_empty());
        let lines = self.git.line_counts(&c.place);
        let mut chosen = chosen;
        self.drop_deleted(&c.place, &mut chosen);
        let landed = Landed { change, author, place: c.place.clone(), touched, chosen, none_owed, asked_at_ms, waited, undoes, unread, lines, reader_ms, looked_at }.kept();
        let ask_read = landed.unread && !out && !landed.touched.dangers.is_empty();
        let ask_line = ask_read.then(|| words::say_flagged_ask(&landed));
        let cant_tell_line = (!out && !could_not_tell.is_empty()).then(|| {
            let tip = tip.as_ref().unwrap_or(&landed.place.commit);
            words::say_could_not_tell(&landed.change, tip, &could_not_tell)
        });
        self.append(Event::Landed(landed))?;
        if let Some(did) = ask_line {
            self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })?;
        }
        if let Some(did) = cant_tell_line {
            self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })?;
        }
        held(&self.made).remove(&c.place.commit);
        if out { self.tell_out(c) } else { Ok(()) }
    }

    /// Takes out of `chosen` the Rust tests that this very landing removed: nothing runs them behind it, and nobody is
    /// told to. A name is gone where a line of the landing took its `fn` away and no Rust file of the landed tree has one.
    fn drop_deleted(&self, place: &Place, chosen: &mut Vec<TestId>) {
        if chosen.is_empty() {
            return;
        }
        // fail-open-allow: a diff that does not come drops no test
        let diff = self.git.git(&["diff", "--unified=0", "--no-ext-diff", "--no-color", place.parent.as_str(), place.commit.as_str(), "--", "*.rs"]).unwrap_or_default();
        let named = |sign: char| -> BTreeSet<&str> { diff.lines().filter_map(|l| l.strip_prefix(sign)?.split_once("fn ")?.1.split(['(', '<']).next()).collect() };
        // One that a line of it writes again stands: it was moved, or its first line was changed.
        let taken = &named('-') - &named('+');
        chosen.retain(|t| {
            let [.., name] = <[String; 3]>::from(t.clone());
            let leaf = name.rsplit("::").next().unwrap_or(&name);
            // In any file: a test can stand in one that its crate takes in from elsewhere. A look that failed found nothing out.
            let gone = || self.git.git(&["grep", "-q", "-E", &format!("fn +{leaf}[(<]"), place.commit.as_str(), "--", "*.rs"]).is_err_and(|why| why.contains("exit status: 1:"));
            !(taken.contains(leaf) && gone())
        });
    }

    /// Whether enough readers of another family have already read this change's tip or landed commit.
    /// Until when `c` is not pushed, so that its reader's no comes first ([Project::reader_wait_ms]). None: it goes now.
    fn reader_until(&self, c: &Change) -> Option<u64> {
        let ms = self.project.reader_ms(&c.author)?;
        let until = c.asked_at_ms.saturating_add(ms);
        if self.now() >= until {
            return None;
        }
        // fail-open-allow: a log that does not read names nobody, and then it waits its time
        drop(self.read_log());
        let book = self.book();
        let answered = book.reads.iter().any(|(tip, by, family, _, _)| *tip == c.tip && readers::answers(by, family, c))
            || book.nos.iter().any(|(_, no)| no.tip == c.tip && readers::answers(&no.by, &no.family, c))
            || book.not_mine.iter().any(|nm| nm.tip == c.tip && readers::answers(&nm.by, &nm.family, c));
        (!answered).then_some(until)
    }

    fn was_read(&self, change: &ChangeId, commit: &Oid) -> bool {
        let book = self.book();
        let Some((tip, author, family)) = book.handed.get(change) else { return false };
        let readers: Vec<Reader> = book
            .reads
            .iter()
            .filter(|(t, by, f, _, _)| (t == tip || t == commit) && counts(by, f, author, family))
            .map(|(_, by, f, _, _)| (by.clone(), f.clone()))
            .collect();
        enough(author, family, &readers)
    }

    /// The rows by which the authors hear that their changes are out: those that were in only through this one, then its own.
    fn tell_out(&self, c: &history::Commit) -> Result<(), Fault> {
        match Record::read(c) {
            Some(Record { undoes: Some(change), because: Some(because), reds, read_first, by_heads, .. }) => {
                let with = self.book().went_with(&change, &c.place.commit);
                for other in with {
                    let why = format!("it was in only through {}, which went out {because}; enter it again as it is, and it lands by itself", change.0);
                    self.append(Event::TakenOut { change: other, commit: c.place.commit.clone(), because: Because::Word { by: FALL_WORD.into(), why }, reds: vec![] })?;
                }
                let untold = self.book().untold.contains_key(&c.place.commit);
                if untold {
                    if matches!(&because, Because::Word { by, .. } if !is_own_word(by)) {
                        let (tip, landed_commit, author, family) = {
                            let book = self.book();
                            let stay = book
                                .stays(&change)
                                .find(|s| s.out.as_ref().is_some_and(|o| o.place.commit == c.place.commit))
                                .or_else(|| book.stays(&change).next_back());
                            let landed_commit = stay.map(|s| s.landed.place.commit.clone());
                            if let Some((tip, author, family)) = book.handed.get(&change) {
                                (tip.clone(), landed_commit, author.clone(), family.clone())
                            } else if let Some((_, entered)) = held(&self.entered).get(&change) {
                                (entered.tip.clone(), landed_commit, entered.author.clone(), entered.author_family.clone())
                            } else {
                                let base_commit = landed_commit.clone().unwrap_or_else(|| c.place.commit.clone());
                                let author = stay.map(|s| s.landed.author.clone()).unwrap_or_else(|| c.author.clone());
                                let tip = self
                                    .git
                                    .git(&["rev-parse", "--verify", &format!("{base_commit}^2")])
                                    .ok()
                                    .and_then(|s| Oid::try_from(s.trim().to_owned()).ok())
                                    .unwrap_or(base_commit);
                                let family = self.project.family_of(&author, crate::readers::UNKNOWN);
                                (tip, landed_commit, author, family)
                            }
                        };
                        let family = if is_unknown(&family) { self.project.family_of(&author, &family) } else { family };
                        let mut tips = vec![&tip];
                        if let Some(ref lc) = landed_commit {
                            if *lc != tip {
                                tips.push(lc);
                            }
                        }
                        let branch = branch_of(&change).to_owned();
                        let should_stick = read_first || self.book().no_stands_on(&tips, &author, &family).is_some();
                        if should_stick && !self.book().has_read_first(&branch, &tip, Some(&c.place.commit)) {
                            let rf = words::ReadFirstAsked { branch, tip, author, family, undo: Some(c.place.commit.clone()) };
                            self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_read_first_asked(&rf), ended: None })?;
                        }
                    }
                    if by_heads {
                        let did = crate::take_out::heads_marker(&c.place.commit);
                        self.append(Event::Beat { tally: None, part: crate::watch::TAKE_OUT.into(), round: 0, did, ended: None })?;
                    }
                    self.append(Event::TakenOut { change, commit: c.place.commit.clone(), because, reds })
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn choice(&self, place: &Place, touched: &Touched) -> Choice {
        self.others.choose.choose(place, touched, &self.book().past, self.project.chosen_core_ms)
    }

    fn choose(&self, place: &Place, touched: &Touched) -> (Vec<TestId>, Option<NoneOwed>) {
        let choice = self.choice(place, touched);
        (choice.tests.into_iter().map(|p| p.test).collect(), choice.none_owed)
    }

    /// Writes one owner/room `NO_ANSWER_TWICE` beat when `test` has said it cannot tell twice in a row without an
    /// intervening pass or fail. Serialized so concurrent guarded checks emit at most once per streak.
    fn tell_cannot_tell(&self, test: &TestId, proof: &Proof) -> Result<(), Fault> {
        let _guard = held(&self.cannot_tell_lock);
        self.read_log()?;
        // One look for both: a second one while the first is held waits for ever where somebody wants to write between them.
        let owed = {
            let book = self.book();
            book.cannot_tell_streak(test) >= 2 && !book.cannot_tell_told(test)
        };
        if owed {
            let none = words::no_answer_of(std::iter::once(test), 1, proof);
            self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no_answer(&none), ended: None })?;
        }
        Ok(())
    }

    /// The project's command runs in the store, with {commit} filled in, and checks nothing out.
    fn parts_at(&self, commit: &Oid) -> Result<Arc<Parts>, Fault> {
        let mut words = self.project.parts.iter().map(|w| w.replace("{commit}", commit.as_str()));
        let Some(program) = words.next() else {
            let mut cache = held(&self.parts);
            return Ok(cache.whole.get_or_insert_with(|| Arc::new(Parts::whole())).clone());
        };
        if let Some(parts) = held(&self.parts).by_commit.get(commit).cloned() {
            return Ok(parts);
        }
        let out = self.git.project(&program, words).map_err(|e| Fault(format!("the project's parts command: {e}")))?;
        {
            let mut cache = held(&self.parts);
            if let Some(parts) = cache.by_text.get(&out).cloned() {
                cache.insert_commit(commit.clone(), parts.clone());
                return Ok(parts);
            }
        }
        let parsed = Arc::new(Parts::read(&String::from_utf8_lossy(&out))?);
        let mut cache = held(&self.parts);
        let parts = if let Some(existing) = cache.by_text.get(&out).cloned() {
            existing
        } else {
            if cache.by_text.len() >= PARTS_TEXT_MAX {
                cache.by_text.clear();
            }
            cache.by_text.insert(out, parsed.clone());
            parsed
        };
        cache.insert_commit(commit.clone(), parts.clone());
        Ok(parts)
    }

    /// The type check that this commit would owe as a change of its own: of its merge onto main as it is now, and of the parts it
    /// touches. For a look that lands nothing. Err: why there is none.
    pub fn to_try(&self, tip: &Oid) -> Result<Ask, String> {
        let head = self.git.head()?;
        let merged = match self.git.merge(&head, &Take { tip: tip.clone(), over: None, joins_history: false, message: format!("a try of {tip}") }) {
            Merge::Clean(merged) => merged,
            Merge::AlreadyIn => return Err(format!("main at {head} has all of it")),
            Merge::Conflict(clashes) => return Err(format!("it does not fit main at {head}: {}", clashes.keys().cloned().collect::<Vec<_>>().join(" "))),
            Merge::Unknown(why) => return Err(why),
        };
        let parts = self.parts_at(&merged.place.commit).map_err(|why| why.0)?.touched(&merged.paths);
        if self.project.types.is_empty() || !parts::built(&parts) {
            return Err(format!("{} builds nothing from the files it changes", self.project.name));
        }
        Ok(Ask { check: Check::Types(parts.into()), place: merged.place, why: For::Try, change: None, wall_ms: self.limits.check_ms })
    }

    /// By its paths and by what the project's judge says of its lines.
    fn touched(&self, paths: BTreeSet<String>, parts: &Parts, at: &Place) -> Touched {
        let mut touched = self.by_paths(paths, parts, at);
        touched.add_judged(&self.judge(at));
        touched
    }

    /// Where its answer is kept: it is asked once of a commit, by whoever needs it first.
    fn judged(&self, commit: &Oid) -> Arc<OnceLock<judge::Said>> {
        let mut all = held(&self.judged);
        if all.len() >= JUDGED_KEPT && !all.contains_key(commit) {
            all.clear();
        }
        all.entry(commit.clone()).or_default().clone()
    }

    fn judge(&self, at: &Place) -> judge::Said {
        if self.project.judge.is_empty() {
            return judge::Said::new();
        }
        self.judged(&at.commit)
            .get_or_init(|| {
                let known = held(&self.main).clone();
                let main = if at.parent == known { Ok(known) } else { self.git.head() };
                match main {
                    Ok(head) => judge::ask(&self.git, &self.project.judge, at, &head, std::time::Duration::from_millis(self.limits.check_ms)),
                    Err(why) => judge::Said::from([(Danger::Guard, format!("the project's judge did not run: {why}"))]),
                }
            })
            .clone()
    }

    fn by_paths(&self, paths: BTreeSet<String>, parts: &Parts, at: &Place) -> Touched {
        let mut danger_where = danger::why(&self.project.dangers, &paths);
        if let Some(door_path) = paths.iter().find(|p| danger::is_self_guard_path(p)) {
            danger_where.entry(Danger::Door).or_insert_with(|| door_path.clone());
        }
        if !danger_where.is_empty() {
            // A file that is new, gone or unread stays what its path makes it.
            let text = |commit: &Oid, path: &str| self.git.contents(&format!("{commit}:{path}"));
            let only_tests = |p: &str| p.ends_with(".rs") && matches!((text(&at.parent, p), text(&at.commit, p)), (Ok(a), Ok(b)) if danger::only_tests(&a, &b));
            let effective: BTreeSet<String> = paths.iter().filter(|p| !only_tests(p)).cloned().collect();
            danger_where = danger::why(&self.project.dangers, &effective);
            if let Some(door_path) = effective.iter().find(|p| danger::is_self_guard_path(p)) {
                danger_where.entry(Danger::Door).or_insert_with(|| door_path.clone());
            }
        }
        let dangers: BTreeSet<Danger> = danger_where.keys().copied().collect();
        Touched { parts: parts.touched(&paths).into(), paths: paths.into(), dangers, danger_where, unnamed: 0 }
    }

    /// The landings that brought a conflict: each one after which it is there and before which it was not.
    fn clash(&self, take: &Take, paths: &[String]) -> Result<Vec<ChangeId>, String> {
        let head = self.git.head()?;
        self.catch_up(&head).map_err(|e| e.0)?;
        let from = match &take.over {
            Some(over) => over.clone(),
            None => history::fork(&self.git, &head, &take.tip)?,
        };
        let (mut with, mut before) = (Vec::new(), false);
        for at in history::touching(&self.git, &from, &head, paths, self.limits.names)? {
            let now = self.git.conflicts(&at, take);
            if now && !before {
                with.push(self.book().at(&at).map_or_else(|| ChangeId(at.to_string()), |s| s.landed.change.clone()));
            }
            before = now;
        }
        Ok(with)
    }

    /// The landing that holds this change: the one that brought its tip or a commit of its own line. None: no landing has a
    /// commit of it, and it brings nothing that main lacks. An undo that main has already is told the newest head. Only a
    /// landing that stands is answered with. The inner error: its own went out, by this commit, and it merged that.
    fn already(&self, w: &Way, tip: &Oid) -> Result<Result<Option<Landed>, Oid>, String> {
        let head = self.git.head()?;
        self.catch_up(&head).map_err(|e| e.0)?;
        if w.change.is_some() {
            let on_main = history::holds(&self.git, &head, tip)?;
            let brought = if on_main { history::brought(&self.git, &head, tip)? } else { None };
            // One that went out and came back is on main by its last landing.
            // The book is let go before took_out, which reads it itself.
            let (by, side, at_tip) = {
                let book = self.book();
                // Asked of the landing that first brought it: after one that went out and came back, its last one stands elsewhere.
                let side = brought.as_ref().and_then(|c| book.at(c)).is_some_and(|s| s.landed.place.parent != *tip);
                let stands = |c: Oid| book.stays(&book.at(&c)?.landed.change).next_back().filter(|s| s.out.is_none()).map(|s| Landed::clone(&s.landed));
                (brought.and_then(stands), side, on_main.then(|| stands(tip.clone())).flatten())
            };
            // A landing that took this commit in from the side has all of it. One that only stands on it, on main's own line, does not.
            if let Some(landed) = by.as_ref().filter(|_| side) {
                return Ok(Ok(Some(landed.clone())));
            }
            // Its own landing is out again, and it merged the take-out: it brings nothing, and main has none of it. Asked before
            // main's own line is, for one fast forwarded onto main would else be in through whatever stands there.
            if let Some(out) = self.took_out(&head, branch_of(&w.record.change), tip)? {
                return Ok(Err(out));
            }
            if let Some(landed) = at_tip.or(by) {
                return Ok(Ok(Some(landed)));
            }
        }
        let newest = || self.book().at(&head).map(|s| Landed::clone(&s.landed)).ok_or("the head has no row");
        if w.change.is_some() {
            // Its own row stands: it landed, and the process ended before it could say so, or main took it squashed.
            if let Some(own) = self.book().stays(&w.record.change).next_back().filter(|s| s.out.is_none()) {
                return Ok(Ok(Some(Landed::clone(&own.landed))));
            }
            // A pull request merged on its forge (e.g. squash- or rebase-merged by hand without our Land-Record line)
            // names its merge commit there; resolve it directly to the standing landing on main.
            let forge_by = match w.merged_by {
                Some(by) => Some(by.clone()),
                None => match w.request() {
                    Some(req) => match self.forge().map_err(|e| e.0)?.pull(req.number).map_err(|e| e.0)?.stands {
                        Stands::Merged(by) => Some(by),
                        _ => None,
                    },
                    None => None,
                },
            };
            if let Some(by) = forge_by {
                let brought = history::holds(&self.git, &head, &by)?.then(|| history::brought(&self.git, &head, &by)).transpose()?.flatten();
                let book = self.book();
                let stands = |c: Oid| book.stays(&book.at(&c)?.landed.change).next_back().filter(|s| s.out.is_none());
                if let Some(stay) = [Some(by), brought].into_iter().flatten().find_map(stands) {
                    return Ok(Ok(Some(Landed::clone(&stay.landed))));
                }
            }
            // A merge of main on top of commits that came in by another landing: those are on its first-parent line.
            let line = self.git.git(&["rev-list", "--first-parent", "--parents", tip.as_str(), &format!("^{head}")])?;
            let Some(held) = line.lines().last().and_then(|l| l.split_whitespace().nth(1)) else { return Ok(Ok(history::holds(&self.git, &head, tip)?.then(newest).transpose()?)) };
            let held = Oid::try_from(held.to_owned())?;
            // One that main's own line has is where it forked from, and nothing of it.
            let brought = history::brought(&self.git, &head, &held)?;
            let standing = brought.and_then(|by| self.book().at(&by).filter(|s| s.out.is_none()).map(|s| Landed::clone(&s.landed)));
            return Ok(Ok(standing.filter(|l| l.place.parent != held)));
        }
        let (place, r) = (newest()?.place, w.record);
        Ok(Ok(Some(Landed { undoes: r.undoes.clone(), ..Landed::plain(r.change.clone(), r.author.clone(), place, r.asked_at_ms) })))
    }

    /// Writes down that a change is on main through this landing of another one. False: that one is out again by now.
    fn in_through(&self, c: &Change, l: &Landed) -> Result<bool, Fault> {
        // Rows of take-outs are written under the same lock, so the one that takes it out reads this row or is read here.
        let _main = held(&self.main);
        if self.book().at(&l.place.commit).is_none_or(|s| s.out.is_some()) {
            return Ok(false);
        }
        let through = Some(Through { change: l.change.clone(), commit: l.place.commit.clone() });
        self.append(Event::Asked(Change { through, ..c.clone() }))?;
        Ok(true)
    }

    /// The log can trail the line: count parents already queued for the same push against the limit too.
    fn flow_head(&self, head: &Oid) -> Result<Option<Oid>, String> {
        let bound = self.limits.red_flows;
        let good = {
            let book = self.book();
            let Some(good) = book.builds.flows(self.now(), bound) else { return Ok(None) };
            if book.at(head).is_some() {
                return Ok(Some(good.place.commit.clone()));
            }
            good.place.commit.clone()
        };
        let count = self.git.git(&["rev-list", "--first-parent", "--count", &format!("{good}..{head}")])?;
        let n = count.trim().parse::<usize>().map_err(|e| format!("cannot count landings after {good}: {e}"))?;
        Ok((n < bound.landings).then_some(good))
    }

    /// The head that a change is checked on while these parts do not build on main: the last that did, with the change merged
    /// onto it. None: main builds them, that is over ([RedFlows]), or the change needs main as it is: it holds commits of main
    /// newer than that head, or does not merge there cleanly.
    fn on_built(&self, take: &Take, head: &Oid, parts: &BTreeSet<String>) -> Result<Option<Place>, Fault> {
        if self.project.joined != Joined::Behind || !self.book().builds.red_in(parts) {
            return Ok(None);
        }
        let Some(good) = self.flow_head(head).map_err(Fault)? else { return Ok(None) };
        let holds = |commit: &Oid| history::holds(&self.git, &good, commit).map_err(Fault);
        if !holds(&history::fork(&self.git, head, &take.tip).map_err(Fault)?)? || !take.over.as_ref().map_or(Ok(true), holds)? {
            return Ok(None);
        }
        Ok(match self.git.merge(&good, take) {
            Merge::Clean(m) if m.stale.is_empty() => Some(m.place),
            _ => None,
        })
    }

    /// Whether a change is red only because main under it does not build. Then it comes back: at once, where it can be checked
    /// on the last head that did (`at_once`, asked for once), else when main builds again.
    fn others_fault(&self, red: &Proof, take: &Take, at_once: &mut bool) -> Result<bool, Fault> {
        let Check::Types(parts) = &red.check else { return Ok(false) };
        if !self.main_is_red(red)? {
            return Ok(false);
        }
        if *at_once && self.on_built(take, &red.place.parent, parts)?.is_some() {
            *at_once = false;
            return Ok(true);
        }
        let until = self.now().saturating_add(self.limits.check_ms);
        while self.now() < until {
            self.read_log()?;
            if !self.book().builds.red_in(parts) {
                return Ok(true);
            }
            std::thread::sleep(MENDED);
        }
        Err(Fault(format!("main does not build at {} and nobody has mended it in {} ms", red.place.parent, self.limits.check_ms)))
    }

    /// What a passed look names of files put back to an older main goes into the log, for the change's author and its reader
    /// ([words::put_back]). What a room printed is a small file here; only for an ordinary job is a log fetched.
    fn note_put_back(&self, ask: &Ask, said: &Proof) -> Result<(), Fault> {
        let Some(change) = ask.change.as_ref().filter(|_| said.check == Check::Secrets && said.answer == Answer::Passed) else { return Ok(()) };
        let Some(tip) = self.book().handed.get(change).map(|(tip, ..)| tip.clone()) else { return Ok(()) };
        let Some(did) = self.others.run.words(said).and_then(|printed| words::say_put_back(change, &tip, &printed)) else { return Ok(()) };
        self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })
    }

    /// What a red type check is worth: nobody is told of a red before another box says red too. Is it green there, that counts.
    /// Is there no other box, it is no answer.
    fn sure(&self, ask: &Ask, red: Proof) -> Result<Proof, Fault> {
        if red.answer != Answer::Failed || !matches!(ask.check, Check::Types(_)) || self.others.run.one_place() {
            return Ok(red);
        }
        use crate::take_out::box_of;
        let missing = || Answer::NotAnswered(format!("red on {} in job {}, and no second box says so", red.runner, red.job));
        let Some(first) = box_of(&red.runner) else { return Ok(Proof { answer: missing(), ..red }) };
        let again = self.others.run.run_but(std::slice::from_ref(ask), &[first.to_owned()].into());
        let Some(mut said) = again.into_iter().find(|p| p.check == ask.check && p.place == ask.place) else {
            return Ok(Proof { answer: missing(), ..red });
        };
        // A pass goes straight into the book, so check the box before recording it.
        if box_of(&said.runner).is_none_or(|second| second == first) {
            said.answer = missing();
        }
        self.append(Event::Answered(said.clone()))?;
        Ok(said)
    }

    /// Whether main under this red does not build either. It is asked when nobody knows.
    fn main_is_red(&self, red: &Proof) -> Result<bool, Fault> {
        if self.project.joined != Joined::Behind || !matches!(red.check, Check::Types(_)) {
            return Ok(false);
        }
        // Not on main: what was checked under it is of those that passed with it, so that built.
        let head = self.git.head().map_err(Fault)?;
        if !history::holds(&self.git, &head, &red.place.parent).map_err(Fault)? {
            return Ok(false);
        }
        self.catch_up(&red.place.parent)?;
        self.read_log()?;
        let under = self.book().at(&red.place.parent).map(|s| s.landed.place.clone()).ok_or_else(|| Fault(format!("{} is main and has no row", red.place.parent)))?;
        if self.book().builds.good(&under.commit) {
            return Ok(false);
        }
        let ask = Ask { check: red.check.clone(), place: under, why: For::Door, change: None, wall_ms: self.limits.check_ms };
        // The log holds individual answers, not a verdict. A matching red saves only the first run.
        let matches = |p: &Proof| p.check == ask.check && p.place == ask.place;
        let prior = self.book().builds.said(&ask.place.commit).filter(|p| matches(p) && p.answer == Answer::Failed && crate::take_out::box_of(&p.runner).is_some()).cloned();
        let said = if let Some(prior) = prior {
            prior
        } else {
            let Some(said) = self.others.run.run(std::slice::from_ref(&ask)).into_iter().find(matches) else {
                return Err(Fault("nobody says whether main builds".into()));
            };
            self.append(Event::Answered(said.clone()))?;
            said
        };
        match self.sure(&ask, said)?.answer {
            Answer::Passed => Ok(false),
            Answer::Failed => Ok(true),
            Answer::NotAnswered(why) => Err(Fault(format!("nobody says whether main builds: {why}"))),
        }
    }

    /// Whether an in-flight put-back of `change` has been superseded: the change is already back on main
    /// (in the log or in commits up to `head`), was asked again after `guard.out`, or entered directly via `Door::enter`.
    fn reenter_superseded(&self, change: &ChangeId, head: &Oid, guard: &ReenterGuard) -> Result<bool, Fault> {
        self.read_log()?;
        if self.book().stays(change).next_back().is_some_and(|s| s.out.is_none()) {
            return Ok(true);
        }
        if self.book().asked_since(change, &guard.out) {
            return Ok(true);
        }
        if held(&self.entered).get(change).is_some_and(|(seq, _)| *seq != guard.entered_seq) {
            return Ok(true);
        }
        let known = held(&self.main).clone();
        if *head != known {
            for commit in history::commits(&self.git, &[&format!("{known}..{head}")]).map_err(Fault)? {
                if Record::read(&commit).is_some_and(|r| r.undoes.is_none() && r.change == *change) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// A `Way` of `record` and `take` with every field but those a caller names at its default.
    fn way<'w>(&'w self, record: &'w Record, change: Option<&'w Change>, take: &'w Take, merged_by: Option<&'w Oid>, reenter: Option<&'w ReenterGuard>) -> Way<'w> {
        Way { door: self, record, change, take, merged_by, reenter, place: Mutex::default(), way: Mutex::default(), at: Mutex::default(), own_ms: AtomicU64::default(), read_as: Mutex::default(), read_as_beat: AtomicBool::default(), back: OnceLock::new(), proof_asked: AtomicBool::default(), cure: None }
    }

    /// `c` merged onto main as it stands now, what it touches and the record a `Way` of it takes, or None where it does not
    /// merge clean or is stale.
    fn merged_now(&self, c: &Change) -> Result<Option<(Take, Merged, Touched, Record)>, Fault> {
        self.read_log()?;
        let head = self.git.head().map_err(Fault)?;
        self.catch_up(&head)?;
        let Over::Ready { base: over, .. } = self.over(c).map_err(Fault)? else { return Ok(None) };
        let take = Take { tip: c.tip.clone(), over, joins_history: true, message: String::new() };
        let Merge::Clean(merged) = self.git.merge(&head, &take) else { return Ok(None) };
        if !merged.stale.is_empty() {
            return Ok(None);
        }
        let parts = self.parts_at(&merged.place.commit)?;
        let touched = self.by_paths(merged.paths.clone(), &parts, &merged.place);
        let record = Record { change: c.id.clone(), author: c.author.clone(), asked_at_ms: c.asked_at_ms, undoes: None, because: None, reds: vec![], over: take.over.clone(), family: None, yes: None, read_first: false, by_heads: false };
        Ok(Some((take, merged, touched, record)))
    }

    /// What main took after `from` up to `to`, but not what was taken out of it.
    fn since_red(&self, from: &Oid, to: &Oid) -> Result<Vec<Since>, String> {
        let mut since = Vec::new();
        for c in history::commits(&self.git, &["--first-parent", &format!("{from}..{to}")])? {
            let record = Record::read(&c);
            if record.as_ref().is_some_and(|r| r.undoes.is_some()) {
                continue;
            }
            let paths = self.git.between(&c.place.parent, &c.place.commit)?;
            since.push(Since { change: record.as_ref().map(|r| r.change.clone()), commit: c.place.commit, paths: paths.into(), author: record.as_ref().map(|r| r.author.clone()) });
        }
        Ok(since)
    }

    fn put(&self, record: &Record, take: &Take, change: Option<&Change>, merged_by: Option<&Oid>, reenter: Option<&ReenterGuard>, cure: Option<&Cure>) -> Result<PutEnd, Fault> {
        // Before any check runs for nothing; the push asks once more.
        if let Some(words) = self.git.kept().map_err(Fault)? {
            return Ok(PutEnd::Entered(Entered::Refused(Refusal::NotAllowed(words))));
        }
        if let Some(why) = self.waits_for_sight(Some((&record.change, &take.tip))) {
            self.tried(NOT_IN, &format!("{}: {why}", record.change.0))?;
            return Err(Fault(why));
        }
        let way = Way { cure, ..self.way(record, change, take, merged_by, reenter) };
        let went = self.git.enter(take, &way);
        self.say_pushes();
        held(&self.stand).remove(&record.change);
        held(&self.ready).remove(&record.change);
        let mut at = held(&way.at);
        let merged = match went {
            Went::In { merged, lost, behind } => {
                if lost > 0 || behind.ms > 0 {
                    if let Some(made) = held(&self.made).get_mut(&merged.place.commit) {
                        let ms = self.now().saturating_sub(at.at_ms) + behind.ms.saturating_sub(behind.after_pass_ms);
                        wait(&mut made.waited, WaitedOn::Swap, ms);
                        if let Some(w) = made.waited.iter_mut().find(|w| w.on == WaitedOn::Swap) {
                            w.take_out_ms = behind.take_out_ms.min(w.ms);
                        }
                    }
                }
                merged
            }
            Went::Unknown(why) => {
                if at.superseded {
                    if let Some((m, _)) = &at.passed {
                        held(&self.made).remove(&m.place.commit);
                    }
                    return Ok(PutEnd::Superseded);
                }
                if only_blind(&why) {
                    if let Some((m, _)) = &at.passed {
                        held(&self.made).remove(&m.place.commit);
                    }
                    return Err(self.waits_blind(record, take, &why)?);
                }
                // Main may hold it all the same. Then its row is written with the next one, and with what we know of it.
                // Its author hears why; the row is for whoever watches, since the next one may fare no better.
                if at.passed.is_some() {
                    self.tried(NOT_IN, &format!("{}: {why}", record.change.0))?;
                }
                return Err(Fault(why));
            }
            ended => {
                if let Some((m, _)) = &at.passed {
                    held(&self.made).remove(&m.place.commit);
                }
                if at.superseded
                    || reenter.is_some_and(|g| self.git.head().map_err(Fault).and_then(|h| self.reenter_superseded(&record.change, &h, g)).unwrap_or(false))
                {
                    return Ok(PutEnd::Superseded);
                }
                // The project's hook can refuse every push as well as one: main takes nothing either way.
                if let (Went::Refused(words), true) = (&ended, at.passed.is_some()) {
                    self.tried(NOT_IN, &format!("{}: {words}", record.change.0))?;
                }
                return match ended {
                    Went::Conflict(mut words) => {
                        way.back_unmerged();
                        let paths: Vec<String> = words.keys().cloned().collect();
                        words.retain(|_, said| !said.is_empty());
                        Ok(PutEnd::Entered(Entered::Refused(Refusal::Conflict { with: self.clash(take, &paths).map_err(Fault)?, paths, words })))
                    }
                    Went::Refused(words) if words.starts_with(words::KEPT) => Ok(PutEnd::Entered(Entered::Refused(Refusal::NotAllowed(words)))),
                    Went::Refused(words) => Ok(PutEnd::Entered(Entered::Refused(Refusal::Hook(words)))),
                    Went::AlreadyIn => Ok(PutEnd::Entered(match self.already(&way, &take.tip).map_err(Fault)? {
                        Ok(Some(landed)) => Entered::Landed(Box::new(landed)),
                        Ok(None) => Entered::Refused(Refusal::NotAllowed(words::NOTHING.into())),
                        Err(out) => Entered::Refused(Refusal::NotAllowed(words::say_taken_back(&out))),
                    })),
                    _ => Ok(PutEnd::Entered(Entered::Refused(at.refused.take().ok_or_else(|| Fault("refused without a reason".into()))?))),
                };
            }
        };
        self.catch_up(&merged.place.commit)?;
        let landed = self.book().at(&merged.place.commit).map(|s| Landed::clone(&s.landed)).ok_or_else(|| Fault(format!("{} is on main and has no row", merged.place.commit)))?;
        Ok(PutEnd::Entered(Entered::Landed(Box::new(landed))))
    }

    /// What a change that was taken out is merged over when it comes back: the fork from the head it first landed on, plus
    /// the take-out commit(s) on main whose removal it undoes. Not when its author already built on the commit that took it out.
    /// A tip that took main in between, and so holds the landing, forked later: from there, without the landing.
    fn over(&self, c: &Change) -> Result<Over, String> {
        let head = held(&self.main).clone();
        let mut stays: Vec<Stay> = self.book().stays(&c.id).cloned().collect();
        if stays.is_empty() && history::holds(&self.git, &head, &c.tip)? {
            let brought = history::brought(&self.git, &head, &c.tip)?;
            stays.extend(brought.and_then(|b| self.book().at(&b).cloned()));
        }
        if stays.last().is_none_or(|s| s.out.is_none()) {
            stays.clear();
        }
        let mut gone = Vec::new();
        for stay in stays {
            let Some(out) = &stay.out else { continue };
            if !history::holds(&self.git, &c.tip, &out.place.commit)? {
                gone.push(stay);
            }
        }
        // Newer commits of its branch can be on main while older ones went out.
        let branch = branch_of(&c.id);
        gone.extend(self.lost(branch, &c.tip)?.into_iter().map(|o| o.stay));
        gone.extend(self.fell(branch, &c.tip)?.map(|(_, stay)| stay));
        let mut over: Option<Oid> = None;
        let (mut reverts, mut inside): (Vec<Oid>, Vec<Oid>) = (Vec::new(), Vec::new());
        for stay in gone {
            if let Some(out) = &stay.out {
                if !reverts.contains(&out.place.commit) {
                    reverts.push(out.place.commit.clone());
                }
            }
            let place = &stay.landed.place;
            let from = self.root(&stay, &c.tip)?;
            if match &over { None => true, Some(o) => history::holds(&self.git, o, &from)? } {
                over = Some(from);
            }
            if history::holds(&self.git, &c.tip, &place.commit)? {
                inside.push(place.commit.clone());
            }
        }
        let first = over.clone();
        if !inside.is_empty() {
            // On main's first-parent line every landing the tip holds precedes every one it lacks.
            let fork = history::line_fork(&self.git, &head, &c.tip)?;
            let landed: Vec<_> = self.book().outs().filter(|s| inside.contains(&s.landed.place.commit)).map(|s| s.landed.clone()).collect();
            let landed: Vec<&Landed> = landed.iter().map(|l| &**l).collect();
            // The author can also have merged back the sibling that brought their cure.
            // If that sibling went out too, neither restoring it all nor leaving it all out is safe.
            let shared = history::line_fork(&self.git, &c.tip, &fork)?;
            if self.book().at(&shared).is_none() {
                let by = history::brought(&self.git, &fork, &shared)?.filter(|by| !inside.contains(by));
                let carrier = by.and_then(|id| self.book().at(&id).cloned());
                if let Some(Stay { landed: other, out: Some(out) }) = carrier {
                    if !history::holds(&self.git, &fork, &out.place.commit)? {
                        return Ok(Over::Clash(other.touched.paths.iter().cloned().collect()));
                    }
                }
            }
            let without = self.git.place(&fork).and_then(|at| self.git.without(&at, &landed)).map_err(|e| e.0)?;
            match without {
                take_out::Made::Place(at) => over = Some(at.commit),
                take_out::Made::Clash(paths) => return Ok(Over::Clash(paths)),
            }
        }
        Ok(Over::Ready { base: over, first, reverts })
    }

    /// What of this commit was not on main yet when that landing came, whatever it was merged over then.
    fn root(&self, stay: &Stay, tip: &Oid) -> Result<Oid, String> {
        let place = &stay.landed.place;
        let over = Record::read(&history::commit(&self.git, &place.commit)?).and_then(|r| r.over);
        history::fork(&self.git, over.as_ref().unwrap_or(&place.parent), tip)
    }

    /// The commits of this branch that its newest landing found on main already, by another change that is out of main: up to
    /// this one, and that change's landing. Nobody handed them in by themselves, so no row tells of them.
    fn fell(&self, branch: &str, tip: &Oid) -> Result<Option<(Oid, Stay)>, String> {
        if !self.book().any_out {
            return Ok(None);
        }
        let Some(landed) = self.book().newest(branch).cloned() else { return Ok(None) };
        let upto = history::fork(&self.git, &landed.place.parent, tip)?;
        if upto == *tip || self.book().at(&upto).is_some() {
            return Ok(None);
        }
        let Some(by) = history::brought(&self.git, &landed.place.parent, &upto)? else { return Ok(None) };
        let Some(stay) = self.book().at(&by).cloned() else { return Ok(None) };
        let Some(out) = stay.out.as_ref().filter(|_| stay.landed.place.parent != upto) else { return Ok(None) };
        let over = Record::read(&history::commit(&self.git, &landed.place.commit)?).and_then(|r| r.over);
        let taken = match &over { Some(o) => *o != upto && history::holds(&self.git, &upto, o)?, None => false };
        if taken || history::holds(&self.git, tip, &out.place.commit)? {
            return Ok(None);
        }
        // Main can have it again by another way.
        let (head, from) = (held(&self.main).clone(), self.root(&stay, tip)?);
        let whole = Take { tip: upto.clone(), over: Some(from), joins_history: false, message: String::new() };
        Ok((!matches!(self.git.merge(&head, &whole), Merge::AlreadyIn)).then_some((upto, stay)))
    }

    /// The commit that took this branch's own landing out of main, where this commit holds it and main still lacks the work.
    fn took_out(&self, head: &Oid, branch: &str, tip: &Oid) -> Result<Option<Oid>, String> {
        let Some(stay) = self.book().newest_gone(branch) else { return Ok(None) };
        let Some(out) = stay.out.as_ref() else { return Ok(None) };
        if !history::holds(&self.git, tip, &out.place.commit)? {
            return Ok(None);
        }
        // Main can have it again by another way: then what that landing added is in already.
        let place = &stay.landed.place;
        let whole = Take { tip: place.commit.clone(), over: Some(place.parent.clone()), joins_history: false, message: String::new() };
        Ok((!matches!(self.git.merge(head, &whole), Merge::AlreadyIn)).then(|| out.place.commit.clone()))
    }

    /// What went out of main of this branch and is in this commit, whose author has not built on the commit that took it out.
    fn lost(&self, branch: &str, tip: &Oid) -> Result<Vec<Lost>, String> {
        let mut lost = Vec::new();
        for o in self.book().lost(branch) {
            let Some(out) = &o.stay.out else { continue };
            let mut back = false;
            for came in &o.since {
                back = back || history::holds(&self.git, came, &o.tip)?;
            }
            if !back && history::holds(&self.git, tip, &o.tip)? && !history::holds(&self.git, tip, &out.place.commit)? {
                lost.push(o);
            }
        }
        Ok(lost)
    }

    /// What the push door REFUSES, this only names: the files are not taken back here, and no exit code changes. A file
    /// the lane's tip holds as main holds it is not named: a later commit of the lane may have taken main's version back,
    /// and then nothing is lost by the time this change enters. A take-out (revert) of a landing is no merge and says
    /// nothing. The half-reland case of fleet-demonc is a row of its own, not here.
    fn merge_drop(&self, c: &Change) -> Result<Option<Vec<(String, Oid)>>, Fault> {
        let main = held(&self.main).clone();
        // The merges of the lane that are not on main, oldest first.
        let merges = history::commits(&self.git, &["--first-parent", "--merges", &format!("{}..{}", main.as_str(), c.tip.as_str())]).map_err(Fault)?;
        // The files each merge set back, with the side that held them to name them by. Only the first DROP_SHOWN are named.
        let mut files: Vec<(String, Oid)> = Vec::new();
        for m in merges.iter().take(DROP_MERGES) {
            let parents = match self.git.parents(&m.place.commit) { Ok(p) if p.len() == 2 => p, _ => continue };
            // Which parent is main is read, never taken from its place. Exactly one on main is a merge of main; with neither
            // or with both, each side in turn is asked, as push_land_losses does.
            let (on1, on2) = (history::holds(&self.git, &main, &parents[0]), history::holds(&self.git, &main, &parents[1]));
            let sides: &[(&Oid, &Oid)] = match (on1, on2) {
                (Ok(true), Ok(false)) => &[(&parents[0], &parents[1])],
                (Ok(false), Ok(true)) => &[(&parents[1], &parents[0])],
                _ => &[(&parents[0], &parents[1]), (&parents[1], &parents[0])],
            };
            let base = match history::fork(&self.git, &parents[0], &parents[1]) { Ok(b) => b, Err(_) => continue };
            for (side, other) in sides {
                // The paths main changed since the fork, and the paths the lane changed since it. A path the lane itself
                // touched is the lane's own work, not main's.
                let (side_t, other_t) = match (self.git.between(&base, side), self.git.between(&base, other)) {
                    (Ok(s), Ok(o)) => (s, o),
                    _ => continue,
                };
                // What M holds against the side, as raw oids: where the two oids differ the merge did not keep the side's.
                let merged = match self.git.raw_diff_trees(side, &m.place.commit) { Ok(d) => d, Err(_) => continue };
                for path in side_t.iter().filter(|path| !other_t.contains(*path)) {
                    let Some(entry) = merged.get(path.as_bytes()) else { continue };
                    if entry[2] == entry[3] || files.iter().any(|(f, _)| f == path) {
                        continue;
                    }
                    files.push((path.clone(), (*side).clone()));
                }
            }
        }
        // A file the lane's TIP holds as main holds it is not lost: a later commit of the lane may have taken main's
        // version back, and then nothing was dropped by the time this change enters.
        let tip_t = self.git.between(&main, &c.tip).map_err(Fault)?;
        files.retain(|(file, _)| tip_t.contains(file));
        if files.is_empty() {
            return Ok(None);
        }
        Ok(Some(files))
    }

}

impl Door<'_> {
    /// The same for whoever has passed with the dangers `passed`.
    fn lost_by(&self, take_out: bool, passed: Option<&BTreeSet<Danger>>, next: &Merged, strange: bool, touched: impl FnOnce() -> Result<Touched, Fault>) -> Result<Option<&'static str>, Fault> {
        self.read_log()?;
        if self.project.joined != Joined::Behind || self.project.types.is_empty() || !next.stale.is_empty() {
            return Ok(Some("here a pass counts only where the others touched none of its parts"));
        }
        let touched = touched()?;
        // What it passed with was read. A danger that came by the new merge was not looked at, and it is asked again.
        let known = passed.is_some_and(|passed| touched.dangers.is_subset(passed));
        Ok(match take_out {
            false if !known => Some("with it the change touches a danger that it did not touch before"),
            _ if strange => Some("with it the change brings what no check of it has seen"),
            true => None,
            false if one_way(&touched) => Some("what migrates one way passes only on the very tree that goes in"),
            false if self.red_too_long(&touched.parts) => Some("there parts of it do not build, and that has gone on too long"),
            false => None,
        })
    }

    fn red_too_long(&self, parts: &BTreeSet<String>) -> bool {
        let book = self.book();
        book.builds.red_in(parts) && book.builds.flows(self.now(), self.limits.red_flows).is_none()
    }

    /// Writes down the pushes that nobody has written down yet. A row that is not written changes nothing, here and below.
    fn say_pushes(&self) {
        for p in self.git.take_pushes() {
            let at = |then: std::time::Instant| self.now().saturating_sub(u64::try_from(then.elapsed().as_millis()).unwrap_or(u64::MAX));
            let did = words::say_pushed(at(p.began), at(p.ended), p.changes, p.landed);
            let _ = self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None });
        }
    }

    /// Writes down a wait for the turn of another that was long.
    fn say_waited(&self, change: &ChangeId, who: &str, ms: u64) {
        if ms > LONG_TURN_MS {
            let did = words::say_waited(change, who, ms);
            let _ = self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None });
        }
    }

    /// Whether `theirs` touched a file that says what `Check::Secrets` asks: then what it said of a change before stands no more.
    /// Those are the project's `secrets_files`. One that names none has not said which they are, and each `Danger::Guard` path is one.
    pub(super) fn scan_changed(&self, theirs: &BTreeSet<String>) -> bool {
        let named = &self.project.secrets_files;
        !self.project.secrets.is_empty()
            && if named.is_empty() { danger::of(&self.project.dangers, theirs).contains(&Danger::Guard) } else { danger::any(named, theirs) }
    }

    /// Whether one that has passed and touches `mine` has to go in after another, or before it, that has passed and touches
    /// `theirs`: where a pass counts on a newer head only their looks can depend on that. None: here it can cost the pass itself.
    pub(super) fn crosses(&self, mine: &BTreeSet<String>, theirs: &BTreeSet<String>) -> Option<bool> {
        (self.project.joined == Joined::Behind && !self.project.types.is_empty()).then(|| !mine.is_disjoint(theirs) || self.scan_changed(theirs) || self.scan_changed(mine))
    }

    pub(super) fn looks_at_once(&self) -> Option<usize> {
        self.limits.looks.at_once.or(Some(self.limits.together).filter(|n| *n > 1))
    }

    /// Whether a clean 3-way re-merge whose added lines in `paths` were already scanned still needs `Check::Secrets` to run
    /// again after `theirs` landed on main: true when any of `paths` is a danger or `theirs` changed what the scan asks.
    pub(super) fn rescan_same_lines(&self, paths: &BTreeSet<String>, theirs: &BTreeSet<String>) -> bool {
        !self.project.secrets.is_empty()
            && (!danger::of(&self.project.dangers, paths).is_empty() || self.scan_changed(theirs))
    }

    /// Sound only when `new`'s own raw diff equals `old`'s: the scan reads the lines the change ADDS (`git diff parent
    /// commit`), and the same change on a newer main adds no other line. A merge with a real conflict cure can alter the added
    /// lines, and then the two diffs differ and this returns None — the landed commit needs its own look, as today.
    /// `Merger::raw_diff` (enter_merge.rs:1791) diffs `parent..commit`, so a changed added-line set shows up here. Else: the
    /// look ran at the landed place itself, or the project has no secrets to scan. No lock of `way.at` is taken here: git runs
    /// under it, so the callers pass the two places they already hold.
    pub(crate) fn looked_at(&self, old: &Place, new: &Place) -> Option<Place> {
        if self.project.secrets.is_empty() {
            return None;
        }
        // The look ran at the landed place itself: nothing to name.
        if old.commit == new.commit && old.parent == new.parent {
            return None;
        }
        let old_diff = self.git.raw_diff(old).ok()?;
        let new_diff = self.git.raw_diff(new).ok()?;
        (old_diff == new_diff).then(|| old.clone())
    }
}

impl Way<'_> {
    /// Why its pass does not count for this newer merge that others landed beside. None: it does.
    fn lost_by(&self, next: &Merged, strange: bool) -> Result<Option<&'static str>, Fault> {
        let passed = held(&self.at).passed.as_ref().map(|(_, made)| made.touched.dangers.clone());
        self.door.lost_by(self.change.is_none(), passed.as_ref(), next, strange, || Ok(self.touched(next)?.0))
    }

    fn ask(&self, check: Check, place: &Place, why: For) -> Ask {
        Ask { check, place: place.clone(), why, change: Some(self.record.change.clone()), wall_ms: self.door.limits.check_ms }
    }

    /// The checks a merged tree owes: not those that stand for this very tree. `types_on`: the tree the types are asked of.
    fn owed(&self, merged: &Merged, touched: &Touched, types_on: &Place) -> Vec<Check> {
        let project = &self.door.project;
        let mut owed = Vec::new();
        if !project.secrets.is_empty() {
            owed.push(Check::Secrets);
        }
        if !project.types.is_empty() && parts::built(&touched.parts) {
            owed.push(Check::Types(touched.parts.clone()));
        }
        let book = self.door.book();
        // Of two that broke main the first to go out leaves a head that still does not build.
        if self.change.is_none() && book.builds.red_in(&touched.parts) {
            owed.retain(|c| *c == Check::Secrets);
        }
        owed.retain(|c| book.stands(c, if matches!(c, Check::Types(_)) { types_on } else { &merged.place }).is_none());
        owed
    }

    /// Runs what is owed. A box that does not answer is asked once more; then it is a fault, never a yes.
    fn check(&self, merged: &Merged, types_on: &Place, mut owed: Vec<Check>) -> Result<Option<Refusal>, Fault> {
        let mut lost = String::new();
        for _ in 0..2 {
            if owed.is_empty() {
                return Ok(None);
            }
            let types = owed.iter().any(|c| matches!(c, Check::Types(_)));
            self.door.stands(&self.record.change, Step::Turn);
            let own = held(&self.place).take();
            let mut place = own.or_else(|| self.door.at_once().filter(|_| types).map(|_| {
                // Everybody waits for who has the road, so it goes before all that only wait for a place.
                let has_road = self.door.road().is_some_and(|r| !r.over && r.who == self.record.change.0);
                let rank = if self.first() { Rank::First } else { Rank::Plain };
                self.door.line.wait(&|| self.door.at_once().unwrap_or(usize::MAX), rank, if has_road { 0 } else { self.record.asked_at_ms })
            }));
            let on = |c: &Check| if matches!(c, Check::Types(_)) { types_on } else { &merged.place };
            let asks: Vec<Ask> = owed.iter().map(|c| self.ask(c.clone(), on(c), if self.first() { For::Out } else { For::Door })).collect();
            self.door.stands(&self.record.change, Step::Check(if types { "type check" } else { "the look at what the change adds" }, merged.place.commit.clone()));
            let mut red = None;
            let mut reds: Vec<Proof> = Vec::new();
            let room = place.as_mut().and_then(Checking::room);
            for (ask, proof) in asks.iter().zip(room.map_or_else(|| self.door.others.run.run(&asks), |room| room.run(&asks))) {
                if proof.check != ask.check || proof.place != ask.place {
                    lost = format!("asked for {:?} and was told of {:?}", ask.check, proof.check);
                    continue;
                }
                self.door.append(Event::Answered(proof.clone()))?;
                self.door.note_put_back(ask, &proof)?;
                let proof = self.door.sure(ask, proof)?;
                match &proof.answer {
                    Answer::Passed => {
                        if matches!(proof.check, Check::Types(_)) {
                            self.own_ms.store(proof.ended_ms.saturating_sub(proof.started_ms), Ordering::Relaxed);
                        }
                        owed.retain(|c| *c != proof.check);
                    }
                    Answer::Failed => match self.brought_back(merged, &proof)? {
                        Some(did) => {
                            self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })?;
                            owed.retain(|c| *c != proof.check);
                        }
                        None => {
                            reds.push(proof.clone());
                            red = Some(Refusal::Red(Box::new(proof)));
                        }
                    },
                    Answer::NotAnswered(why) => lost = why.clone(),
                }
            }
            if red.is_some() {
                let mut batch = held(&self.door.batch);
                if batch.len() >= BATCH_KEPT {
                    batch.clear();
                }
                batch.insert(self.record.change.clone(), reds);
                return Ok(red);
            }
            // One in the chain still waits for the one under it, and no group begins while there is a chain.
            if owed.is_empty() && !self.first() && !self.door.git.chained() {
                *held(&self.way) = self.door.git.has_passed();
            }
        }
        if owed.is_empty() { Ok(None) } else { Err(Fault(format!("no answer for {owed:?}: {lost}"))) }
    }

    /// The look for secrets is red on a take-out that holds nothing but its landing reversed: what it names was on main
    /// before that landing, so it does not keep main's way out shut. Some: what the log and the answer say of it, by
    /// count and file, never by what was found, for the landing may have been the one that took a leaked thing away.
    /// None: it is red like any change's.
    fn brought_back(&self, merged: &Merged, red: &Proof) -> Result<Option<String>, Fault> {
        let Some(gone) = self.take.over.as_ref().filter(|_| self.change.is_none() && red.check == Check::Secrets) else { return Ok(None) };
        if !self.door.git.only_takes_out(&red.place, gone, &self.take.tip) {
            return Ok(None);
        }
        let paths: Vec<String> = merged.paths.iter().cloned().collect();
        let found = crate::scans::found(&red.place, "", &paths, self.door.others.run.words(red).as_deref(), String::new());
        let lines = self.door.git.lines_added(&red.place, &found.files).map_err(Fault)?;
        Ok(Some(words::say_brought_back(&red.place.commit, lines, &found, gone)))
    }

    fn sticky_read_first(&self) -> Result<Vec<book::StickyReadFirst>, Fault> {
        match self.change {
            Some(c) => self.door.sticky_read_first(c),
            None => Ok(Vec::new()),
        }
    }

    /// Whether this change is read-first: explicit `--read-first`, sticky `--read-first` from an earlier ask
    /// on this lane or an ancestor commit, a change to the door itself (`Danger::Door`), or a danger under
    /// `DangersMode::ReadFirst`.
    pub(super) fn is_read_first(&self, touched: &Touched, sticky: &[book::StickyReadFirst]) -> bool {
        self.change.is_none()
            || self.change.is_some_and(|c| c.read_first)
            || !sticky.is_empty()
            || touched.dangers.iter().any(|d| d.always_read_first())
            || (self.door.project.dangers_mode == DangersMode::ReadFirst && !touched.dangers.is_empty())
    }

    /// The dangers of this way that too few have read ([readers::enough]). A red test alone takes no change out that needs
    /// somebody's word for it ([Danger::needs_a_word]).
    fn unread(&self, touched: &Touched, sticky: &[book::StickyReadFirst]) -> BTreeSet<Danger> {
        self.unread_with(touched, sticky, true)
    }

    fn unread_probe(&self, touched: &Touched, sticky: &[book::StickyReadFirst]) -> BTreeSet<Danger> {
        self.unread_with(touched, sticky, false)
    }

    /// Which unread dangers actually refuse entry before landing: all of them under `ReadFirst`,
    /// when the author explicitly asked `--read-first` (or sticky read-first applies), or on an automated undo;
    /// and ONLY `Danger::always_read_first()` (`Danger::Door`, `Danger::Asked`) under `Flag`.
    fn blocking_unread(&self, unread: &BTreeSet<Danger>, touched: &Touched, sticky: &[book::StickyReadFirst]) -> BTreeSet<Danger> {
        if self.is_read_first(touched, sticky) {
            return unread.clone();
        }
        unread.iter().copied().filter(|d| d.always_read_first()).collect()
    }

    fn unread_with(&self, touched: &Touched, sticky: &[book::StickyReadFirst], record_beat: bool) -> BTreeSet<Danger> {
        let Some(c) = self.change else {
            let word = matches!(&self.record.because, Some(Because::Word { by, .. }) if !crate::engine::is_own_word(by));
            return touched.dangers.iter().copied().filter(|d| !word && d.needs_a_word().is_some()).collect();
        };
        let wants = if (c.read_first || !sticky.is_empty()) && touched.dangers.is_empty() {
            BTreeSet::from([Danger::Asked])
        } else {
            touched.dangers.clone()
        };
        let enough_all = |readers: &[Reader]| {
            enough(&c.author, &c.author_family, readers)
                && sticky.iter().all(|rf| enough(&rf.author, &rf.author_family, readers))
        };
        let read = || {
            // fail-open-allow: a log that does not read names nobody, and then it is refused
            if self.door.read_log().is_ok() && enough_all(&self.door.readers(&c.tip, c, sticky)) {
                return true;
            }
            if is_unknown(&c.author_family) || sticky.iter().any(|rf| is_unknown(&rf.author_family) || rf.is_from_undo()) {
                return false;
            }
            c.read.as_ref().is_some_and(|r| {
                let book = self.door.book();
                r.tip == c.tip
                    && is_other(&r.family, &c.author_family)
                    && !book.asked_by(&c.tip, |asked| if is_unknown(asked) { true } else { !is_other(&r.family, asked) })
                    && sticky.iter().all(|rf| {
                        is_other(&r.family, &rf.author_family)
                            && !book.asked_by(&rf.tip, |asked| if is_unknown(asked) { true } else { !is_other(&r.family, asked) })
                    })
            })
        };
        let read_before_fresh = || {
            let reads_len = self.door.book().reads.len();
            if let Some((ref prev_sticky, prev_reads, prev_ans)) = *held(&self.read_as) {
                if prev_sticky.as_slice() == sticky
                    && prev_reads == reads_len
                    && (!prev_ans || !record_beat || self.read_as_beat.load(Ordering::Relaxed))
                {
                    return prev_ans;
                }
            }
            let ans = self.read_before(c, sticky, record_beat);
            *held(&self.read_as) = Some((sticky.to_vec(), reads_len, ans));
            ans
        };
        if wants.is_empty() || read() || read_before_fresh() { BTreeSet::new() } else { wants }
    }

    /// Whether a commit under this one was read by enough and holds the same change. That goes into the log, by the commit that
    /// was read, or it does not count; and so it is where nobody can say. Beside an author of unknown family one of the two can
    /// have read the older commit and one this very one.
    fn read_before(&self, c: &Change, sticky: &[book::StickyReadFirst], record_beat: bool) -> bool {
        let door = self.door;
        let look = || -> Result<bool, Fault> {
            let main = held(&door.main).clone();
            let here = door.readers(&c.tip, c, sticky);
            let tips: BTreeSet<Oid> = door.book().reads.iter().filter(|(_, _, family, _, _)| family != PERSON).map(|(tip, ..)| tip.clone()).collect();
            let by: BTreeMap<Oid, Vec<Reader>> = tips.into_iter().map(|at| (door.readers(&at, c, sticky), at)).filter(|(all, _)| !all.is_empty()).map(|(all, at)| (at, all)).collect();
            let is_enough = |at: &Oid| {
                by.get(at).is_some_and(|there| {
                    let combined = [&there[..], &here].concat();
                    enough(&c.author, &c.author_family, &combined)
                        && sticky.iter().all(|rf| enough(&rf.author, &rf.author_family, &combined))
                })
            };
            if !by.keys().any(is_enough) {
                return Ok(false);
            }
            let Some(tip) = same_change::under(&door.git, &main, &c.tip, is_enough).map_err(Fault)? else { return Ok(false) };
            let mut seats: Vec<&str> = by[&tip].iter().map(|(by, _)| by.as_str()).collect();
            seats.dedup();
            let by = if is_unknown(&c.author_family) { seats.join(" and ") } else { seats[0].to_owned() };
            if !same_change::same(&door.git, &main, &tip, &c.tip).map_err(Fault)? {
                return Ok(false);
            }
            if record_beat && !self.read_as_beat.swap(true, Ordering::Relaxed) {
                door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_read_as(c, &by, &tip), ended: None })?;
            }
            Ok(true)
        };
        look().unwrap_or_else(|why| {
            if record_beat {
                drop(door.tried("nobody can say whether an older commit that was read holds the same change", &why.0)); // fail-open-allow: it is refused, as without this row
            }
            false
        })
    }

    /// What the noes that hold this commit say of it now: the refusal, or a row for each that it goes past. A no is gone past
    /// only where nothing is read first, on the reason of an author who was refused for that no before and for whom no reader
    /// is named ([crate::kinds::Project::reason_past_no]), and where that reason names nothing this tip does not hold
    /// ([`Door::unnamed`]); and one that does not count holds nothing, but its author still hears of it.
    fn past_noes(&self, touched: &Touched, sticky: &[book::StickyReadFirst]) -> Result<Result<Vec<String>, Refusal>, Fault> {
        let Some(c) = self.change else { return Ok(Ok(Vec::new())) };
        let read_first = self.is_read_first(touched, sticky);
        let mut past = Vec::new();
        for Held { seq, no, counts, moved } in self.door.noes(&c.tip, &c.author, &c.author_family, read_first, sticky)? {
            let said = if moved.is_some() { no.refusal_again() } else { no.refusal_of(&c.tip) };
            let told = || self.door.book().told_no.iter().any(|(at, words)| *at > seq && *words == said);
            let how = match self.door.project.reason_past_no(c) {
                _ if !counts => "it holds nothing, for it is not said by a seat of another known family than the author's".into(),
                _ if moved == Some(true) => "it goes in: main has changed a file of this change since that no".into(),
                Some(reason) if !read_first && touched.dangers.is_empty() && told() => match self.door.unnamed(&c.tip, reason) {
                    Some(name) => return Ok(Err(Refusal::NotAllowed(format!("{said} (the reason names {name}, which this tip does not hold)")))),
                    None => format!("it goes in on its author's reason: {reason}"),
                },
                _ => return Ok(Err(Refusal::NotAllowed(said))),
            };
            past.push(words::say_past(c, &said, &how));
        }
        Ok(Ok(past))
    }

    /// The tests are chosen from main's last list, and one whose whole part the change removes can give no answer: it is not
    /// waited for. One that names a danger holds the change until a commit of it says `Danger-Gone: TEST: WHY`.
    fn leave_out_gone(&self, merged: &Merged, here: &Parts, chosen: &mut Vec<TestId>) -> Result<Option<Refusal>, Fault> {
        let main = self.door.parts_at(&merged.place.parent)?;
        let part = |t: &TestId| <[String; 3]>::from(t.clone())[0].clone();
        // Not every project names its tests by its parts. One that main itself no longer holds is still in its list for a while.
        if !chosen.iter().any(|t| main.has(&part(t))) {
            return Ok(None);
        }
        let (stay, gone): (Vec<TestId>, Vec<TestId>) = chosen.drain(..).partition(|t| here.has(&part(t)));
        *chosen = stay;
        let mut guards = gone.iter().filter(|t| main.has(&part(t)) && self.door.others.choose.guards(t)).peekable();
        let (Some(c), true) = (self.change, guards.peek().is_some()) else { return Ok(None) };
        let own = history::commits(&self.door.git, &[&format!("{}..{}", merged.place.parent, c.tip)]).map_err(Fault)?;
        let said: Vec<&str> = own.iter().flat_map(|c| c.message.lines()).filter_map(|l| l.strip_prefix("Danger-Gone: ")).collect();
        let why = |name: &str| said.iter().filter_map(|l| l.strip_prefix(name)?.strip_prefix(": ")).any(|why| !why.trim().is_empty());
        let silent: Vec<String> = guards.filter(|t| !why(&t.to_string()) && !why(&part(t))).map(TestId::to_string).collect();
        let Some(first) = silent.first() else { return Ok(None) };
        let names = silent.join(", ");
        Ok(Some(Refusal::NotAllowed(format!("{}{names}. Next: keep it, or say in a commit of the change, one line a test, why it may go (Danger-Gone: {first}: WHY), and enter again", words::GUARD_GONE))))
    }

    /// The chosen tests of a change that enters only when they are green.
    /// A test that says itself it cannot tell (exit 125 or skipped) lets the change in and stays due behind main,
    /// unless it carries a danger word and was chosen because a touched file points to it (`holds_cannot_tell`).
    /// A real no-answer (box died, job lost, timeout) or a red holds as today.
    fn guarded(
        &self,
        place: &Place,
        chosen: &[TestId],
        holds_cannot_tell: &BTreeSet<TestId>,
    ) -> Result<Result<Vec<TestId>, Refusal>, Fault> {
        let asks: Vec<Ask> = chosen.iter().map(|t| self.ask(Check::Test(t.clone()), place, For::Guarded)).collect();
        if asks.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let proofs = self.door.others.run.run(&asks);
        for a in &proofs {
            self.door.append(Event::Answered(a.clone()))?;
        }
        if let Some(red) = proofs.iter().find(|a| a.answer == Answer::Failed) {
            return Ok(Err(Refusal::Red(Box::new(red.clone()))));
        }
        let mut could_not_tell = Vec::new();
        let mut silent = Vec::new();
        for (test, ask) in chosen.iter().zip(&asks) {
            let mut matched = proofs.iter().filter(|a| a.check == ask.check && a.place == *place);
            let mut passed = false;
            let mut cant: Option<&Proof> = None;
            for a in &mut matched {
                if a.answer == Answer::Passed {
                    passed = true;
                    break;
                }
                if cant.is_none() && a.answer.cannot_tell() {
                    cant = Some(a);
                }
            }
            if passed {
                continue;
            }
            if let Some(cant) = cant {
                self.door.tell_cannot_tell(test, cant)?;
                if holds_cannot_tell.contains(test) {
                    silent.push(test.to_string());
                } else {
                    could_not_tell.push(test.clone());
                }
            } else {
                silent.push(test.to_string());
            }
        }
        if silent.is_empty() {
            return Ok(Ok(could_not_tell));
        }
        Err(Fault(format!("it waits for its chosen tests, and {} of {} gave no answer: {}", silent.len(), asks.len(), silent.join(", "))))
    }

    /// Asks the likeliest tests of a danger, for whoever is there when they answer.
    fn look(&self, place: &Place, chosen: &[TestId]) -> Option<Look> {
        let part = |t: &TestId| <[String; 3]>::from(t.clone())[0].clone();
        let likeliest = chosen.first().map(part);
        self.ask_beside(place, chosen.iter().filter(|t| Some(part(t)) == likeliest).take(BESIDE))
    }

    fn ask_beside<'t>(&self, place: &Place, tests: impl Iterator<Item = &'t TestId>) -> Option<Look> {
        let run = self.door.others.beside.clone()?;
        let asks: Vec<Ask> = tests.map(|t| self.ask(Check::Test(t.clone()), place, For::Guarded)).collect();
        (!asks.is_empty()).then(|| std::thread::spawn(move || run.run(&asks)))
    }

    /// What the look saw until now. Red here and green on main without it keeps the change out; nothing else does, and an
    /// answer that is not there yet is one behind main.
    fn seen(&self, look: Look) -> Result<Option<Refusal>, Fault> {
        if !look.is_finished() {
            held(&self.door.late).push(look);
            return Ok(None);
        }
        let mut red = None;
        for proof in look.join().unwrap_or_default() {
            let green_without = || self.door.book().last_landed_passed(&proof.check);
            if proof.answer == Answer::Failed && green_without() {
                red = Some(Refusal::Red(Box::new(proof.clone())));
            }
            self.door.append(Event::Answered(proof))?;
        }
        Ok(red)
    }

    /// As [Self::touched], with the judge's word only where it has one.
    fn touched_yet(&self, merged: &Merged) -> Result<Touched, Fault> {
        let parts = self.door.parts_at(&merged.place.commit)?;
        let mut touched = self.door.by_paths(merged.paths.clone(), &parts, &merged.place);
        if let Some(said) = self.door.judged(&merged.place.commit).get() {
            touched.add_judged(said);
        }
        Ok(touched)
    }

    fn touched(&self, merged: &Merged) -> Result<(Touched, Arc<Parts>), Fault> {
        let parts = self.door.parts_at(&merged.place.commit)?;
        Ok((self.door.touched(merged.paths.clone(), &parts, &merged.place), parts))
    }

    fn is_superseded(&self, head: &Oid) -> Result<bool, Fault> {
        let Some(guard) = self.reenter else { return Ok(false) };
        self.door.reenter_superseded(&self.record.change, head, guard)
    }

    fn try_pass(&self, merged: &Merged) -> Result<Option<Refusal>, Fault> {
        if self.is_superseded(&merged.place.parent)? {
            held(&self.at).superseded = true;
            return Ok(Some(Refusal::NotAllowed(String::new())));
        }
        self.back(&merged.place, Some(&merged.paths));
        let mut at = held(&self.at);
        if let Some((old, _)) = at.passed.take() {
            held(&self.door.made).remove(&old.place.commit);
        }
        if !merged.stale.is_empty() {
            return Err(Fault(format!("made from other files, and nobody makes them again yet: {:?}", merged.stale)));
        }
        let parts = self.door.parts_at(&merged.place.commit)?;
        let mut touched = self.door.by_paths(merged.paths.clone(), &parts, &merged.place);
        let sticky = self.sticky_read_first()?;
        if let Err(no) = self.past_noes(&touched, &sticky)? {
            return Ok(Some(no));
        }
        let mut unread = self.unread(&touched, &sticky);
        let blocking = self.blocking_unread(&unread, &touched, &sticky);
        if !blocking.is_empty() {
            // The look at what the change adds is asked before its reader is: red refuses it in the look's own
            // words and nobody is called; green stands for this tree, and the reader goes next. The type check
            // stays behind the reader, against the newest main; no answer of the look in its time is no pass.
            let owed: Vec<Check> = (!self.door.project.secrets.is_empty() && self.door.book().stands(&Check::Secrets, &merged.place).is_none())
                .then_some(Check::Secrets)
                .into_iter()
                .collect();
            if let Some(no) = self.check(merged, &merged.place, owed)? {
                return Ok(Some(no));
            }
            self.name_picks(self.would_run(merged, &touched))?;
            return Ok(Some(Refusal::ReadFirst(blocking)));
        }
        let Choice { tests: picked, none_owed, .. } = self.door.choice(&merged.place, &touched);
        let holds_cannot_tell: BTreeSet<TestId> = picked
            .iter()
            .filter(|p| self.door.others.choose.guards(&p.test) && pointed_by_touched(p, &touched))
            .map(|p| p.test.clone())
            .collect();
        let mut chosen: Vec<TestId> = picked.into_iter().map(|p| p.test).collect();
        if let Some(Because::Test(red)) = &self.record.because {
            chosen.retain(|t| t != red);
            chosen.insert(0, red.clone());
        }
        if self.change.is_some() && self.door.project.publish_after == PublishAfter::ChosenTests {
            if let Some(no) = self.leave_out_gone(merged, &parts, &mut chosen)? {
                return Ok(Some(no));
            }
        }
        // While main does not build, this stands in for the merged tree in all that has to build: types and chosen tests.
        let built = match self.change.filter(|_| !one_way(&touched) && !self.door.project.types.is_empty()) {
            Some(_) => self.door.on_built(self.take, &merged.place.parent, &touched.parts)?,
            None => None,
        };
        let on = built.as_ref().unwrap_or(&merged.place);
        let danger = self.change.is_some() && !touched.dangers.is_empty();
        let first = self.change.is_some() && !danger && self.door.project.publish_after == PublishAfter::ChosenTests;
        let from = self.door.now();
        let look = if danger { self.look(on, &chosen) } else { None };
        let proof = self.ask_proof(on);
        let took = || self.door.now().saturating_sub(from);
        // All start on the same tree at the same moment. A take-out puts back what was judged when it came.
        let ((red, door_ms), (guarded_out, tests_ms), said) = std::thread::scope(|s| {
            let judge = s.spawn(|| self.change.map(|_| self.door.judge(&merged.place)));
            let tests = s.spawn(|| (if first { self.guarded(on, &chosen, &holds_cannot_tell) } else { Ok(Ok(Vec::new())) }, took()));
            let door = (self.check(merged, on, self.owed(merged, &touched, on)), took());
            let tests = tests.join().unwrap_or_else(|_| (Err(Fault("the runner of the chosen tests ended".into())), took()));
            (door, tests, judge.join().map_err(|_| Fault("the look of the project's judge ended".into())))
        });
        if let Some(no) = red? {
            return Ok(Some(no));
        }
        let could_not_tell = match guarded_out? {
            Ok(list) => list,
            Err(no) => return Ok(Some(no)),
        };
        if let Some(no) = look.map_or(Ok(None), |look| self.seen(look))? {
            return Ok(Some(no));
        }
        let sticky = self.sticky_read_first()?;
        let had_said = if let Some(said) = said?.filter(|said| !said.is_empty()) {
            if let Some(c) = self.change {
                let did = words::say_judged(c, &said);
                self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })?;
            }
            touched.add_judged(&said);
            true
        } else {
            false
        };
        if had_said || !sticky.is_empty() {
            unread = self.unread(&touched, &sticky);
            let blocking = self.blocking_unread(&unread, &touched, &sticky);
            if !blocking.is_empty() {
                self.name_picks(chosen)?;
                return Ok(Some(Refusal::ReadFirst(blocking)));
            }
        }
        // Again, with the judge's dangers, and with what was said while it was checked.
        let past = match self.past_noes(&touched, &sticky)? {
            Ok(past) => past,
            Err(no) => return Ok(Some(no)),
        };
        let mut on_good = built.is_some();
        if on_good && one_way(&touched) {
            let again = self.door.now();
            if let Some(no) = self.check(merged, &merged.place, self.owed(merged, &touched, &merged.place))? {
                return Ok(Some(no));
            }
            wait(&mut at.waited, WaitedOn::Types, self.door.now().saturating_sub(again));
            on_good = false;
        }
        if let Some(look) = proof {
            match self.proved(look, merged, on)? {
                Again::Red(red) => return Ok(Some(Refusal::Red(red))),
                Again::Silent(tests) => {
                    chosen.retain(|t| !tests.contains(t));
                    chosen.splice(0..0, tests);
                }
                Again::Green => {}
            }
        }
        wait(&mut at.waited, WaitedOn::Types, door_ms);
        if first {
            wait(&mut at.waited, WaitedOn::ChosenTests, tests_ms);
        }
        at.on_good = on_good;
        for did in past {
            self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None })?;
        }
        self.ready(&mut at, merged, touched, (chosen, none_owed), self.change.is_some() && !unread.is_empty(), could_not_tell, None);
        Ok(None)
    }

    fn ready(&self, at: &mut At, merged: &Merged, touched: Touched, (chosen, none_owed): (Vec<TestId>, Option<NoneOwed>), unread: bool, could_not_tell: Vec<TestId>, looked_at: Option<Place>) {
        let made = Made { touched, chosen, none_owed, waited: at.waited.clone(), reader_ms: at.reader_ms, unread, could_not_tell, tip: self.change.map(|c| c.tip.clone()), looked_at };
        held(&self.door.made).insert(merged.place.commit.clone(), made.clone());
        at.at_ms = self.door.now();
        at.passed = Some((merged.clone(), made));
    }

    /// The tests the chooser picks for this merged tree, a take-out's red first, as the pass below would run them.
    fn would_run(&self, merged: &Merged, touched: &Touched) -> Vec<TestId> {
        let Choice { tests: picked, .. } = self.door.choice(&merged.place, touched);
        let mut chosen: Vec<TestId> = picked.into_iter().map(|p| p.test).collect();
        if let Some(Because::Test(red)) = &self.record.because {
            chosen.retain(|t| t != red);
            chosen.insert(0, red.clone());
        }
        chosen
    }

    fn name_picks(&self, tests: Vec<TestId>) -> Result<(), Fault> {
        let Some(c) = self.change else { return Ok(()) };
        if tests.is_empty() || !held(&self.door.tests_named).insert(c.tip.clone()) {
            return Ok(());
        }
        self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_tests_asked(&c.tip, &tests, &self.door.project), ended: None })
    }
}

/// Whether `picked` was chosen because a touched file points to it. Any non-empty `picked.why` counts: `choose.rs`
/// only attaches `"it went red before"` to a test that another touched-file sign already pointed at.
fn pointed_by_touched(picked: &Picked, touched: &Touched) -> bool {
    if touched.paths.is_empty() {
        return false;
    }
    if !picked.why.is_empty() {
        return true;
    }
    let part = picked.test.part();
    let program = &picked.test.program()[1];
    touched.parts.iter().any(|p| p == part || p.rsplit('/').next() == Some(part))
        || touched.paths.iter().any(|p| p == part || p == program || p.starts_with(&format!("{part}/")))
}

/// A no that holds a commit: its row's number, and whether it counts.
pub(super) struct Held {
    pub(super) seq: u64,
    pub(super) no: words::No,
    pub(super) counts: bool,
    /// Said of a commit this one does not hold, whose change it makes again: whether main has changed a file of it since.
    pub(super) moved: Option<bool>,
}

/// Whether its pass is good for the very tree alone, also where others are joined behind it.
fn one_way(t: &Touched) -> bool {
    t.dangers.contains(&Danger::OneWayMigration)
}

fn wait(all: &mut Vec<Waited>, on: WaitedOn, ms: u64) {
    match all.iter_mut().find(|w| w.on == on) {
        Some(w) => w.ms += ms,
        None => all.push(Waited { on, ms, take_out_ms: 0 }),
    }
}

impl Way<'_> {
    /// [Door::reader_until] of this way. A take-out, a put-back and a change that mends a main that does not build wait for
    /// nobody.
    fn reader_until(&self) -> Option<u64> {
        let c = self.change.filter(|_| self.reenter.is_none())?;
        let until = self.door.reader_until(c)?;
        let parts = held(&self.at).passed.as_ref().map(|(_, made)| made.touched.parts.clone());
        let mends = parts.is_some_and(|parts| self.door.book().builds.red_in(&parts));
        (!mends).then_some(until)
    }

    fn pass_alone(&self, merged: &Merged) -> Pass {
        held(&self.door.ready).remove(&self.record.change);
        let end = self.try_pass(merged);
        drop(held(&self.place).take());
        if !matches!(end, Ok(None)) {
            drop(held(&self.way).take());
        }
        match end {
            Ok(None) => {
                self.door.stands(&self.record.change, Step::Passed);
                held(&self.door.ready).insert(self.record.change.clone(), self.door.now());
                Pass::Yes
            }
            Ok(Some(no)) => {
                held(&self.at).refused = Some(no);
                Pass::Red(String::new())
            }
            Err(e) => Pass::Unknown(e.0),
        }
    }
}

impl Before for Way<'_> {
    fn pass(&self, merged: &Merged) -> Pass {
        self.pass_alone(merged)
    }

    fn pass_with_others(&self, merged: &Merged) -> Pass {
        // One push brings all that are checked together, and a request does not go in by a push.
        if self.request().is_some() {
            return self.pass(merged);
        }
        self.pass_together(merged).unwrap_or_else(|e| Pass::Unknown(e.0))
    }

    /// By the parts of the new merged tree, which has what the change builds against and what the others do.
    fn apart(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        let at = held(&self.at);
        let (Some((_, before)), Ok((touched, parts))) = (&at.passed, self.touched(merged)) else { return false };
        merged.stale.is_empty() && touched == before.touched && parts.touched(theirs).is_disjoint(&touched.parts)
    }

    fn way(&self) -> Option<Passing<'_>> {
        held(&self.way).take()
    }

    fn first(&self) -> bool {
        self.change.is_none()
    }

    fn held_back(&self) -> bool {
        self.reader_until().is_some()
    }

    fn wait_out(&self) {
        let Some(c) = self.change else { return };
        if let Some((_, made)) = &held(&self.at).passed {
            let _ = self.name_picks(made.chosen.clone());
        }
        let (door, id) = (self.door, &self.record.change);
        let (from, ms) = (door.now(), door.project.reader_ms(&c.author).unwrap_or(0));
        held(&door.ready).remove(id);
        door.stands(id, Step::Reader(ms / 1000));
        while let Some(until) = self.reader_until() {
            let left = std::time::Duration::from_millis(until.saturating_sub(door.now()));
            std::thread::sleep(ANSWERED.min(left));
        }
        let waited = door.now().saturating_sub(from);
        let mut at = held(&self.at);
        at.reader_ms += waited;
        let total = at.reader_ms;
        if let Some((merged, made)) = &mut at.passed {
            made.reader_ms = total;
            held(&door.made).insert(merged.place.commit.clone(), made.clone());
        }
        // What it loses to a faster change from now on is counted from here.
        at.at_ms = door.now();
        drop(at);
        door.stands(id, Step::Passed);
        held(&door.ready).insert(id.clone(), door.now());
    }

    /// One whose pass is lost with every move of main ([Way::counts]), once it is read. Before that it is refused at once and
    /// nobody stands on it.
    fn exact(&self, merged: &Merged) -> bool {
        let behind = self.door.project.joined == Joined::Behind;
        let sticky = self.sticky_read_first().unwrap_or_default();
        self.change.is_some() && self.touched_yet(merged).is_ok_and(|t| if behind { one_way(&t) } else { !t.dangers.is_empty() } && self.blocking_unread(&self.unread(&t, &sticky), &t, &sticky).is_empty())
    }

    fn lost(&self) -> u32 {
        self.door.book().lost_passes(&self.record.change)
    }

    fn name(&self) -> String {
        self.record.change.0.clone()
    }

    fn behind(&self, who: &str, take_out: bool) {
        self.door.stands(&self.record.change, Step::Behind(words::behind(who, take_out)));
    }

    fn waited(&self, who: &str, ms: u64) {
        self.door.say_waited(&self.record.change, who, ms);
    }

    /// Three times the usual check, or its own last one and a usual one more: a change whose check is long by itself would
    /// else never be done in time. The wall of a check is the end of it.
    fn road_ms(&self) -> u64 {
        let wall = self.door.limits.check_ms;
        let Some(usual) = self.door.book().usual_check_ms() else { return wall };
        usual.saturating_mul(3).max(usual.saturating_add(self.own_ms.load(Ordering::Relaxed))).min(wall)
    }

    /// A take-out waits for nobody: main is mended by it.
    fn stands_back(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        self.change.is_some() && (!theirs.is_disjoint(&merged.paths) || !self.apart(merged, theirs))
    }

    fn crosses(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        self.change.is_some() && self.door.crosses(&merged.paths, theirs).unwrap_or_else(|| self.stands_back(merged, theirs))
    }

    fn looks_at_once(&self) -> Option<usize> {
        self.door.looks_at_once()
    }

    fn counts(&self, was: &Merged, next: &Merged, theirs: &BTreeSet<String>, strange: bool) -> bool {
        if !strange && next.paths == was.paths && next.paths.is_disjoint(theirs) && self.apart(next, theirs) {
            return true;
        }
        let lost = match self.lost_by(next, strange) {
            Ok(None) => return true,
            Ok(Some(why)) => why.into(),
            Err(e) => e.0,
        };
        // Else nobody knows afterwards why a green change was checked again. A row that is not written changes nothing.
        let did = words::say_pass_lost(&self.record.change, &next.place.parent, &lost);
        let _ = self.door.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did, ended: None });
        false
    }

    fn scan(&self, merged: &Merged) -> Pass {
        let owed = !self.door.project.secrets.is_empty() && self.door.book().stands(&Check::Secrets, &merged.place).is_none();
        match self.check(merged, &merged.place, owed.then_some(Check::Secrets).into_iter().collect()) {
            Ok(None) => Pass::Yes,
            Ok(Some(no)) => {
                held(&self.at).refused = Some(no);
                Pass::Red(String::new())
            }
            Err(e) => Pass::Unknown(e.0),
        }
    }

    fn scan_changed(&self, theirs: &BTreeSet<String>) -> bool {
        self.door.scan_changed(theirs)
    }

    fn rescan_same_lines(&self, paths: &BTreeSet<String>, theirs: &BTreeSet<String>) -> bool {
        self.door.rescan_same_lines(paths, theirs)
    }

    fn expired(&self, merged: &Merged) -> Result<bool, String> {
        // A no or sticky read-first that came after its check: it is checked again, and refused there.
        let touched = held(&self.at).passed.as_ref().map(|(_, made)| made.touched.clone());
        if let Some(touched) = touched {
            let sticky = self.sticky_read_first().map_err(|e| e.0)?;
            if self.past_noes(&touched, &sticky).map_err(|e| e.0)?.is_err()
                || !self.blocking_unread(&self.unread_probe(&touched, &sticky), &touched, &sticky).is_empty()
            {
                return Ok(true);
            }
        }
        if !held(&self.at).on_good {
            return Ok(false);
        }
        Ok(self.door.flow_head(&merged.place.parent)?.is_none())
    }

    fn superseded(&self, head: &Oid) -> Result<bool, String> {
        let mut yes = self.is_superseded(head).map_err(|e| e.0)?;
        if let Some(cure) = self.cure.filter(|c| !yes && c.red_on != head) {
            yes = (cure.stops)(head, &self.door.since_red(cure.red_on, head)?);
        }
        held(&self.at).superseded = yes;
        Ok(yes)
    }

    fn going(&self, merged: &Merged) {
        let from = held(&self.at).passed.as_ref().filter(|(old, _)| old.place != merged.place)
            .map(|(old, made)| made.looked_at.clone().unwrap_or_else(|| old.place.clone()));
        let looked_at = from.and_then(|from| self.door.looked_at(&from, &merged.place));
        let mut at = held(&self.at);
        if let Some((old, made)) = at.passed.take_if(|(old, _)| old.place != merged.place) {
            held(&self.door.made).remove(&old.place.commit);
            let since = at.at_ms;
            let touched = self.touched(merged).map_or(made.touched, |(touched, _)| touched);
            self.ready(&mut at, merged, touched, (made.chosen, made.none_owed), made.unread, made.could_not_tell, looked_at);
            at.at_ms = since;
        }
    }

    fn call(&self) -> Option<&dyn Call> {
        self.request().map(|_| self as &dyn Call)
    }
}

impl Door<'_> {
    /// The tests that are red now and have this landing among their suspects. A person who takes it out may well mean them;
    /// what the engine takes out by itself has its own proof.
    fn reds_with(&self, landed: &Landed, because: &Because) -> Result<Vec<TestId>, Fault> {
        if !matches!(because, Because::Word { by, .. } if !is_own_word(by)) {
            return Ok(Vec::new());
        }
        let mut reds = Reds::default();
        reds.follow(self.others.log.as_ref())?;
        let suspected = |red: &Red| red.between.iter().any(|l| l.place.commit == landed.place.commit);
        Ok(reds.open().into_iter().filter(suspected).map(|red| red.test).collect())
    }

    /// Writes down which landings since the change began the words of its red speak of: each may be sound by itself, and its
    /// author looks there first. Only words hang on it.
    fn goes_against(&self, c: &Change, red: &Proof) -> Result<(), Fault> {
        let Some(said) = self.others.run.words(red).filter(|_| matches!(red.check, Check::Types(_))).map(|said| without_warnings(&said)) else { return Ok(()) };
        let line = history::fork(&self.git, &c.tip, &red.place.parent).and_then(|from| history::changed(&self.git, &from, &red.place.parent, LOOKED_AT));
        let Ok(line) = line else { return Ok(()) }; // fail-open-allow: the refusal stands, only its hint is missing
        let missed = quoted(&faults(&said));
        let who = |is: &dyn Fn(&Landed, &str) -> bool| -> Vec<ChangeId> {
            let book = self.book();
            line.iter().filter_map(|(commit, lines)| book.at(commit).map(|s| &s.landed).filter(|l| is(l, lines)).map(|l| l.change.clone())).take(NAMED).collect()
        };
        let mut with = who(&|_, lines| !names(&taken_away(lines)).is_disjoint(&missed));
        if with.is_empty() {
            with = who(&|l, _| names_a_file_of(&said, &l.touched.paths));
        }
        if with.is_empty() {
            return Ok(());
        }
        self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_against(c, &with), ended: None })
    }

    fn undo_if(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool, cure: Option<&Cure>) -> Result<Option<Entered>, Fault> {
        self.read_log()?;
        let stay = self.book().at(commit).filter(|s| s.landed.change == *change).cloned();
        match stay {
            None => Err(Fault(format!("{} never landed as {commit}", change.0))),
            Some(Stay { out: Some(_), .. }) => Ok(None),
            Some(stay) => self.undo_landed(Landed::clone(&stay.landed), because, read_first, cure),
        }
    }

    /// None: `cure` stopped it at its push.
    fn undo_landed(&self, landed: Landed, because: &Because, read_first: bool, cure: Option<&Cure>) -> Result<Option<Entered>, Fault> {
        let reds = self.reds_with(&landed, because)?;
        let id = ChangeId(format!("{TAKES_OUT}{} of {}", landed.place.commit, landed.change.0));
        let record = Record { change: id, author: landed.author, asked_at_ms: self.now(), undoes: Some(landed.change), because: Some(because.clone()), reds, over: None, family: None, yes: None, read_first, by_heads: cure.is_some_and(|c| c.by_heads) };
        let words = if self.git.squash {
            let why = match because {
                Because::Test(test) => format!("{test} is red."),
                Because::Word { why, .. } => why.clone(),
            };
            Some(squash::taking_out(&history::commit(&self.git, &landed.place.commit).map_err(Fault)?.message, &why))
        } else {
            None
        };
        let message = record.message(std::slice::from_ref(&landed.place.commit), words.as_deref())?;
        let take = Take { tip: landed.place.parent, over: Some(landed.place.commit), joins_history: false, message };
        match self.put(&record, &take, None, None, None, cure)? {
            PutEnd::Entered(end) => Ok(Some(end)),
            PutEnd::Superseded if cure.is_some() => Ok(None),
            PutEnd::Superseded => Err(Fault("take-out was unexpectedly superseded".into())),
        }
    }

    fn worded_change(&self, c: &Change) -> Result<(Change, Option<Oid>), Fault> {
        if !self.git.squash {
            return if c.request.is_some() { self.forge().map(|_| (c.clone(), None)) } else { Ok((c.clone(), None)) };
        }
        let head = self.git.head().map_err(Fault)?;
        self.catch_up(&head)?;
        self.remember(&head)?;
        let refused = |why: String| Fault(format!("main of {} takes one commit a change, and {why}. Next: write a title line, an empty line and a body into a file, then: fleet land enter --message FILE", self.project.name));
        let text = match (&c.message, &c.request) {
            (Some(given), _) => given.clone(),
            (None, Some(asked)) => match self.words_of(c, asked, &head)? {
                request::RequestWords::Words(text) => text,
                request::RequestWords::Merged(by) => return Ok((c.clone(), Some(by))),
            },
            (None, None) => {
                let Over::Ready { base: over, .. } = self.over(c).map_err(Fault)? else {
                    return Err(refused("the earlier landing does not separate from main".into()));
                };
                let base = over.clone().unwrap_or(head.clone());
                let own = self.git.git(&["log", "--no-merges", "-z", "--format=%B", c.tip.as_str(), &format!("^{base}")]).map_err(Fault)?;
                let own: Vec<&str> = own.split('\0').filter(|m| !m.trim().is_empty()).collect();
                let nothing = || matches!(self.git.merge(&head, &Take { tip: c.tip.clone(), over, joins_history: true, message: "nothing".into() }), Merge::AlreadyIn);
                match own[..] {
                    [one] => one.to_string(),
                    // Nothing of its own, and main has all of it: it gets its answer, and no commit that would need words.
                    [] if nothing() => return Ok((c.clone(), None)),
                    _ => return Err(refused(format!("{} has {} commits of its own, so nobody can say which words are the change's", c.id.0, own.len()))),
                }
            }
        };
        Ok((Change { message: Some(squash::words(&text).map_err(refused)?), ..c.clone() }, None))
    }
}

impl Door<'_> {
    /// One pass of a change through the door.
    fn ask_once_for(&self, c: &Change, reenter: Option<&ReenterGuard>) -> Result<AskEnd, Fault> {
        if c.project != self.project.name || c.id.0.trim().is_empty() || c.author.trim().is_empty() {
            return Err(Fault(format!("this is the door of {}, and a change of it has an id and an author", self.project.name)));
        }
        self.read_log()?;
        if c.read_first && !self.book().has_read_first(branch_of(&c.id), &c.tip, None) {
            let rf = words::ReadFirstAsked {
                branch: branch_of(&c.id).to_owned(),
                tip: c.tip.clone(),
                author: c.author.clone(),
                family: c.author_family.clone(),
                undo: None,
            };
            self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_read_first_asked(&rf), ended: None })?;
        }
        let (c, merged_by) = self.worded_change(c)?;
        let c = &c;
        let family = self.git.squash.then(|| c.author_family.clone());
        let drop = self.merge_drop(c).ok().flatten();
        let (over, first, reverts) = match self.over(c).map_err(Fault)? {
            Over::Ready { base, first, reverts } => (base, first, reverts),
            Over::Clash(paths) => {
                let why = Refusal::Conflict { with: vec![], paths, words: Default::default() };
                self.append(Event::Refused { change: c.id.clone(), author: c.author.clone(), why: why.clone(), legs: vec![] })?;
                return Ok(AskEnd::Done(Entered::Refused(why)));
            }
        };
        let record = Record { change: c.id.clone(), author: c.author.clone(), asked_at_ms: c.asked_at_ms, undoes: None, because: None, reds: vec![], over: first, family, yes: self.book().reads.iter().rev().find(|(tip, _, family, _, _)| *tip == c.tip && family == PERSON).map(|(_, by, ..)| by.clone()), read_first: false, by_heads: false };
        let words = c.message.as_deref().filter(|_| self.git.squash);
        let take = Take { tip: c.tip.clone(), over, joins_history: true, message: record.message(&reverts, words)? };
        let end = self.enter_take(&record, &take, c, merged_by.as_ref(), reenter)?;
        if let (AskEnd::Done(Entered::Landed(_)), Some(files)) = (&end, drop.as_ref()) {
            let named: Vec<String> = files.iter().take(DROP_SHOWN).map(|(file, side)| { let (lane, sha) = self.drop_lane(file, side); format!("{file} landed by {lane} {sha}") }).collect();
            let more = files.len().saturating_sub(DROP_SHOWN);
            // A row that is not written changes nothing: the change is already in, and a warning that
            // faults the answer would say a landed change failed.
            let _ = self.append(Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_drops(&c.id, &c.tip, &named, more), ended: None });
        }
        Ok(end)
    }

    fn drop_lane(&self, file: &str, side: &Oid) -> (String, String) {
        let at = history::commits(&self.git, &["--first-parent", "-1", side.as_str(), "--", file]).ok().and_then(|cs| cs.first().map(|c| c.place.commit.clone()));
        let Some(commit) = at else { return (file.to_owned(), side.as_str()[..12].to_owned()) };
        match self.book().at(&commit) {
            Some(stay) => (branch_of(&stay.landed.change).to_owned(), commit.as_str()[..12].to_owned()),
            None => (file.to_owned(), commit.as_str()[..12].to_owned()),
        }
    }

    fn enter_take(&self, record: &Record, take: &Take, c: &Change, merged_by: Option<&Oid>, reenter: Option<&ReenterGuard>) -> Result<AskEnd, Fault> {
        let mut end = match self.put(record, take, Some(c), merged_by, reenter, None)? {
            PutEnd::Entered(end) => end,
            PutEnd::Superseded => return Ok(AskEnd::Superseded),
        };
        let mut at_once = true;
        while let Entered::Refused(Refusal::Red(p)) = &end {
            if !self.others_fault(p, take, &mut at_once)? {
                break;
            }
            end = match self.put(record, take, Some(c), merged_by, reenter, None)? {
                PutEnd::Entered(end) => end,
                PutEnd::Superseded => return Ok(AskEnd::Superseded),
            };
        }
        if let Entered::Refused(Refusal::Red(p)) = &end {
            self.goes_against(c, p)?;
        }
        match &end {
            Entered::Refused(Refusal::Red(p)) if matches!(p.check, Check::Secrets) => {
                // fail-open-allow: the file is the proof's own kept output; no words is no legs, and the row stands without them
                let said = if p.job.starts_with('/') { std::fs::read_to_string(&p.job).ok() } else { self.others.run.words(p) };
                let legs = said.as_deref().and_then(words::legs).unwrap_or_default();
                self.append(Event::Refused { change: c.id.clone(), author: c.author.clone(), why: Refusal::Red(p.clone()), legs })?;
            }
            Entered::Refused(why) => self.append(Event::Refused { change: c.id.clone(), author: c.author.clone(), why: why.clone(), legs: vec![] })?,
            Entered::Landed(l) if l.change != c.id && !self.in_through(c, l)? => return Ok(AskEnd::Retry),
            Entered::Landed(_) => {}
        }
        Ok(AskEnd::Done(end))
    }

    fn enter_reenter(&self, c: &Change, guard: &ReenterGuard) -> Result<Option<Entered>, Fault> {
        for _ in 0..ASKS {
            match self.ask_once_for(c, Some(guard))? {
                AskEnd::Done(end) => return Ok(Some(end)),
                AskEnd::Superseded => return Ok(None),
                AskEnd::Retry => {}
            }
        }
        Err(Fault(format!("{} was held by a landing that was out again, {ASKS} times over. Next: fleet land heads shows what stands, then fleet land enter", c.id.0)))
    }

    /// Reconstructs the `Change` of a landed change that went out innocently, from `Event::Asked`, recent `Door::enter`,
    /// or its landed commit's branch tip (merge parent or squash record). None: hand-merged single-parent commit.
    fn reenter_change(&self, landed: &Landed, orig: Option<Change>) -> Result<Option<Change>, Fault> {
        if let Some(c) = orig {
            return Ok(Some(Change {
                project: self.project.name.clone(),
                id: landed.change.clone(),
                asked_at_ms: self.now(),
                through: None,
                request: None,
                ..c
            }));
        }
        let commit = history::commit(&self.git, &landed.place.commit).map_err(Fault)?;
        let record = Record::read(&commit);
        let tip = if self.git.squash {
            squash::line(&commit.message).and_then(|(_, tip)| tip)
        } else {
            self.git
                .git(&["rev-parse", "--verify", &format!("{}^2", landed.place.commit)])
                .ok()
                .and_then(|s| Oid::try_from(s.trim().to_owned()).ok())
        };
        let Some(tip) = tip else { return Ok(None) };
        let author_family = self
            .book()
            .handed
            .get(&landed.change)
            .map(|(_, _, f)| f.clone())
            .or_else(|| record.as_ref().and_then(|r| r.family.clone()))
            .unwrap_or_else(|| crate::readers::UNKNOWN.to_owned());
        let message = if self.git.squash { squash::words(&commit.message).ok() } else { None };
        Ok(Some(Change {
            project: self.project.name.clone(),
            id: landed.change.clone(),
            tip,
            base: landed.place.parent.clone(),
            author: landed.author.clone(),
            author_family,
            asked_at_ms: self.now(),
            read: None,
            read_first: false, reader: None,
            through: None,
            because: None,
            message,
            request: None,
        }))
    }

    /// Whether `c` by its own commits brings what `landed` brought and no more. Its branch can hold more: lines of the guilty
    /// change in a file of its own, or an earlier landing of the same lane. It makes the very tree on main that `out` undone
    /// makes; or where that undone does not fit (a joined file), it is the same change that landed.
    fn brings_only(&self, c: &Change, landed: &Landed, out: &Landed) -> Result<bool, Fault> {
        let Over::Ready { base: Some(over), .. } = self.over(c).map_err(Fault)? else { return Ok(false) };
        let head = self.git.head().map_err(Fault)?;
        let made = |take: Take| if let Merge::Clean(m) = self.git.merge(&head, &take) { Some((m.place.tree, m.stale)) } else { None };
        let undone = made(Take { tip: out.place.parent.clone(), over: Some(out.place.commit.clone()), joins_history: false, message: String::new() });
        if undone.is_none() {
            return same_change::same_on(&self.git, (&over, &c.tip), (&landed.place.parent, &landed.place.commit)).map_err(Fault);
        }
        Ok(undone == made(Take { tip: c.tip.clone(), over: Some(over), joins_history: true, message: String::new() }))
    }

    /// Replays only the take-out's inverse (`out.place.commit..out.place.parent`, the same mechanism as `undo_landed`)
    /// through the ordinary door (`enter_take`) so types and secrets run as ever and nothing of the guilty change returns.
    fn reenter_delta(&self, landed: &Landed, out: &Landed, orig: Option<&Change>, guard: &ReenterGuard) -> Result<Option<Entered>, Fault> {
        let commit = history::commit(&self.git, &landed.place.commit).map_err(Fault)?;
        let orig_rec = Record::read(&commit);
        let author_family = orig
            .map(|c| c.author_family.clone())
            .or_else(|| self.book().handed.get(&landed.change).map(|(_, _, f)| f.clone()))
            .or_else(|| orig_rec.as_ref().and_then(|r| r.family.clone()))
            .unwrap_or_else(|| crate::readers::UNKNOWN.to_owned());
        let words = if self.git.squash {
            orig.and_then(|c| c.message.clone()).or_else(|| squash::words(&commit.message).ok())
        } else {
            None
        };
        let c = Change {
            project: self.project.name.clone(),
            id: landed.change.clone(),
            tip: orig.map_or_else(|| landed.place.commit.clone(), |c| c.tip.clone()),
            base: landed.place.parent.clone(),
            author: landed.author.clone(),
            author_family: author_family.clone(),
            asked_at_ms: self.now(),
            read: orig.and_then(|c| c.read.clone()),
            read_first: orig.is_some_and(|c| c.read_first), reader: orig.and_then(|c| c.reader.clone()),
            through: None,
            because: orig.and_then(|c| c.because.clone()),
            message: words.clone(),
            request: None,
        };
        let record = Record {
            change: landed.change.clone(),
            author: landed.author.clone(),
            asked_at_ms: c.asked_at_ms,
            undoes: None,
            because: None,
            reds: vec![],
            over: Some(out.place.commit.clone()),
            family: self.git.squash.then_some(author_family),
            yes: orig_rec.and_then(|r| r.yes),
            read_first: false,
            by_heads: false,
        };
        let message = record.message(std::slice::from_ref(&out.place.commit), words.as_deref())?;
        let take = Take { tip: out.place.parent.clone(), over: Some(out.place.commit.clone()), joins_history: false, message };
        match self.enter_take(&record, &take, &c, None, Some(guard))? {
            AskEnd::Done(end) => Ok(Some(end)),
            AskEnd::Superseded => Ok(None),
            AskEnd::Retry => Err(Fault(format!("{} was held by a landing that went out while putting it back", landed.change.0))),
        }
    }

    /// The first test or file a reason names that this tip does not hold, or None when it holds them all. One it does not
    /// hold is no reason, and the no stands (`docs/landing.md`), and the refusal names it, so the author knows what was the
    /// trouble. A job id, a count or a crate's name is no name of one. A file is asked at its path, a bare file name by
    /// matching a file in the tip's tree, and a test by its own word anywhere in it, as [`Trees::born`] asks; a git that
    /// fails reads as "not held", as `born` does.
    fn unnamed(&self, tip: &Oid, reason: &str) -> Option<String> {
        const BARE_FILE_EXTS: &[&str] = &[
            "rs", "go", "py", "ts", "tsx", "js", "jsx", "mjs", "cjs", "md", "sh", "bash", "json",
            "jsonl", "toml", "yaml", "yml", "html", "css", "sql", "txt", "xml", "svg", "proto",
            "lock", "c", "h", "cc", "cpp", "hpp", "java", "kt", "rb", "pl", "lua", "zig", "nix",
            "mk", "csv", "tsv", "conf", "cfg", "ini", "diff", "patch", "wasm", "bin", "service",
            "timer", "socket",
        ];
        enum RefKind<'a> {
            Path(&'a str),
            BareFile(&'a str),
            Ident(&'a str),
        }
        let merger = &self.git;
        let there = |path: &str| merger.git(&["cat-file", "-e", &format!("{tip}:{path}")]).is_ok();
        let has_dir = |dir: &str| merger.git(&["cat-file", "-t", &format!("{tip}:{dir}")]).is_ok_and(|t| t.trim() == "tree");
        let word = |w: &str| merger.git(&["grep", "-q", "-w", "-F", "-e", w, tip.as_str(), "--", ".", ":(exclude,glob)**/vendor/**"]).is_ok();
        let mut tree: Option<Option<String>> = None;
        let mut has_bare = |name: &str| {
            if there(name) {
                return true;
            }
            let listing = tree.get_or_insert_with(|| merger.git(&["ls-tree", "-r", "--name-only", tip.as_str()]).ok());
            listing.as_deref().is_some_and(|out| {
                out.lines().any(|p| !p.split('/').any(|s| s == "vendor") && p.rsplit('/').next() == Some(name))
            })
        };
        fn classify<'a>(raw: &'a str, has_dir: &dyn Fn(&str) -> bool) -> Option<RefKind<'a>> {
            if raw.contains('/') {
                let p = raw.strip_prefix("./").unwrap_or(raw);
                let (first, _) = p.split_once('/')?;
                if p.split('/').any(|s| matches!(s, "" | "." | ".."))
                    || !p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'))
                {
                    return None;
                }
                let last = p.rsplit('/').next().unwrap();
                let has_ext = last.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty()
                        && ext.chars().all(|c| c.is_ascii_alphabetic())
                        && ((2..=7).contains(&ext.len()) || matches!(ext, "c" | "h" | "m" | "s" | "R"))
                });
                return (has_ext || has_dir(first)).then_some(RefKind::Path(p));
            }
            if let Some((stem, ext)) = raw.rsplit_once('.') {
                let known = !stem.is_empty()
                    && stem.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    && BARE_FILE_EXTS.contains(&ext.to_ascii_lowercase().as_str());
                return known.then_some(RefKind::BareFile(raw));
            }
            let ident = 8 <= raw.len()
                && raw.contains('_')
                && raw.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            ident.then_some(RefKind::Ident(raw))
        }
        for tok in reason.split(|c: char| c.is_whitespace() || "\"'`(),;<>[]:".contains(c)) {
            let trimmed = tok.trim_end_matches(['.', '?', '!']);
            let clean = if trimmed.starts_with("..") { trimmed.trim_start_matches('.') } else { trimmed };
            if !clean.chars().any(|c| c.is_alphanumeric()) || clean.starts_with("job_") {
                continue;
            }
            let Some(kind) = classify(clean, &has_dir) else { continue };
            let ok = match kind {
                RefKind::Path(p) => there(p),
                RefKind::BareFile(f) => has_bare(f),
                RefKind::Ident(id) => word(id),
            };
            if !ok {
                return Some(clean.to_owned());
            }
        }
        None
    }
}

/// So often a change is asked again because the landing that held it went out while it was answered.
const ASKS: usize = 3;

/// So many changes' batches of reds are kept beside the way in before they are all dropped.
const BATCH_KEPT: usize = 32;

impl Enter for Door<'_> {
    fn blind(&self, who: Option<(&ChangeId, &Oid)>) -> Option<String> {
        self.waits_for_sight(who)
    }

    fn batch_reds(&self, change: &Change) -> Vec<Proof> {
        let batch = held(&self.batch);
        batch.get(&change.id).cloned().unwrap_or_default()
    }

    fn enter(&self, c: &Change) -> Result<Entered, Fault> {
        {
            let mut entered = held(&self.entered);
            if entered.len() >= JUDGED_KEPT && !entered.contains_key(&c.id) {
                entered.clear();
            }
            let seq = self.entered_seq.fetch_add(1, Ordering::Relaxed) + 1;
            entered.insert(c.id.clone(), (seq, c.clone()));
        }
        for _ in 0..ASKS {
            held(&self.batch).remove(&c.id);
            match self.ask_once_for(c, None)? {
                AskEnd::Done(end) => return Ok(end),
                AskEnd::Retry => {}
                AskEnd::Superseded => return Err(Fault(format!("{} was unexpectedly superseded", c.id.0))),
            }
        }
        Err(Fault(format!("{} was held by a landing that was out again, {ASKS} times over. Next: fleet land heads shows what stands, then fleet land enter", c.id.0)))
    }

    /// Where the project squashes: the words given, those of its request, or those of the branch's one own commit.
    fn worded(&self, c: &Change) -> Result<Change, Fault> {
        self.worded_change(c).map(|(c, _)| c)
    }

    fn still_unread(&self, c: &Change) -> Result<Option<BTreeSet<Danger>>, Fault> {
        let Some((take, merged, mut touched, record)) = self.merged_now(c)? else { return Ok(None) };
        let way = self.way(&record, Some(c), &take, None, None);
        let sticky = self.sticky_read_first(c)?;
        if way.past_noes(&touched, &sticky)?.is_err() {
            return Ok(None);
        }
        let unread = way.blocking_unread(&way.unread_probe(&touched, &sticky), &touched, &sticky);
        if !unread.is_empty() {
            return Ok(Some(unread));
        }
        if !self.project.judge.is_empty() {
            let said = self.judge(&merged.place);
            if !said.is_empty() {
                touched.add_judged(&said);
                let unread = way.blocking_unread(&way.unread_probe(&touched, &sticky), &touched, &sticky);
                if !unread.is_empty() {
                    return Ok(Some(unread));
                }
            }
        }
        Ok(None)
    }

    /// The no that still holds this change, if one does: the newest that counts and was not gone past. Asked of the book as
    /// it stands, without making a tree: this answers a reading, and the tree of a change not in yet is not made for one.
    fn standing_no(&self, c: &Change) -> Result<Option<words::No>, Fault> {
        self.read_log()?;
        let head = held(&self.main).clone();
        let mut stays: Vec<Stay> = self.book().stays(&c.id).cloned().collect();
        if stays.is_empty() && history::holds(&self.git, &head, &c.tip).map_err(Fault)? {
            let brought = history::brought(&self.git, &head, &c.tip).map_err(Fault)?;
            stays.extend(brought.and_then(|b| self.book().at(&b).cloned()));
        }
        let mut tips: Vec<Oid> = stays.iter().map(|s| s.landed.place.commit.clone()).collect();
        if !tips.contains(&c.tip) {
            tips.push(c.tip.clone());
        }
        let tips: Vec<&Oid> = tips.iter().collect();
        let sticky = self.sticky_read_first(c)?;
        let read_first = c.read_first || !sticky.is_empty();
        // A counting no goes past where its author was refused for it before and enters on a reason, as `past_noes` says.
        let gone_past = |no: &words::No, seq: u64| {
            self.project.reason_past_no(c).is_some_and(|reason| {
                let told = !read_first && self.book().told_no.iter().any(|(at, words)| *at > seq && *words == no.refusal_of(&c.tip));
                told && self.unnamed(&c.tip, reason).is_none()
            })
        };
        let stands = self.book().no_stands_on(&tips, &c.author, &c.author_family);
        Ok(stands.filter(|(seq, no)| !gone_past(no, *seq)).map(|(_, no)| no))
    }

    fn lacks(&self, branch: &str, tip: &Oid) -> Result<Vec<Lack>, Fault> {
        self.read_log()?;
        let part = |(commit, stay): (Oid, Stay)| Some(Lack::Part { commit, with: stay.landed.change.clone(), out: stay.out?.place.commit.clone() });
        let lost = self.lost(branch, tip).map_err(Fault)?;
        // Handed in by itself once, a part has its own row.
        let fell = self.fell(branch, tip).map_err(Fault)?.filter(|(_, stay)| lost.iter().all(|o| o.stay.landed.place.commit != stay.landed.place.commit));
        Ok(lost.into_iter().map(|o| o.lack).chain(fell.and_then(part)).collect())
    }

    fn taken_back(&self, branch: &str, tip: &Oid) -> Result<Option<Oid>, Fault> {
        self.read_log()?;
        let head = self.git.head().map_err(Fault)?;
        self.catch_up(&head)?;
        self.took_out(&head, branch, tip).map_err(Fault)
    }

    fn brought(&self, tip: &Oid) -> Result<Option<Landed>, Fault> {
        let head = self.git.head().map_err(Fault)?;
        self.catch_up(&head)?;
        if !history::holds(&self.git, &head, tip).map_err(Fault)? {
            return Ok(None);
        }
        let by = history::brought(&self.git, &head, tip).map_err(Fault)?;
        // On main's own line the next commit stands on it.
        Ok(by.and_then(|by| self.book().at(&by).map(|s| Landed::clone(&s.landed))).filter(|l| l.place.parent != *tip))
    }

    fn under_tip(&self, older: &Oid, tip: &Oid) -> Result<Option<Option<bool>>, Fault> {
        if older == tip || !history::holds(&self.git, tip, older).map_err(Fault)? {
            return Ok(None);
        }
        let head = self.git.head().map_err(Fault)?;
        if history::holds(&self.git, &head, older).map_err(Fault)? {
            return Ok(Some(None));
        }
        Ok(Some(Some(same_change::same(&self.git, &head, older, tip).map_err(Fault)?)))
    }

    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        self.undo_read_first(change, because, false)
    }

    fn undo_read_first(&self, change: &ChangeId, because: &Because, read_first: bool) -> Result<Entered, Fault> {
        self.read_log()?;
        let stay = self.book().stays(change).next_back().cloned();
        let landed = match stay {
            None => return Err(Fault(format!("{} never landed", change.0))),
            Some(Stay { out: Some(out), .. }) => return Ok(Entered::Landed(Box::new(Landed::clone(&out)))),
            Some(stay) => Landed::clone(&stay.landed),
        };
        self.undo_landed(landed, because, read_first, None)?.ok_or_else(|| Fault("take-out was unexpectedly stopped".into()))
    }

    fn undo_at(&self, change: &ChangeId, commit: &Oid, because: &Because) -> Result<Option<Entered>, Fault> {
        self.undo_at_read_first(change, commit, because, false)
    }

    fn undo_at_read_first(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool) -> Result<Option<Entered>, Fault> {
        self.undo_if(change, commit, because, read_first, None)
    }

    fn undo_unless(&self, change: &ChangeId, commit: &Oid, because: &Because, read_first: bool, cure: &Cure) -> Result<Option<Entered>, Fault> {
        self.undo_if(change, commit, because, read_first, Some(cure))
    }

    fn reenter(&self, change: &ChangeId, commit: &Oid) -> Result<Option<Entered>, Fault> {
        self.read_log()?;
        let head = self.git.head().map_err(Fault)?;
        self.catch_up(&head)?;
        let stay = self.book().at(commit).filter(|s| s.landed.change == *change).cloned();
        let Some(stay) = stay else {
            return Err(Fault(format!("{} never landed as {commit}", change.0)));
        };
        let Some(out) = stay.out.as_ref() else {
            return Ok(None);
        };
        if self.book().stays(change).next_back().is_some_and(|s| s.out.is_none()) {
            return Ok(None);
        }
        // Its author has entered it again since: that ask answers for it, and two of them would be on main under one name.
        if self.book().asked_since(change, &out.place.commit) {
            return Ok(None);
        }
        let guard = ReenterGuard {
            out: out.place.commit.clone(),
            entered_seq: held(&self.entered).get(change).map_or(0, |(seq, _)| *seq),
        };
        let landed = Landed::clone(&stay.landed);
        let orig = self
            .book()
            .asked_change
            .get(change)
            .cloned()
            .or_else(|| held(&self.entered).get(change).map(|(_, c)| c.clone()));
        if let Some(c) = self.reenter_change(&landed, orig.clone())? {
            if self.brings_only(&c, &landed, out)? {
                return self.enter_reenter(&c, &guard);
            }
        }
        self.reenter_delta(&landed, out, orig.as_ref(), &guard)
    }

    fn road(&self) -> Option<Road> {
        self.git.road()
    }

    fn waiting(&self) -> usize {
        self.line.waiting()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Rows;
    use std::io::Write;
    use std::process::{Command, Stdio};

    struct NoRun;
    impl Run for NoRun {
        fn run(&self, _: &[Ask]) -> Vec<Proof> {
            Vec::new()
        }
    }
    struct NoChoose;
    impl Choose for NoChoose {
        fn choose(&self, _: &Place, _: &Touched, _: &crate::seams::Past, _: u64) -> Choice {
            Choice::default()
        }
    }
    struct FixedTime;
    impl Time for FixedTime {
        fn now_ms(&self) -> u64 {
            1_000
        }
    }

    fn count_commits(store: &Path) -> usize {
        let out = Command::new("git")
            .args(["--git-dir", store.to_str().unwrap(), "cat-file", "--batch-check=%(objecttype)", "--batch-all-objects"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().filter(|l| *l == "commit").count()
    }

    #[test]
    fn clash_skips_squashed_and_writes_no_commits() {
        let dir = std::env::temp_dir().join(format!("land-enter-clash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(&dir).status().unwrap().success());
        let rows = [
            ("refs/heads/main", 1, None, "1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
            ("refs/heads/main", 2, Some(1), "1\n2\n3\n4\n5\n6\n7\n8\nNINE1\n"),
            ("refs/heads/main", 3, Some(2), "1\n2\n3\n4\n5\n6\n7\n8\nNINE2\n"),
            ("refs/heads/main", 4, Some(3), "EINS\n2\n3\n4\n5\n6\n7\n8\nNINE2\n"),
            ("refs/heads/main", 5, Some(4), "EINS\n2\n3\n4\n5\n6\n7\n8\nNINE3\n"),
            ("refs/heads/main", 6, Some(5), "EINS\n2\n3\n4\n5\n6\n7\n8\nNINE4\n"),
            ("refs/heads/mine", 7, Some(1), "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n"),
        ];
        let mut script = String::new();
        for (r, mark, from, body) in rows {
            let parent = from.map_or(String::new(), |f| format!("from :{f}\n"));
            script.push_str(&format!(
                "commit {r}\nmark :{mark}\nauthor A <a@a> {} +0000\ncommitter A <a@a> {} +0000\ndata 2\nc{mark}\n{parent}M 100644 inline lib/a\ndata {}\n{body}\n",
                1700000000 + mark,
                1700000000 + mark,
                body.len()
            ));
        }
        script.push_str("get-mark :4\nget-mark :7\n");
        let mut fi = Command::new("git")
            .args(["--git-dir", dir.to_str().unwrap(), "fast-import", "--quiet", "--force"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        fi.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        let out = fi.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let marks: Vec<Oid> = String::from_utf8_lossy(&out.stdout).lines().map(|l| Oid::try_from(l.to_string()).unwrap()).collect();
        let (theirs, mine) = (marks[0].clone(), marks[1].clone());

        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy",
            "url": dir.to_string_lossy(),
            "trunk": "main",
            "secrets": [],
            "types": [],
            "test": [],
            "parts": [],
            "dangers": {},
            "door_core_ms": 0,
            "chosen_core_ms": 0
        }))
        .unwrap();
        let limits: Limits = serde_json::from_value(serde_json::json!({"check_ms": 60_000, "swaps": 10, "names": 50})).unwrap();
        let others = Others { run: Arc::new(NoRun), beside: None, choose: Arc::new(NoChoose), log: Arc::new(Rows::default()), time: Arc::new(FixedTime) };
        let door = Door::open(project, &dir, limits, others).unwrap();

        let take = Take { tip: mine, over: None, joins_history: true, message: "land mine".into() };
        door.git.squashed_calls.store(0, Ordering::SeqCst);
        let commits_before = count_commits(&dir);
        let with = door.clash(&take, &["lib/a".into()]).unwrap();
        let commits_after = count_commits(&dir);
        let squashed_calls = door.git.squashed_calls.load(Ordering::SeqCst);

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(with, vec![ChangeId(theirs.to_string())]);
        assert_eq!(squashed_calls, 0, "Door::clash must not call squashed()");
        assert_eq!(commits_after, commits_before, "Door::clash must not write throwaway commit objects");
    }

    fn git(dir: &Path, args: &[&str], stdin: &str) -> String {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if !stdin.is_empty() {
            child.stdin.as_mut().unwrap().write_all(stdin.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn commit(store: &Path, parent: Option<&Oid>, files: &[(&str, &str)], n: usize) -> Oid {
        let from = parent.map_or(String::new(), |o| format!("from {o}\n"));
        let mut s = format!(
            "reset refs/tips/t\n\ncommit refs/tips/t\nmark :1\nauthor Ann <ann@example.invalid> {n} +0000\ncommitter Ann <ann@example.invalid> {n} +0000\ndata 2\nc\n{from}"
        );
        for (path, text) in files {
            s += &format!("M 100644 inline \"{path}\"\ndata {}\n{text}\n", text.len());
        }
        s += "\nget-mark :1\n";
        let out = git(store, &["fast-import", "--quiet", "--force"], &s);
        Oid::try_from(out.trim().to_string()).unwrap()
    }

    fn open_door(name: &str, parts_cmd: Vec<String>) -> (std::path::PathBuf, Door<'static>, Oid, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("land-enter-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main, store) = (dir.join("main.git"), dir.join("store.git"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        git(&main, &["init", "--bare", "-q", "-b", "trunk"], "");
        git(&store, &["init", "--bare", "-q", "-b", "trunk"], "");
        let c0 = commit(&store, None, &[("parts.txt", "lib\napp lib\n"), ("app/a.rs", "fn a() {}\n")], 1);
        git(&store, &["push", "-q", main.to_str().unwrap(), &format!("{c0}:refs/heads/trunk")], "");
        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy",
            "url": main.to_str().unwrap(),
            "trunk": "trunk",
            "secrets": [],
            "types": ["check"],
            "test": [],
            "proof": "",
            "tests": [],
            "parts": parts_cmd,
            "dangers": {},
            "joined": "behind",
            "readers": "fleet",
            "door_core_ms": 1,
            "chosen_core_ms": 1
        }))
        .unwrap();
        let limits = Limits { check_ms: 1_000, swaps: 10, names: 10, checks_at_once: None, road_after: ROAD_AFTER, together: 0, proof_again_ms: PROOF_AGAIN_MS, proof_retire_ms: PROOF_RETIRE_MS, looks: Default::default(), red_flows: Default::default() };
        let others = Others { run: Arc::new(NoRun), beside: None, choose: Arc::new(NoChoose), log: Arc::new(Rows::default()), time: Arc::new(FixedTime) };
        (dir, Door::open(project, &store, limits, others).unwrap(), c0, store)
    }

    fn merged_pair(store: &Path, c0: &Oid) -> (Merged, Merged) {
        let mk = |body: &str, n: usize| {
            let c = commit(store, Some(c0), &[("app/a.rs", body)], n);
            Merged { place: Place { commit: c.clone(), tree: c, parent: c0.clone() }, paths: BTreeSet::from(["app/a.rs".into()]), stale: BTreeSet::new(), chosen: vec![] }
        };
        (mk("v1\n", 2), mk("v2\n", 3))
    }

    #[test]
    fn parts_at_deduplicates_identical_output_across_distinct_commits() {
        let cmd = ["git", "show", "{commit}:parts.txt"].into_iter().map(String::from).collect();
        let (dir, door, c0, store) = open_door("parts-dedup", cmd);
        let c1 = commit(&store, Some(&c0), &[("app/a.rs", "fn a() { let _ = 1; }\n")], 2);
        let c2 = commit(&store, Some(&c1), &[("parts.txt", "lib\napp lib\nweb lib\n")], 3);
        let c_bad = commit(&store, Some(&c1), &[("parts.txt", "app missing_dep\n")], 4);

        let p0 = door.parts_at(&c0).unwrap();
        let p1 = door.parts_at(&c1).unwrap();
        assert!(Arc::ptr_eq(&p0, &p1), "distinct commits with identical parts output must share one Arc<Parts>");

        let p2 = door.parts_at(&c2).unwrap();
        assert!(!Arc::ptr_eq(&p0, &p2), "changed parts output must produce a distinct Arc<Parts>");
        assert!(p2.touched(&BTreeSet::from(["web/x.rs".into()])).contains("web"));

        assert!(door.parts_at(&c_bad).is_err(), "invalid parts output must still fail identically");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn way_going_removes_superseded_made_entry() {
        let (dir, door, c0, store) = open_door("way-going-made", vec![]);
        let (merged1, merged2) = merged_pair(&store, &c0);
        let (c1, c2) = (&merged1.place.commit, &merged2.place.commit);
        let record = Record { change: ChangeId("c".into()), author: "ann".into(), asked_at_ms: 1, undoes: None, because: None, reds: vec![], over: None, family: None, yes: None, read_first: false, by_heads: false };
        let take = Take { tip: c1.clone(), over: None, joins_history: true, message: String::new() };
        let way = Way { door: &door, record: &record, change: None, take: &take, merged_by: None, reenter: None, cure: None, place: Mutex::default(), way: Mutex::default(), at: Mutex::default(), own_ms: AtomicU64::default(), read_as: Mutex::default(), read_as_beat: AtomicBool::default(), back: OnceLock::new(), proof_asked: AtomicBool::default() };

        way.ready(&mut held(&way.at), &merged1, Touched::default(), (vec![], None), false, vec![], None);
        assert!(held(&door.made).contains_key(c1));

        way.going(&merged2);
        assert!(!held(&door.made).contains_key(c1), "superseded commit OID must be removed from Door.made when Way::going replaces it");
        assert!(held(&door.made).contains_key(c2), "replacement commit OID must be present in Door.made");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_swap_still_names_the_place_the_look_ran() {
        let dir = std::env::temp_dir().join(format!("land-enter-second-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main, store) = (dir.join("main.git"), dir.join("store.git"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        git(&main, &["init", "--bare", "-q", "-b", "trunk"], "");
        git(&store, &["init", "--bare", "-q", "-b", "trunk"], "");
        let c0 = commit(&store, None, &[("parts.txt", "lib\napp lib\n"), ("app/a.rs", "fn a() {}\n")], 1);
        git(&store, &["push", "-q", main.to_str().unwrap(), &format!("{c0}:refs/heads/trunk")], "");
        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy",
            "url": main.to_str().unwrap(),
            "trunk": "trunk",
            "secrets": ["scan"],
            "types": ["check"],
            "test": [],
            "proof": "",
            "tests": [],
            "parts": ["git", "show", "{commit}:parts.txt"],
            "dangers": {},
            "joined": "behind",
            "readers": "fleet",
            "door_core_ms": 1,
            "chosen_core_ms": 1
        }))
        .unwrap();
        let limits: Limits = serde_json::from_value(serde_json::json!({"check_ms": 1_000, "swaps": 10, "names": 10})).unwrap();
        let others = Others { run: Arc::new(NoRun), beside: None, choose: Arc::new(NoChoose), log: Arc::new(Rows::default()), time: Arc::new(FixedTime) };
        let door = Door::open(project, &store, limits, others).unwrap();
        // Main moves twice under the change, each time by another file: the change adds the same line each time.
        let head1 = commit(&store, Some(&c0), &[("lib/other", "o\n")], 2);
        let head2 = commit(&store, Some(&head1), &[("lib/other2", "o2\n")], 3);
        let mk = |on: &Oid, n: usize| {
            let c = commit(&store, Some(on), &[("app/new", "n\n")], n);
            Merged { place: Place { commit: c.clone(), tree: c, parent: on.clone() }, paths: BTreeSet::from(["app/new".into()]), stale: BTreeSet::new(), chosen: vec![] }
        };
        let (on_base, on_head1, on_head2) = (mk(&c0, 4), mk(&head1, 5), mk(&head2, 6));
        let record = Record { change: ChangeId("c".into()), author: "ann".into(), asked_at_ms: 1, undoes: None, because: None, reds: vec![], over: None, family: None, yes: None, read_first: false, by_heads: false };
        let take = Take { tip: on_base.place.commit.clone(), over: None, joins_history: true, message: String::new() };
        let way = door.way(&record, None, &take, None, None);
        // It passed on `on_base`; main moved once, then moved again.
        way.ready(&mut held(&way.at), &on_base, Touched::default(), (vec![], None), false, vec![], None);
        way.going(&on_head1);
        let after_first = held(&door.made).get(&on_head1.place.commit).and_then(|m| m.looked_at.clone());
        way.going(&on_head2);
        let after_second = held(&door.made).get(&on_head2.place.commit).and_then(|m| m.looked_at.clone());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after_first, Some(on_base.place.clone()), "the first swap must name where the secrets look ran");
        assert_eq!(after_second, Some(on_base.place.clone()), "the second swap names {after_second:?}, but the look ran at {:?}: no look ever ran at the place the first swap merged on, and an answer there is what the row owes", on_base.place);
    }

    #[test]
    fn passed_going_removes_superseded_and_aborted_made_entries() {
        let (dir, door, c0, store) = open_door("passed-going-made", vec![]);
        let (merged1, merged2) = merged_pair(&store, &c0);
        let (c1, c2) = (&merged1.place.commit, &merged2.place.commit);
        let change = ChangeId("c".into());
        let made = Made { touched: Touched::default(), chosen: vec![], none_owed: None, waited: vec![], reader_ms: 0, unread: false, could_not_tell: vec![], tip: None, looked_at: None };

        {
            let passed = together::Passed::new(&door, &change, made.clone(), c1.clone(), merged1.place.clone());
            passed.going(&merged1);
            assert!(held(&door.made).contains_key(c1));
            passed.going(&merged2);
            assert!(!held(&door.made).contains_key(c1), "superseded commit OID must be removed by Passed::going");
            assert!(held(&door.made).contains_key(c2));
        }
        assert!(!held(&door.made).contains_key(c2), "aborted Passed must clean up its Door.made entry on drop");

        {
            let passed = together::Passed::new(&door, &change, made, c2.clone(), merged2.place.clone());
            passed.going(&merged2);
            passed.keep_made();
        }
        assert!(held(&door.made).contains_key(c2), "landed/unknown Passed must keep its Door.made entry for write_down");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
