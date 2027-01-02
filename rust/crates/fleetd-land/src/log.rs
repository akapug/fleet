//! The one record of the landing system: append-only, numbered from 1, read by every part.
//!
//! Main itself stays the truth about what is on main. A part that swaps the head and dies before it appends finds, at its
//! next start, a commit on main that the log does not name, and appends it then.

use crate::kinds::{held_once, Once, Answer, Because, Change, ChangeId, Check, Digest, Fault, Landed, LineCounts, NAMED_CHOSEN, NoneOwed, Oid, Place, Proof, Refusal, TestId, Through, Touched, Waited};
use crate::unread::Said;
use fleetd_infra::fs::LockGuard;
use ruzstd::decoding::StreamingDecoder;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Written before anything else happens. One with no answer after it is on its way, or its process died. One with
    /// `through` is its own answer: it is on main already.
    Asked(Change),
    Landed(Landed),
    /// A seat of another family than the author's has read exactly this commit.
    Read { tip: Oid, by: String, family: String, #[serde(default, skip_serializing_if = "Option::is_none")] said: Option<Said>, #[serde(default, skip_serializing_if = "Option::is_none")] why: Option<String> },
    /// After the landing: a reader has this change of main to itself until then. A change here is its last commit on main,
    /// however it came there.
    Reading { change: Oid, by: String, family: String, until_ms: u64 },
    /// That time ran out without a word.
    ReadingOver { change: Oid, by: String },
    /// Somebody of another family has read these commits of it. A finding is `fix`, the reader's own commit.
    ReadAfter { change: Oid, commits: Vec<Oid>, by: String, family: String, fix: Option<Oid>, why: String },
    Refused { change: ChangeId, author: String, why: Refusal, #[serde(default, skip_serializing_if = "Vec::is_empty")] legs: Vec<String> },
    Answered(Proof),
    /// Multiple passing single-test proofs sharing `(place, runner, job, started_ms, ended_ms)`.
    /// On disk when compact writing is enabled, tests reference the journal's `Listed` catalog by index (with run-length spans and sparse overrides).
    PassedBatch(PassedBatch),
    /// What single tests would read at `place`, as digests: those that are not as in the listing before. None: not known.
    /// `guards` are the tests that begin (true) or cease to name a danger with this listing; `gone` those that are no longer there.
    Listed {
        place: Place,
        reads: Vec<(TestId, Option<Digest>)>,
        #[serde(default)]
        guards: Vec<(TestId, bool)>,
        #[serde(default)]
        gone: Vec<TestId>,
    },
    /// The change is out of main by `commit`. The author is told from this row.
    /// `reds` are the tests that were red then and had it among their suspects, where a person took it out: they are asked of
    /// what brings it back.
    TakenOut {
        change: ChangeId,
        commit: Oid,
        because: Because,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reds: Vec<TestId>,
    },
    /// One area was read as a whole at `commit`, by whom. What it removed and joined landed as changes of its own.
    Reread { area: String, commit: Oid, by: String },
    /// A test proves this change, that landed as this commit, guilty. Whether that is right a seat says.
    Found { change: ChangeId, landed: Oid, test: TestId },
    Judged { change: ChangeId, landed: Oid, by: String, right: bool, why: String },
    /// How the hunt behind a red ended. A red without this row is still hunted, or its hunt died.
    Hunted {
        test: TestId,
        first_red: Oid,
        end: Ending,
        /// The change that is behind it, where the hunt found one that stays on main.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guilty: Option<ChangeId>,
        /// What kept it from taking a change out, or from an answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// Not written any more: `through` in `Asked` says it, and a log that has this reads as one that has that.
    Through { change: ChangeId, commit: Oid },
    /// Of an engine from before live had a line of its own. Nobody writes or follows it; a log that holds one still opens.
    LiveMayFollow { commit: Oid },
    /// A part lives: its name, its round since it started, and what it did there, nothing too. One without a beat is dead.
    Beat {
        part: String,
        round: u64,
        did: String,
        /// With a round of tests that has ended, and only then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended: Option<Ended>,
        /// The ended round's counts as numbers, where `did` is its word; absent on beats written before
        /// the field was, whose words [`crate::behind::tally`] still reads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tally: Option<Tally>,
    },
    /// Not written any more. This test was red on `commit` once: asked again there it passed twice.
    Shaky { test: TestId, commit: Oid },
    /// Not written any more: a step of the line that live was to follow. The logs of an engine up to 7 hold them.
    Line(Line),
    /// The change was named to go out at `since_ms` and is on main. Written before the first try, so that no process, however
    /// new, takes it for good, and once more with the reason where it can not go out.
    Stays {
        change: ChangeId,
        by: String,
        since_ms: u64,
        why: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_first: bool,
    },
}

pub(crate) fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One passing single-test entry inside a [`PassedBatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedTest {
    pub test: TestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Digest>,
    /// Set only when this test's `core_ms` differs from its batch's shared `core_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_ms: Option<u64>,
}

/// Multiple passing single-test proofs sharing `(place, runner, job, started_ms, ended_ms)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedBatch {
    pub place: Place,
    pub runner: String,
    pub job: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub core_ms: u64,
    pub tests: Vec<PassedTest>,
}

impl PassedBatch {
    /// Reconstructs the exact [`Proof`] for one entry in this batch.
    fn proof_of(&self, item: &PassedTest) -> Proof {
        Proof {
            check: Check::Test(item.test.clone()),
            place: self.place.clone(),
            answer: Answer::Passed,
            inputs: item.inputs.clone(),
            runner: self.runner.clone(),
            job: self.job.clone(),
            started_ms: self.started_ms,
            ended_ms: self.ended_ms,
            core_ms: item.core_ms.unwrap_or(self.core_ms), tests_ms: 0,
        }
    }

    /// Iterates every [`Proof`] represented by this batch, in order.
    pub fn proofs(&self) -> impl DoubleEndedIterator<Item = Proof> + '_ {
        self.tests.iter().map(|item| self.proof_of(item))
    }
}

impl Event {
    /// The change whose ask this row answers: it is on main, by its own landing or in another one's, or it was sent back.
    pub fn answers(&self) -> Option<&ChangeId> {
        match self {
            Event::Asked(c) if c.through.is_some() => Some(&c.id),
            Event::Landed(l) => Some(&l.change),
            Event::Refused { change, .. } | Event::Through { change, .. } => Some(change),
            _ => None,
        }
    }

    /// Visits every [`Proof`] carried by this event.
    pub fn for_each_proof(&self, mut f: impl FnMut(Proof)) {
        match self {
            Event::Answered(p) => f(p.clone()),
            Event::PassedBatch(b) => b.proofs().for_each(f),
            _ => {}
        }
    }
}

/// So many tests a round asked, and so many of them were answered: the others say nothing, and a round is no proof of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub asked: usize,
    pub answered: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub head: Oid,
    pub passed: u64,
    pub carried: u64,
    pub failed: u64,
    pub unanswered: u64,
    pub due: u64,
    pub late: u64,
    pub red: u64,
    pub skipped: u64,
    pub unread: u64,
}

impl Tally {
    /// Whether the round left nothing out: every test it asked answered, nothing due, late, skipped or
    /// left unread, and no red. The word `fleet land heads --whole-green` reads of a head's last round.
    pub fn whole(&self) -> bool {
        self.due == 0 && self.late == 0 && self.unanswered == 0 && self.red == 0 && self.skipped == 0 && self.unread == 0
    }
}

/// Main's heads less the changes in doubt, as engines up to 7 made them for a live release that never followed one. Read, so that
/// their logs open, and written by nobody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line {
    /// `place` is main's head `of` without these changes. With none left out it is that head itself.
    Begun { place: Place, of: Oid, left_out: Vec<LeftOut> },
    /// A tree made for somebody else, with what it is made of: a test that is green there clears every change in it.
    Made { place: Place, of: Oid, left_out: Vec<LeftOut> },
    /// What the tests that were asked for it would read there. A project may have more tests than these.
    /// `gone`: chosen for a change in the step and not there, because the test itself came with one that is left out.
    Listed {
        commit: Oid,
        reads: Vec<(TestId, Option<Digest>)>,
        #[serde(default)]
        guards: Vec<TestId>,
        #[serde(default)]
        gone: Vec<TestId>,
    },
    /// All of it is green. The row says it whole: it is main's head `of`
    /// without these changes. No `guards`: no test names a danger there, so only its type check speaks for it.
    Proven { place: Place, of: Oid, left_out: Vec<LeftOut>, guards: usize },
    /// The step is given up, and why.
    Dropped { commit: Oid, why: String },
}

/// A change on main that such a step was without.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    pub change: ChangeId,
    /// Its commit on main: a change that went out may come back as another one.
    pub landed: Oid,
    pub why: Why,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// It is out of main by now, or named to go out.
    Goes,
    /// This test is red since a head it is in, and may read it.
    Red(TestId),
    /// It does not merge or build without these, or it may be the one that a test does not pass with without them.
    RestsOn(Vec<ChangeId>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    TookOut,
    /// The test passes on main again.
    Cured,
    /// Red and green on one commit: the test is shaky, nobody is accused.
    Unsteady,
    /// Red before the change already, or no change turns it green: a true red without a guilty change.
    NoChange,
    /// The guilty change is known and stays on main.
    Held,
    NoAnswer,
}

/// One row. It is held once and whoever reads the log shares it: a clone is a pointer, so what a log takes in memory does not
/// grow with its readers. Its fields are [Stamped]'s.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stamped")]
pub struct Entry(Arc<Stamped>);

/// Three folds of a log and their checkpoints keep every landing, each from a read of its own: a landing is held once.
impl From<Stamped> for Entry {
    fn from(row: Stamped) -> Self {
        static LANDED: Once<Stamped> = LazyLock::new(Default::default);
        Self(if matches!(row.event, Event::Landed(_)) { held_once(&LANDED, row) } else { Arc::new(row) })
    }
}

impl std::hash::Hash for Stamped {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.seq, self.at_ms).hash(state);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamped {
    pub seq: u64,
    pub at_ms: u64,
    pub event: Event,
}

impl Entry {
    pub fn new(seq: u64, at_ms: u64, event: Event) -> Self {
        Stamped { seq, at_ms, event }.into()
    }
}

impl Deref for Entry {
    type Target = Stamped;
    fn deref(&self) -> &Stamped {
        &self.0
    }
}

/// For whoever changes a row of its own: a shared one is copied first, and the other holders keep theirs.
impl DerefMut for Entry {
    fn deref_mut(&mut self) -> &mut Stamped {
        Arc::make_mut(&mut self.0)
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

thread_local! {
    /// The test names the checkpoint in hand on this thread has met, by their number ([`names_once`]): the
    /// first holder writes the three words and each later one its number, as [`LandedRef`] does for rows.
    static TESTS: RefCell<Option<TestNames>> = const { RefCell::new(None) };
}

/// The names met inside one checkpoint: by the holder's place and by their number, and the count that
/// numbers them. The writer counts each name it writes whole and the reader counts each it reads, in the
/// same order, so a number means the same test on both sides.
#[derive(Default)]
struct TestNames {
    next: u64,
    by_holder: HashMap<usize, u64>,
    held: HashMap<u64, Arc<[String; 3]>>,
}

/// The number of a test the checkpoint in hand on this thread has already written whole, or `None` when it
/// has not: the holder that gets `None` writes the three words, and the number after it names them.
pub(crate) fn test_number(name: &Arc<[String; 3]>) -> Option<u64> {
    TESTS.with(|t| {
        let mut borrowed = t.borrow_mut();
        let names = borrowed.as_mut()?;
        let holder = Arc::as_ptr(name) as usize;
        if let Some(n) = names.by_holder.get(&holder) {
            return Some(*n);
        }
        let n = names.next;
        names.next += 1;
        names.by_holder.insert(holder, n);
        None
    })
}

/// Records a test a checkpoint's words named, for the numbers that follow it on this thread.
pub(crate) fn test_recorded(name: Arc<[String; 3]>) {
    TESTS.with(|t| {
        if let Some(names) = t.borrow_mut().as_mut() {
            let n = names.next;
            names.next += 1;
            names.held.insert(n, name.clone());
            names.by_holder.insert(Arc::as_ptr(&name) as usize, n);
        }
    });
}

/// The test a checkpoint's number names, read back on the thread that read its words.
pub(crate) fn test_named(n: u64) -> Option<Arc<[String; 3]>> {
    TESTS.with(|t| {
        let names = t.borrow();
        names.as_ref().and_then(|names| names.held.get(&n).cloned())
    })
}

/// Shared handle to a [`Landed`] inside a log [`Entry`]. Cloning bumps the `Arc` count and allocates nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct LandedRef(Entry);

thread_local! {
    /// The landings the checkpoint in hand on this thread has named so far, by their row's number ([`names_once`]).
    static NAMED: RefCell<Option<HashMap<u64, Entry>>> = const { RefCell::new(None) };
}

/// Runs `io`, the write or the read of one checkpoint, with every repeated name it meets written once: the
/// landings, so the first holder writes the row and each later one its number, and the test names, which a day
/// names 650,000 times (kinds.rs:167).
pub(crate) fn names_once<T>(io: impl FnOnce() -> T) -> T {
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            TESTS.with(|t| t.borrow_mut().take());
            NAMED.with(|n| n.borrow_mut().take());
        }
    }
    TESTS.with(|t| *t.borrow_mut() = Some(TestNames::default()));
    NAMED.with(|n| *n.borrow_mut() = Some(HashMap::new()));
    let _ends = Ends;
    io()
}

impl serde::Serialize for LandedRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let named = NAMED.with(|n| {
            n.borrow_mut().as_mut().is_some_and(|rows| match rows.get(&self.0.seq) {
                Some(row) => Arc::ptr_eq(&row.0, &self.0 .0),
                None => {
                    rows.insert(self.0.seq, self.0.clone());
                    false
                }
            })
        });
        if named { s.serialize_u64(self.0.seq) } else { self.0.serialize(s) }
    }
}

impl<'de> serde::Deserialize<'de> for LandedRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> serde::de::Visitor<'de> for Row {
            type Value = LandedRef;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a landing's row, or the number of one named before")
            }
            fn visit_u64<E: serde::de::Error>(self, seq: u64) -> Result<LandedRef, E> {
                let row = NAMED.with(|n| n.borrow().as_ref().and_then(|rows| rows.get(&seq).cloned()));
                row.map(LandedRef).ok_or_else(|| E::custom(format!("landing {seq} was not named before")))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<LandedRef, A::Error> {
                let row = Entry::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                let row = LandedRef::from_entry(&row).ok_or_else(|| serde::de::Error::custom("a row that is no landing"))?;
                NAMED.with(|n| {
                    if let Some(rows) = n.borrow_mut().as_mut() {
                        rows.entry(row.0.seq).or_insert_with(|| row.0.clone());
                    }
                });
                Ok(row)
            }
        }
        d.deserialize_any(Row)
    }
}

impl LandedRef {
    pub fn from_entry(entry: &Entry) -> Option<Self> {
        matches!(entry.event, Event::Landed(_)).then(|| Self(entry.clone()))
    }
}

impl Deref for LandedRef {
    type Target = Landed;
    fn deref(&self) -> &Landed {
        match &self.0.event {
            Event::Landed(l) => l,
            _ => unreachable!("LandedRef only wraps Event::Landed"),
        }
    }
}

impl fmt::Debug for LandedRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

pub trait Log: Send + Sync {
    /// Appends and answers the number. When it returns, a reader sees the entry and a restart keeps it.
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault>;
    /// Appends them all in this order. When it returns a reader sees all of them and a restart keeps them. Cut short by a crash,
    /// a restart keeps the first of them, each whole, or none; whoever asked for the others asks again.
    fn append_all(&self, at_ms: u64, events: Vec<Event>) -> Result<(), Fault> {
        events.into_iter().try_for_each(|event| self.append(at_ms, event).map(drop))
    }
    /// At most `limit` entries numbered above `seq`, oldest first.
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault>;
}

impl<T: Log + ?Sized> Log for &T {
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
        (**self).append(at_ms, event)
    }
    fn append_all(&self, at_ms: u64, events: Vec<Event>) -> Result<(), Fault> {
        (**self).append_all(at_ms, events)
    }
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        (**self).after(seq, limit)
    }
}

/// The log of one repository, held by the one process that lands into it: a JSON line per entry in `open`'s file, or in
/// memory only (`default`), as a test and the scoreboard's toy use it.
#[derive(Debug)]
pub struct Rows {
    shared: Arc<(Mutex<Held>, Condvar)>,
    timer: Option<std::thread::JoinHandle<()>>,
}

impl Default for Rows {
    fn default() -> Self {
        Self { shared: Arc::new((Mutex::new(Held::default()), Condvar::new())), timer: None }
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        let mut held = self.lock();
        held.closed = true;
        let _ = held.flush_waiting();
        self.shared.1.notify_all();
        drop(held);
        if let Some(handle) = self.timer.take() {
            let _ = handle.join();
        }
    }
}

/// What the refusal of a second writer says.
pub const HELD: &str = "another process writes this log";

/// A log is short up to here: half a second to read. The old one is closed whole beside it.
const SHORT: u64 = 128 << 20;
/// One day in milliseconds, for pruning packed closed logs.
const DAY_MS: u64 = 86_400_000;

/// Maximum passing single-test rows held before writing them as a batch.
const PASS_MAX_ROWS: usize = 512;
/// Longest wait before held passes are written to disk on their own.
const PASS_MAX_WAIT_MS: u64 = 2_000;

#[derive(Debug, Default)]
struct Held {
    /// By number, which a row keeps while this lives. In the file they are counted anew when it is folded.
    rows: Vec<Entry>,
    file: Option<File>,
    path: PathBuf,
    /// Good for the file it was taken on, whatever has the name now: see [Held::stands].
    _lock: Option<LockGuard>,
    /// Bytes of whole lines in the file.
    len: u64,
    /// So long it may be, and at this length it is folded.
    short: u64,
    fold_at: u64,
    /// Days to keep packed closed logs (`*.until-*.zst`) beside the active log.
    /// None until somebody who knows the project says how many days of packs it keeps.
    keep_days: Option<u64>,
    /// The file ends in half a line that could not be cut off: nothing may follow it.
    torn: bool,
    /// Catalog of tests observed from `Event::Listed` rows already written to the current file.
    catalog: Catalog,
    /// When true, writes emit `Event::PassedBatch` and catalog-indexed `Landed`/`Listed` rows,
    /// and buffer passing single-test answers across writes up to `pass_max_rows` / `pass_max_wait_ms`.
    /// Always true in `Rows::open`; the reader accepts both long and short rows.
    compact_write: bool,
    /// Phase 2: readers accept digest-table + RLE `read_runs`/`input_runs` rows, and writes emit them
    /// to cut `Listed` and `PassedBatch` wire size ~15x. On wherever `compact_write` is (every
    /// `Rows::open`); `open_legacy` and `FLEET_LAND_LOG_P25=1` still write `reads`/`inputs`.
    compact_digests: bool,
    /// Passing single-test answers whose append returned already, waiting to be compacted and written to disk.
    /// Never dropped on a failed write: stays ahead of any later row and flushes before readers see the tip.
    waiting: Vec<(u64, Event)>,
    /// When the oldest pass currently in `waiting` arrived (for the idle flush timer).
    waiting_since: Option<Instant>,
    /// True after a write failure while `waiting` is still owed, so new passes flush before buffering more.
    flush_failed: bool,
    /// 0 uses `PASS_MAX_ROWS` / `PASS_MAX_WAIT_MS`.
    pass_max_rows: usize,
    pass_max_wait_ms: u64,
    closed: bool,
    #[cfg(test)]
    full: bool,
}

fn is_pass(event: &Event) -> Option<&TestId> {
    match event {
        Event::Answered(Proof { check: Check::Test(t), answer: Answer::Passed, .. }) => Some(t),
        _ => None,
    }
}

fn pass_batch_key(event: &Event) -> Option<(&Place, &str, &str, u64, u64)> {
    match event {
        Event::Answered(p) => Some((&p.place, p.runner.as_str(), p.job.as_str(), p.started_ms, p.ended_ms)),
        _ => None,
    }
}

fn spawn_timer(shared: Arc<(Mutex<Held>, Condvar)>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("land-log-flush".into())
        .spawn(move || {
            let (lock, cv) = &*shared;
            let mut held = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if held.closed {
                    return;
                }
                let Some(since) = held.waiting_since else {
                    held = cv.wait(held).unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                let wait = Duration::from_millis(if held.pass_max_wait_ms == 0 { PASS_MAX_WAIT_MS } else { held.pass_max_wait_ms });
                let elapsed = since.elapsed();
                if elapsed >= wait {
                    if let Err(Fault(why)) = held.flush_waiting() {
                        eprintln!("the log did not flush buffered passes: {why}");
                        // Back off for one full wait window so a full disk does not spin.
                        held.waiting_since = Some(Instant::now());
                    } else {
                        cv.notify_all();
                    }
                    continue;
                }
                let (next, _) = cv.wait_timeout(held, wait - elapsed).unwrap_or_else(PoisonError::into_inner);
                held = next;
            }
        })
        .expect("spawn land-log-flush timer thread")
}

/// Deterministic append-only catalog of tests observed from `Event::Listed` rows in a single JSONL stream.
/// Indices are assigned in exact order of first appearance and never change within the stream.
#[derive(Debug, Default, Clone, Serialize)]
pub(crate) struct Catalog {
    tests: Vec<TestId>,
    /// Rebuilt from `tests` on every load: a `TestId` is no JSON object key, so the map itself never serializes.
    #[serde(skip_serializing)]
    index: HashMap<TestId, u32>,
    digests: Vec<Option<Digest>>,
}

impl<'de> Deserialize<'de> for Catalog {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            tests: Vec<TestId>,
            digests: Vec<Option<Digest>>,
        }
        let wire = Wire::deserialize(d)?;
        let mut digests = wire.digests;
        // A torn snapshot may carry mismatched halves; `digests[idx]` is indexed by test position.
        digests.resize(wire.tests.len(), None);
        let mut catalog = Catalog { tests: wire.tests, index: HashMap::new(), digests };
        catalog.reindex();
        Ok(catalog)
    }
}

impl Catalog {
    /// `index` is `tests`' positions; a snapshot carries only the ordered names and digests.
    fn reindex(&mut self) {
        self.index = self.tests.iter().enumerate().map(|(i, t)| (t.clone(), i as u32)).collect();
    }
}

impl Catalog {
    pub(crate) fn observe_listed(&mut self, reads: &[(TestId, Option<Digest>)], gone: &[TestId]) {
        for (test, digest) in reads {
            if let Some(&idx) = self.index.get(test) {
                self.digests[idx as usize] = digest.clone();
            } else if let Ok(idx) = u32::try_from(self.tests.len()) {
                self.tests.push(test.clone());
                self.digests.push(digest.clone());
                self.index.insert(test.clone(), idx);
            }
        }
        for test in gone {
            if let Some(&idx) = self.index.get(test) {
                self.digests[idx as usize] = None;
            }
        }
    }

    fn encode_ref(&self, test: &TestId) -> TestRef {
        match self.index.get(test) {
            Some(&idx) => TestRef::Idx(idx),
            None => TestRef::Full(test.clone()),
        }
    }

    fn decode_ref(&self, r: TestRef) -> Result<TestId, String> {
        match r {
            TestRef::Idx(idx) => self.tests.get(idx as usize).cloned().ok_or_else(|| format!("unknown catalog test index {idx}")),
            TestRef::Full(test) => Ok(test),
        }
    }

    /// Encodes `reads` in exact order as a per-row unique digest table plus RLE spans `(TestSpan, Option<digest_idx>)`.
    /// Contiguous catalog index runs of length >= 2 sharing the same digest collapse into `TestSpan::Range(start, count)`.
    fn encode_read_runs(&self, reads: &[(TestId, Option<Digest>)]) -> (Vec<Digest>, Vec<(TestSpan, Option<u32>)>) {
        let mut digests: Vec<Digest> = Vec::new();
        let mut dig_index: HashMap<&str, u32> = HashMap::new();
        let refs: Vec<(TestRef, Option<u32>)> = reads
            .iter()
            .map(|(t, d)| (self.encode_ref(t), intern_digest(d.as_deref(), &mut digests, &mut dig_index)))
            .collect();
        let mut runs: Vec<(TestSpan, Option<u32>)> = Vec::new();
        let mut i = 0;
        while i < refs.len() {
            match &refs[i] {
                (TestRef::Idx(start), di) => {
                    let (start, di) = (*start, *di);
                    let mut j = i + 1;
                    while j < refs.len() {
                        if let (TestRef::Idx(next), next_di) = &refs[j] {
                            if *next_di == di && start.checked_add((j - i) as u32) == Some(*next) {
                                j += 1;
                                continue;
                            }
                        }
                        break;
                    }
                    let count = (j - i) as u32;
                    let span = if count >= 2 { TestSpan::Range(start, count) } else { TestSpan::Idx(start) };
                    runs.push((span, di));
                    i = j;
                }
                (TestRef::Full(t), di) => {
                    runs.push((TestSpan::Full(t.clone()), *di));
                    i += 1;
                }
            }
        }
        (digests, runs)
    }

    fn decode_reads(
        &self,
        reads: Vec<(TestRef, Option<Digest>)>,
        digests: Vec<Digest>,
        read_runs: Vec<(TestSpan, Option<u32>)>,
    ) -> Result<Vec<(TestId, Option<Digest>)>, String> {
        if read_runs.is_empty() {
            if !digests.is_empty() {
                return Err("listed row carries digests without read_runs".into());
            }
            return reads.into_iter().map(|(r, d)| Ok((self.decode_ref(r)?, d))).collect();
        }
        if !reads.is_empty() {
            return Err("listed row carries both reads and read_runs".into());
        }
        let mut out: Vec<(TestId, Option<Digest>)> = Vec::new();
        for (span, dig_idx) in read_runs {
            let digest = match dig_idx {
                None => None,
                Some(di) => Some(digests.get(di as usize).cloned().ok_or_else(|| format!("unknown listed digest index {di}"))?),
            };
            match span {
                TestSpan::Idx(idx) => {
                    let test = self.tests.get(idx as usize).cloned().ok_or_else(|| format!("unknown catalog test index {idx}"))?;
                    out.push((test, digest));
                }
                TestSpan::Range(start, count) => {
                    let end = start.checked_add(count).ok_or_else(|| format!("catalog range overflow: {start}+{count}"))? as usize;
                    if end > self.tests.len() {
                        return Err(format!("catalog range {start}..{end} out of bounds (len {})", self.tests.len()));
                    }
                    out.reserve(count as usize);
                    for test in &self.tests[start as usize..end] {
                        out.push((test.clone(), digest.clone()));
                    }
                }
                TestSpan::Full(test) => {
                    out.push((test, digest));
                }
            }
        }
        Ok(out)
    }

    fn encode_batch(&self, batch: &PassedBatch, compact_digests: bool) -> WirePassedBatch {
        let mut refs: Vec<TestRef> = Vec::with_capacity(batch.tests.len());
        let mut raw_inputs: Vec<(u32, Option<Digest>)> = Vec::new();
        let mut cores: Vec<(u32, u64)> = Vec::new();
        for (pos, item) in batch.tests.iter().enumerate() {
            let pos_u32 = pos as u32;
            match self.index.get(&item.test) {
                Some(&idx) => {
                    refs.push(TestRef::Idx(idx));
                    if self.digests[idx as usize] != item.inputs {
                        raw_inputs.push((pos_u32, item.inputs.clone()));
                    }
                }
                None => {
                    refs.push(TestRef::Full(item.test.clone()));
                    if item.inputs.is_some() {
                        raw_inputs.push((pos_u32, item.inputs.clone()));
                    }
                }
            }
            if let Some(core_ms) = item.core_ms {
                if core_ms != batch.core_ms {
                    cores.push((pos_u32, core_ms));
                }
            }
        }
        // Run-length compress contiguous catalog index runs of length >= 3 into `[start, count]`.
        let mut spans: Vec<TestSpan> = Vec::with_capacity(refs.len());
        let mut i = 0;
        while i < refs.len() {
            match &refs[i] {
                TestRef::Idx(start) => {
                    let start = *start;
                    let mut j = i + 1;
                    while j < refs.len() {
                        if let TestRef::Idx(next) = refs[j] {
                            if start.checked_add((j - i) as u32) == Some(next) {
                                j += 1;
                                continue;
                            }
                        }
                        break;
                    }
                    let count = (j - i) as u32;
                    if count >= 3 {
                        spans.push(TestSpan::Range(start, count));
                    } else {
                        for r in &refs[i..j] {
                            if let TestRef::Idx(idx) = *r {
                                spans.push(TestSpan::Idx(idx));
                            }
                        }
                    }
                    i = j;
                }
                TestRef::Full(t) => {
                    spans.push(TestSpan::Full(t.clone()));
                    i += 1;
                }
            }
        }
        let (inputs, digests, input_runs) = if compact_digests && !raw_inputs.is_empty() {
            let (digests, runs) = encode_input_runs(&raw_inputs);
            (Vec::new(), digests, runs)
        } else {
            (raw_inputs, Vec::new(), Vec::new())
        };
        WirePassedBatch {
            place: batch.place.clone(),
            runner: batch.runner.clone(),
            job: batch.job.clone(),
            started_ms: batch.started_ms,
            ended_ms: batch.ended_ms,
            core_ms: batch.core_ms,
            tests: spans,
            inputs,
            digests,
            input_runs,
            cores,
        }
    }

    fn decode_batch(&self, wire: WirePassedBatch) -> Result<PassedBatch, String> {
        let mut tests: Vec<PassedTest> = Vec::new();
        for span in wire.tests {
            match span {
                TestSpan::Idx(idx) => {
                    let i = idx as usize;
                    let test = self.tests.get(i).cloned().ok_or_else(|| format!("unknown catalog test index {idx}"))?;
                    tests.push(PassedTest { test, inputs: self.digests[i].clone(), core_ms: None });
                }
                TestSpan::Range(start, count) => {
                    let end = start.checked_add(count).ok_or_else(|| format!("catalog range overflow: {start}+{count}"))? as usize;
                    if end > self.tests.len() {
                        return Err(format!("catalog range {start}..{end} out of bounds (len {})", self.tests.len()));
                    }
                    tests.reserve(count as usize);
                    for i in start as usize..end {
                        tests.push(PassedTest { test: self.tests[i].clone(), inputs: self.digests[i].clone(), core_ms: None });
                    }
                }
                TestSpan::Full(test) => {
                    tests.push(PassedTest { test, inputs: None, core_ms: None });
                }
            }
        }
        if wire.input_runs.is_empty() {
            if !wire.digests.is_empty() {
                return Err("passed_batch carries digests without input_runs".into());
            }
            for (pos, inputs) in wire.inputs {
                let item = tests.get_mut(pos as usize).ok_or_else(|| format!("batch inputs override position {pos} out of bounds"))?;
                item.inputs = inputs;
            }
        } else {
            if !wire.inputs.is_empty() {
                return Err("passed_batch carries both inputs and input_runs".into());
            }
            for (span, dig_idx) in wire.input_runs {
                let digest = match dig_idx {
                    None => None,
                    Some(di) => Some(wire.digests.get(di as usize).cloned().ok_or_else(|| format!("unknown batch digest index {di}"))?),
                };
                match span {
                    PosSpan::Pos(pos) => {
                        let item = tests.get_mut(pos as usize).ok_or_else(|| format!("batch input_runs position {pos} out of bounds"))?;
                        item.inputs = digest;
                    }
                    PosSpan::Range(start, count) => {
                        let end = start.checked_add(count).ok_or_else(|| format!("batch input_runs range overflow: {start}+{count}"))? as usize;
                        if end > tests.len() {
                            return Err(format!("batch input_runs range {start}..{end} out of bounds (len {})", tests.len()));
                        }
                        for item in &mut tests[start as usize..end] {
                            item.inputs = digest.clone();
                        }
                    }
                }
            }
        }
        for (pos, core_ms) in wire.cores {
            let item = tests.get_mut(pos as usize).ok_or_else(|| format!("batch core_ms override position {pos} out of bounds"))?;
            item.core_ms = (core_ms != wire.core_ms).then_some(core_ms);
        }
        Ok(PassedBatch {
            place: wire.place,
            runner: wire.runner,
            job: wire.job,
            started_ms: wire.started_ms,
            ended_ms: wire.ended_ms,
            core_ms: wire.core_ms,
            tests,
        })
    }
}

/// Interns an optional digest string into a per-row unique digest table, returning its index.
fn intern_digest<'a>(digest: Option<&'a str>, digests: &mut Vec<Digest>, dig_index: &mut HashMap<&'a str, u32>) -> Option<u32> {
    let s = digest?;
    if let Some(&di) = dig_index.get(s) {
        return Some(di);
    }
    let di = u32::try_from(digests.len()).ok()?;
    digests.push(s.into());
    dig_index.insert(s, di);
    Some(di)
}

/// Encodes per-position input overrides as a per-row unique digest table plus RLE position spans.
fn encode_input_runs(inputs: &[(u32, Option<Digest>)]) -> (Vec<Digest>, Vec<(PosSpan, Option<u32>)>) {
    let mut digests: Vec<Digest> = Vec::new();
    let mut dig_index: HashMap<&str, u32> = HashMap::new();
    let indexed: Vec<(u32, Option<u32>)> = inputs
        .iter()
        .map(|(pos, d)| (*pos, intern_digest(d.as_deref(), &mut digests, &mut dig_index)))
        .collect();
    let mut runs: Vec<(PosSpan, Option<u32>)> = Vec::new();
    let mut i = 0;
    while i < indexed.len() {
        let (start, di) = indexed[i];
        let mut j = i + 1;
        while j < indexed.len() && indexed[j].1 == di && start.checked_add((j - i) as u32) == Some(indexed[j].0) {
            j += 1;
        }
        let count = (j - i) as u32;
        let span = if count >= 2 { PosSpan::Range(start, count) } else { PosSpan::Pos(start) };
        runs.push((span, di));
        i = j;
    }
    (digests, runs)
}

/// Compact test reference on disk: catalog integer index, or inline `[part, program, name]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum TestRef {
    Idx(u32),
    Full(TestId),
}

/// Compact test span in `WirePassedBatch` and `WireListed.read_runs`: single index, `[start, count]` contiguous range, or inline `TestId`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum TestSpan {
    Idx(u32),
    Range(u32, u32),
    Full(TestId),
}

/// Compact position span in `WirePassedBatch.input_runs`: single position or `[start, count]` contiguous range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum PosSpan {
    Pos(u32),
    Range(u32, u32),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireLanded {
    change: ChangeId,
    author: String,
    place: Place,
    touched: Touched,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chosen: Vec<TestRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    none_owed: Option<NoneOwed>,
    asked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    waited: Vec<Waited>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    undoes: Option<ChangeId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lines: Option<LineCounts>,
    #[serde(default, skip_serializing_if = "crate::kinds::none_of_it")]
    reader_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    looked_at: Option<Place>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireListed {
    place: Place,
    #[serde(default)]
    reads: Vec<(TestRef, Option<Digest>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    digests: Vec<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    read_runs: Vec<(TestSpan, Option<u32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guards: Vec<(TestRef, bool)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    gone: Vec<TestRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireLineListed {
    commit: Oid,
    #[serde(default)]
    reads: Vec<(TestRef, Option<Digest>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    digests: Vec<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    read_runs: Vec<(TestSpan, Option<u32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guards: Vec<TestRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    gone: Vec<TestRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WirePassedBatch {
    place: Place,
    runner: String,
    job: String,
    started_ms: u64,
    ended_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    core_ms: u64,
    tests: Vec<TestSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<(u32, Option<Digest>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    digests: Vec<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    input_runs: Vec<(PosSpan, Option<u32>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cores: Vec<(u32, u64)>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum WireLineOut {
    Listed(WireLineListed),
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum WireEventOut {
    Landed(WireLanded),
    Listed(WireListed),
    PassedBatch(WirePassedBatch),
    Line(WireLineOut),
}

#[derive(Deserialize)]
struct WireLineIn {
    #[serde(default)]
    listed: Option<WireLineListed>,
}

#[derive(Deserialize)]
struct DecodeEvent {
    #[serde(default)]
    landed: Option<WireLanded>,
    #[serde(default)]
    listed: Option<WireListed>,
    #[serde(default)]
    passed_batch: Option<WirePassedBatch>,
    #[serde(default)]
    line: Option<WireLineIn>,
}

/// Groups passing single-test `Event::Answered` rows within each contiguous run of `Event::Answered`
/// into `Event::PassedBatch` rows when 2 or more share `(place, runner, job, started_ms, ended_ms)`.
fn compact_events(events: Vec<Event>) -> Vec<Event> {
    if events.len() < 2 {
        return events;
    }
    type BatchKey = (Oid, Oid, Oid, String, String, u64, u64);
    let mut out = Vec::with_capacity(events.len());
    let mut it = events.into_iter().peekable();
    while let Some(ev) = it.next() {
        if !matches!(ev, Event::Answered(_)) {
            out.push(ev);
            continue;
        }
        // A run ends before a second answer of one check: grouping moves rows, and the two must keep their order.
        let mut seen = std::collections::HashSet::new();
        if let Event::Answered(p) = &ev {
            seen.insert(p.check.clone());
        }
        let mut run = vec![ev];
        while let Some(Event::Answered(p)) = it.peek() {
            if !seen.insert(p.check.clone()) {
                break;
            }
            run.push(it.next().unwrap());
        }
        if run.len() < 2 {
            out.extend(run);
            continue;
        }
        let mut groups: Vec<(Place, String, String, u64, u64, Vec<Proof>)> = Vec::new();
        let mut index: HashMap<BatchKey, usize> = HashMap::new();
        let mut other: Vec<Event> = Vec::new();
        for ev in run {
            let Event::Answered(p) = ev else { unreachable!() };
            if p.answer == Answer::Passed && matches!(p.check, Check::Test(_)) {
                let key: BatchKey = (
                    p.place.commit.clone(),
                    p.place.tree.clone(),
                    p.place.parent.clone(),
                    p.runner.clone(),
                    p.job.clone(),
                    p.started_ms,
                    p.ended_ms,
                );
                if let Some(&g) = index.get(&key) {
                    groups[g].5.push(p);
                } else {
                    let g = groups.len();
                    index.insert(key, g);
                    let (place, runner, job, started_ms, ended_ms) = (p.place.clone(), p.runner.clone(), p.job.clone(), p.started_ms, p.ended_ms);
                    groups.push((place, runner, job, started_ms, ended_ms, vec![p]));
                }
            } else {
                other.push(Event::Answered(p));
            }
        }
        for (place, runner, job, started_ms, ended_ms, mut proofs) in groups {
            if proofs.len() == 1 {
                out.push(Event::Answered(proofs.pop().unwrap()));
                continue;
            }
            let core_ms = proofs[0].core_ms;
            let tests = proofs
                .into_iter()
                .map(|p| {
                    let Check::Test(test) = p.check else { unreachable!() };
                    PassedTest {
                        test,
                        inputs: p.inputs,
                        core_ms: (p.core_ms != core_ms).then_some(p.core_ms),
                    }
                })
                .collect();
            out.push(Event::PassedBatch(PassedBatch { place, runner, job, started_ms, ended_ms, core_ms, tests }));
        }
        out.extend(other);
    }
    out
}

/// Buffered reader size for scanning landing and unread logs.
pub(crate) const SCAN_BUF_BYTES: usize = 256 << 10;

/// Prefix and suffix byte-probe length for fail-closed incremental log caches.
const PROBE_BYTES: usize = 64;

/// File identity + modification stamp used to validate incremental log caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
    #[cfg(unix)]
    pub(crate) mtime_s: i64,
    #[cfg(unix)]
    pub(crate) mtime_ns: i64,
    #[cfg(unix)]
    pub(crate) ctime_s: i64,
    #[cfg(unix)]
    pub(crate) ctime_ns: i64,
    #[cfg(not(unix))]
    pub(crate) modified: Option<std::time::SystemTime>,
}

impl FileStamp {
/// own-stamp: the land log's own record of a file, cfg(unix) about dev and ino
    pub(crate) fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            mtime_s: meta.mtime(),
            #[cfg(unix)]
            mtime_ns: meta.mtime_nsec(),
            #[cfg(unix)]
            ctime_s: meta.ctime(),
            #[cfg(unix)]
            ctime_ns: meta.ctime_nsec(),
            #[cfg(not(unix))]
            modified: meta.modified().ok(),
        }
    }

    pub(crate) fn same_inode(self, other: Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino
        }
        #[cfg(not(unix))]
        {
            let _ = other;
            true
        }
    }
}

struct FileCursor {
    stamp: FileStamp,
    read_to: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
}

impl FileCursor {
    fn new(stamp: FileStamp) -> Self {
        Self { stamp, read_to: 0, head_probe: Vec::new(), tail_probe: Vec::new() }
    }

}

type CacheSlot<V> = Mutex<Option<(FileCursor, V)>>;

/// Bounded LRU cache keyed by file path for fail-closed incremental log readers.
pub(crate) struct IncrementalCache<S> {
    inner: std::sync::Arc<Mutex<BoundedMap<S>>>,
}

struct BoundedMap<V> {
    cap: usize,
    /// By path, with when it was last asked for.
    entries: std::collections::HashMap<PathBuf, (std::time::Instant, std::sync::Arc<CacheSlot<V>>)>,
    /// Paths a live reader still holds, by how many hold them.
    held: std::collections::HashMap<PathBuf, u32>,
}

impl<V> BoundedMap<V> {
    fn new(cap: usize) -> Self {
        Self { cap, entries: std::collections::HashMap::new(), held: std::collections::HashMap::new() }
    }

    fn slot(&mut self, path: &Path) -> std::sync::Arc<CacheSlot<V>> {
        let now = std::time::Instant::now();
        if let Some((t, slot)) = self.entries.get_mut(path) {
            *t = now;
            return std::sync::Arc::clone(slot);
        }
        let slot = std::sync::Arc::new(Mutex::new(None));
        self.entries.insert(path.to_path_buf(), (now, std::sync::Arc::clone(&slot)));
        while self.entries.len() > self.cap {
            let Some(oldest) = self.entries.iter().filter(|(p, _)| !self.held.contains_key(p.as_path())).min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
        slot
    }
}

impl<S: Default + Send + 'static> IncrementalCache<S> {
    pub(crate) fn new(cap: usize) -> Self {
        let inner = std::sync::Arc::new(Mutex::new(BoundedMap::<S>::new(cap)));
        fleetd_infra::heap::sweep_shared(&inner, |held| held.entries.retain(|p, (t, _)| held.held.contains_key(p.as_path()) || t.elapsed() < fleetd_infra::filecache::IDLE));
        Self { inner }
    }

    #[cfg(test)]
    pub(crate) fn entries_len(&self) -> usize {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner).entries.len()
    }

    pub(crate) fn clone(&self) -> Self {
        Self { inner: std::sync::Arc::clone(&self.inner) }
    }

    pub(crate) fn hold(&self, path: &Path) {
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner).held.entry(path.to_path_buf()).or_default() += 1;
    }

    pub(crate) fn release(&self, path: &Path) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = inner.held.get_mut(path) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                inner.held.remove(path);
            }
        }
    }

    /// Refreshes `path`'s cached state (0-parse on unchanged stat + probes, delta-only on append, full rebuild on
    /// shrink/inode-swap/probe-mismatch) and returns `render(&state)`. Per-path locking prevents concurrent readers
    /// from evicting a live entry and rescanning the whole log from byte 0. Errors clear the slot and fail closed.
    pub(crate) fn read<R>(
        &self,
        path: &Path,
        scan_delta: impl FnOnce(&mut File, &mut u64, &mut S) -> Result<(), Fault>,
        render: impl FnOnce(&S) -> R,
    ) -> Result<R, Fault> {
        let fault = |e: std::io::Error| Fault(format!("{}: {e}", path.display()));
        let slot = self.inner.lock().unwrap_or_else(PoisonError::into_inner).slot(path);
        let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let clear = |guard: &mut Option<(FileCursor, S)>| {
            *guard = None;
        };
        let mut file = match File::open(path) { // fail-open-allow: the error goes out with the path
            Ok(f) => f,
            Err(e) => { clear(&mut guard); return Err(fault(e)); }
        };
        let stamp = match file.metadata() {
            Ok(m) => FileStamp::of(&m),
            Err(e) => { clear(&mut guard); return Err(fault(e)); }
        };
        let probes_ok = |file: &mut File, cur: &FileCursor| {
            read_probes(file, cur.read_to).ok().is_some_and(|(h, t)| h == cur.head_probe && t == cur.tail_probe)
        };
        let (mut cur, mut state) = match guard.take() {
            Some((cur, cached)) if cur.stamp == stamp && probes_ok(&mut file, &cur) => {
                let out = render(&cached);
                *guard = Some((cur, cached));
                return Ok(out);
            }
            Some((mut cur, cached)) if cur.stamp.same_inode(stamp) && stamp.len == cur.read_to && probes_ok(&mut file, &cur) => {
                cur.stamp = stamp;
                let out = render(&cached);
                *guard = Some((cur, cached));
                return Ok(out);
            }
            Some((mut cur, cached)) if cur.stamp.same_inode(stamp) && stamp.len > cur.read_to && probes_ok(&mut file, &cur) => {
                cur.stamp = stamp;
                (cur, cached)
            }
            _ => (FileCursor::new(stamp), S::default()),
        };
        scan_delta(&mut file, &mut cur.read_to, &mut state)?;
        if let Ok(meta) = file.metadata() {
            let post = FileStamp::of(&meta);
            if post.same_inode(stamp) && post.len == cur.read_to {
                cur.stamp = post;
            }
        }
        let (head, tail) = read_probes(&mut file, cur.read_to).map_err(fault)?;
        cur.head_probe = head;
        cur.tail_probe = tail;
        let out = render(&state);
        *guard = Some((cur, state));
        Ok(out)
    }
}

impl<S> std::fmt::Debug for IncrementalCache<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let paths = self.inner.lock().unwrap_or_else(PoisonError::into_inner).entries.len();
        f.debug_struct("IncrementalCache").field("paths", &paths).finish()
    }
}

/// First and last `PROBE_BYTES` of `[0..read_to)` for fail-closed prefix/suffix verification.
pub(crate) fn read_probes(file: &mut File, read_to: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let n = (read_to as usize).min(PROBE_BYTES);
    if n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; n];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut head)?;
    if read_to <= PROBE_BYTES as u64 {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; n];
    file.seek(SeekFrom::Start(read_to - n as u64))?;
    file.read_exact(&mut tail)?;
    Ok((head, tail))
}

pub(crate) fn scan_checkpoint(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".scan.ckpt");
    std::path::PathBuf::from(name)
}

pub(crate) fn watch_checkpoint(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".watch.ckpt");
    std::path::PathBuf::from(name)
}

pub(crate) fn landings_checkpoint(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".landings.ckpt");
    std::path::PathBuf::from(name)
}

pub(crate) fn ser_pairs<K: serde::Serialize, V: serde::Serialize, S: serde::Serializer>(
    map: &std::collections::BTreeMap<K, V>,
    s: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&map.iter().collect::<Vec<_>>(), s)
}

/// [`ser_pairs`] for a `HashMap`. Pairs are written key-ordered: a `HashMap`'s own order is the hash seed's, so
/// an unsorted write would put a different byte stream in every checkpoint (and in [`fold_code`]'s sample) for
/// the same state.
pub(crate) fn ser_pairs_hash<K: serde::Serialize + Ord, V: serde::Serialize, S: serde::Serializer>(
    map: &std::collections::HashMap<K, V>,
    s: S,
) -> Result<S::Ok, S::Error> {
    let mut pairs: Vec<(&K, &V)> = map.iter().collect();
    pairs.sort_by_key(|pair| pair.0);
    serde::Serialize::serialize(&pairs, s)
}

/// A `HashSet` written in order, as [`ser_pairs`] writes a map: a checkpoint payload that names the same
/// members must name them the same way every process, since a `HashSet`'s own order is the hash seed's. The
/// read side is the derived `HashSet` one: a sequence is a sequence whether sorted or not.
pub(crate) fn ser_set<T: serde::Serialize + Ord, S: serde::Serializer>(
    set: &std::collections::HashSet<T>,
    s: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&set.iter().collect::<std::collections::BTreeSet<_>>(), s)
}

/// [`ser_pairs`]'s read side, into a `BTreeMap`.
pub(crate) fn de_pairs<'de, K, V, D>(d: D) -> Result<std::collections::BTreeMap<K, V>, D::Error>
where
    K: serde::de::DeserializeOwned + Ord,
    V: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    <Vec<(K, V)> as serde::Deserialize>::deserialize(d).map(|v| v.into_iter().collect())
}

/// [`de_pairs`] into a `HashMap`.
pub(crate) fn de_pairs_hash<'de, K, V, D>(d: D) -> Result<std::collections::HashMap<K, V>, D::Error>
where
    K: serde::de::DeserializeOwned + Eq + std::hash::Hash,
    V: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    <Vec<(K, V)> as serde::Deserialize>::deserialize(d).map(|v| v.into_iter().collect())
}

/// The identity a scan checkpoint carries for `stamp`: device and inode first — the two an append-only file
/// keeps, and all a reader compares (`identity[..2]`, as the task union's `within_tail` does) — then the rest of
/// the stamp for the record. Off unix there is no device or inode: the pair is two zeros, which always compares
/// equal, and the offset and byte probes carry the proof, as `FileStamp::same_inode` already answers `true`.
pub(crate) fn scan_ident(stamp: &FileStamp) -> Vec<i64> {
    #[cfg(unix)]
    {
        vec![stamp.dev as i64, stamp.ino as i64, stamp.len as i64, stamp.mtime_s, stamp.mtime_ns, stamp.ctime_s, stamp.ctime_ns]
    }
    #[cfg(not(unix))]
    {
        let _ = stamp;
        vec![0, 0]
    }
}

/// The payload of a scan checkpoint of `path`: `head` as its first line, then each row serialized a line, as
/// the file writes them. The head carries the byte probes and counts that prove and continue the scan.
pub(crate) fn scan_ckpt_payload<H: serde::Serialize, R: serde::Serialize>(head: &H, rows: &[R]) -> Result<Vec<u8>, String> {
    let mut payload = serde_json::to_vec(head).map_err(|e| e.to_string())?;
    payload.push(b'\n');
    for row in rows {
        payload.extend_from_slice(&serde_json::to_vec(row).map_err(|e| e.to_string())?);
        payload.push(b'\n');
    }
    Ok(payload)
}

/// The digest of the program that folds the landing log's scan checkpoints: the whole text of each file the folds are written in, and what they make of [`crate::heads::sample_fold`]'s rows.
fn fold_code() -> &'static str {
    static CODE: LazyLock<String> = LazyLock::new(|| {
        fleetd_infra::crypto::digest_of_each([
            include_str!("heads.rs"),
            include_str!("log.rs"),
            include_str!("kinds.rs"),
            include_str!("lands.rs"),
            include_str!("watch.rs"),
            include_str!("bad.rs"),
            include_str!("clocks.rs"),
            include_str!("speed.rs"),
            include_str!("lints.rs"),
            include_str!("answered.rs"),
            include_str!("joined.rs"),
            include_str!("readers.rs"),
            include_str!("behind.rs"),
            &crate::heads::sample_fold(),
        ])
    });
    &CODE
}

/// What a checkpoint of `fold` says wrote it: the fold, and the digest of the fold's own code ([`fold_code`]). Another program with the
/// same fold code folds the same, so a release that changes nothing here goes on from where the one before it stood; one that
/// changes any of it refuses the checkpoint by its header and reads the log whole.
pub(crate) fn fold_stamp(fold: &str) -> String {
    format!("fleetd-land::{fold} {}", fold_code())
}

/// `path`'s scan checkpoint when `stamp` wrote it and its cursor still names this file — same device and inode, no shorter
/// than the offset it folded to — as (offset, payload). The caller proves the prefix with the probes its payload head
/// carries; anything else is no checkpoint and the scan reads the file whole, never a wrong state.
pub(crate) fn scan_ckpt(path: &Path, file: &mut File, stamp: &str) -> Option<(u64, Vec<u8>)> {
    scan_ckpt_at(&scan_checkpoint(path), path, file, stamp)
}

pub(crate) fn scan_ckpt_at(ckpt: &Path, path: &Path, file: &mut File, stamp: &str) -> Option<(u64, Vec<u8>)> {
    let cp = fleetd_infra::checkpoint::load_stamped(ckpt, stamp).ok()?;
    let cursor = cp.cursors.iter().find(|c| c.path == path.to_string_lossy().as_ref())?;
    let stamp = FileStamp::of(&file.metadata().ok()?);
    let ident = scan_ident(&stamp);
    if cursor.identity.len() < 2 || ident.len() < 2 || cursor.identity[..2] != ident[..2] || stamp.len < cursor.offset {
        return None;
    }
    Some((cursor.offset, cp.payload))
}

/// Writes `payload` as `path`'s scan checkpoint through `read_to`, one cursor naming the file's device, inode
/// and offset. Best-effort is the caller's policy: a checkpoint that cannot be written costs the next cold
/// scan a whole read, never a wrong one.
pub(crate) fn save_scan_ckpt(path: &Path, file: &mut File, read_to: u64, stamp: &str, payload: &[u8]) -> Result<(), String> {
    save_scan_ckpt_at(&scan_checkpoint(path), path, file, read_to, stamp, payload)
}

/// [`save_scan_ckpt`] writing to the checkpoint file `ckpt` instead of `path`'s own [`scan_checkpoint`].
pub(crate) fn save_scan_ckpt_at(ckpt: &Path, path: &Path, file: &mut File, read_to: u64, stamp: &str, payload: &[u8]) -> Result<(), String> {
    let meta = FileStamp::of(&file.metadata().map_err(|e| e.to_string())?);
    let cursor = fleetd_infra::checkpoint::Cursor {
        path: path.to_string_lossy().into_owned(),
        identity: scan_ident(&meta),
        offset: read_to,
        sha256: None,
    };
    fleetd_infra::checkpoint::save(ckpt, stamp, &[cursor], payload).map(drop)
}

/// True when `line`'s event header is one of the catalog-decodable kinds (`listed`, `landed`, compact `passed_batch`,
/// or `line.listed`), so `DecodeEntry` parses it once instead of failing `Entry` first and double-parsing megabytes.
fn prefer_compact(line: &[u8], catalog_has_entries: bool) -> bool {
    let head = &line[..line.len().min(96)];
    let needle = b"\"event\":{\"";
    let Some(pos) = head.windows(needle.len()).position(|w| w == needle) else {
        return false;
    };
    let rest = &head[pos + needle.len()..];
    if rest.starts_with(b"listed\":") || rest.starts_with(b"landed\":") || rest.starts_with(b"line\":{\"listed\":") {
        return true;
    }
    if rest.starts_with(b"passed_batch\":") {
        let probe = &line[..line.len().min(512)];
        let legacy = probe.windows(7).any(|w| w == b"\"test\":");
        if catalog_has_entries && !legacy {
            return true;
        }
        if !legacy {
            return line.windows(13).any(|w| w == b"\"input_runs\":") || line.windows(10).any(|w| w == b"\"digests\":");
        }
    }
    false
}

/// One whole line: its number, and its entry when this version knows the kind; `strange` hears of any other.
pub(crate) fn whole(line: &[u8], catalog: &Catalog, strange: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<(u64, Option<Entry>), String> {
    #[derive(Deserialize)]
    struct DecodeEntry {
        seq: u64,
        at_ms: u64,
        event: DecodeEvent,
    }
    #[derive(Deserialize)]
    struct Whole {
        seq: u64,
        event: serde_json::Value,
    }
    let try_compact = || -> Result<Option<(u64, Entry)>, String> {
        let Ok(decoded) = serde_json::from_slice::<DecodeEntry>(line) else {
            return Ok(None);
        };
        let resolved = if let Some(mut w) = decoded.event.landed {
            w.touched.unnamed += w.chosen.len().saturating_sub(NAMED_CHOSEN) as u64;
            // Collected in place: without this it keeps the room of the whole list.
            let mut chosen = w.chosen.into_iter().take(NAMED_CHOSEN).map(|r| catalog.decode_ref(r)).collect::<Result<Vec<_>, _>>()?;
            chosen.shrink_to_fit();
            Some(Event::Landed(Landed {
                change: w.change,
                author: w.author,
                place: w.place,
                touched: w.touched,
                chosen,
                none_owed: w.none_owed,
                asked_at_ms: w.asked_at_ms,
                waited: w.waited,
                undoes: w.undoes,
                unread: w.unread,
                lines: w.lines,
                reader_ms: w.reader_ms,
                looked_at: w.looked_at,
            }))
        } else if let Some(w) = decoded.event.listed {
            let reads = catalog.decode_reads(w.reads, w.digests, w.read_runs)?;
            let guards = w.guards.into_iter().map(|(r, on)| Ok((catalog.decode_ref(r)?, on))).collect::<Result<Vec<_>, String>>()?;
            let gone = w.gone.into_iter().map(|r| catalog.decode_ref(r)).collect::<Result<Vec<_>, String>>()?;
            Some(Event::Listed { place: w.place, reads, guards, gone })
        } else if let Some(w) = decoded.event.passed_batch {
            Some(Event::PassedBatch(catalog.decode_batch(w)?))
        } else if let Some(w) = decoded.event.line.and_then(|l| l.listed) {
            let reads = catalog.decode_reads(w.reads, w.digests, w.read_runs)?;
            let guards = w.guards.into_iter().map(|r| catalog.decode_ref(r)).collect::<Result<Vec<_>, String>>()?;
            let gone = w.gone.into_iter().map(|r| catalog.decode_ref(r)).collect::<Result<Vec<_>, String>>()?;
            Some(Event::Line(Line::Listed { commit: w.commit, reads, guards, gone }))
        } else {
            None
        };
        Ok(resolved.map(|event| (decoded.seq, Entry::new(decoded.seq, decoded.at_ms, event))))
    };
    let tried_compact = prefer_compact(line, !catalog.tests.is_empty());
    if tried_compact {
        if let Some((seq, entry)) = try_compact()? {
            return Ok((seq, Some(entry)));
        }
    }
    let e = match serde_json::from_slice::<Entry>(line) {
        // An older row names all that was chosen; what is held of it is what a row keeps now.
        Ok(entry) => {
            let long = match &entry.event {
                Event::Landed(l) if l.chosen.len() > NAMED_CHOSEN => Some(Entry::new(entry.seq, entry.at_ms, Event::Landed(l.clone().kept()))),
                _ => None,
            };
            return Ok((entry.seq, Some(long.unwrap_or(entry))));
        }
        Err(e) => e,
    };
    if !tried_compact {
        if let Some((seq, entry)) = try_compact()? {
            return Ok((seq, Some(entry)));
        }
    }
    let Ok(whole) = serde_json::from_slice::<Whole>(line) else { return Err(e.to_string()) };
    strange(whole.event.as_str().or_else(|| whole.event.as_object()?.keys().next().map(String::as_str)).unwrap_or("without a name"))?;
    Ok((whole.seq, None))
}

/// Whether all that follows is of one write. The pages of a write reach the disk in any order, and those that did not read as
/// zeros, which no row holds. Every write is on the disk before the next one begins, so rows of a later one say that these zeros
/// are something else.
pub(crate) fn in_one_write(rest: &mut dyn BufRead) -> bool {
    #[derive(Deserialize)]
    struct When {
        at_ms: u64,
    }
    let mut at = rest.split(b'\n').map_while(Result::ok).filter_map(|l| serde_json::from_slice::<When>(&l).ok()).map(|w| w.at_ms);
    at.next().is_none_or(|first| at.all(|other| other == first))
}

/// The entries of a log and the bytes they take. An end without a newline was never promised to anybody (a process died
/// while it wrote), nor was a last write with a hole in it (its box died); any other line that does not read is an error: a lost
/// row could hide a red. A whole row whose event this version does not know goes to `strange` by the name of its kind, and what
/// that answers decides.
fn entries(path: &Path, mut from: Box<dyn BufRead + '_>, strange: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<(Vec<Entry>, u64, Catalog), Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    let (mut rows, mut len, mut line, mut catalog) = (Vec::<Entry>::new(), 0, Vec::new(), Catalog::default());
    for n in 1u64.. {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        let (seq, mut entry) = match whole(&line, &catalog, strange) {
            Err(_) if line.contains(&0) && in_one_write(&mut *from) => break,
            read => read.map_err(|e| fault(format!("line {n}: {e}")))?,
        };
        if let Some(e) = &mut entry {
            if let Event::Listed { reads, gone, .. } = &e.event {
                catalog.observe_listed(reads, gone);
            }
            if let Some(said) = if let Event::Through { change, commit } = &e.event { through_as_asked(rows.as_slice(), change, commit) } else { None } {
                e.event = said;
            }
        }
        rows.extend(entry);
        if seq != n {
            return Err(fault(format!("line {n} holds entry {seq}")));
        }
        len += read as u64;
    }
    Ok((rows, len, catalog))
}

/// For whoever decides from the log, or writes it: it stops at a kind of row it does not know.
pub(crate) fn stops(kind: &str) -> Result<(), String> {
    Err(format!("a row of the kind \"{kind}\", which this version does not know, so it decides nothing from this log. Next: ask the version that wrote it"))
}

/// How the name of a closed log ends once it is packed.
const PACKED: &str = "zst";

/// The bytes of a log, of a closed one that is packed too. For a packed closed log, holds a shared flock
/// while it is read so pruning skips that pack until every reader has finished with it.
fn text(path: &Path) -> Result<Box<dyn BufRead>, Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    let packed = path.extension().is_some_and(|x| x == PACKED);
    if !packed {
        let file = File::open(path).map_err(|e| fault(e.to_string()))?; // fail-open-allow: the error goes out with the path
        return Ok(Box::new(BufReader::with_capacity(SCAN_BUF_BYTES, file)));
    }
    let locked = fleetd_infra::fs::open_shared_locked(path).map_err(|e| fault(e.to_string()))?;
    let file = BufReader::with_capacity(SCAN_BUF_BYTES, locked);
    Ok(Box::new(BufReader::new(StreamingDecoder::new(file).map_err(|e| fault(e.to_string()))?)))
}

fn beside(path: &Path, end: &str) -> PathBuf {
    PathBuf::from(format!("{}.{end}", path.display()))
}

/// Parses `<begins><digits>` (unpacked) or `<begins><digits>.<PACKED>` (packed) into `(ms, is_packed)`.
fn closed_stamp(name: &str, begins: &str) -> Option<(u64, bool)> {
    let rest = name.strip_prefix(begins)?;
    let zst_suffix = format!(".{PACKED}");
    let (digits, packed) = match rest.strip_suffix(&zst_suffix) {
        Some(d) => (d, true),
        None => (rest, false),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, packed))
}

/// Deletes packed closed logs (`<log>.until-<ms>.zst`) older than `keep_days` relative to the log's
/// clock (`now_ms`, floored at the newest closed stamp), while never deleting:
/// - any pack within the newest `keep_days` days;
/// - the newest closed pack itself (so `answered::closed_ms` never loses the last fold timestamp);
/// - any pack currently held by an active reader (`try_lock` returns `WouldBlock`).
fn prune_packed(path: &Path, keep_days: u64, now_ms: u64) -> Result<(), Fault> {
    let fault = |at: &Path, e: std::io::Error| Fault(format!("{}: {e}", at.display()));
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Ok(()) };
    let begins = format!("{}.until-", name.to_string_lossy());
    #[cfg(unix)]
    let active_node = std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    let mut newest_ms: Option<u64> = None;
    let mut packed: Vec<(u64, PathBuf)> = Vec::new();
    for there in std::fs::read_dir(dir).map_err(|e| fault(dir, e))? {
        let there = there.map_err(|e| fault(dir, e))?;
        let Some((ms, is_packed)) = there.file_name().to_str().and_then(|n| closed_stamp(n, &begins)) else {
            continue;
        };
        if !is_packed {
            #[cfg(unix)]
            if let Some(active) = active_node {
                if std::fs::metadata(there.path()).ok().map(|m| (m.dev(), m.ino())) == Some(active) {
                    continue;
                }
            }
            newest_ms = newest_ms.max(Some(ms));
            continue;
        }
        newest_ms = newest_ms.max(Some(ms));
        packed.push((ms, there.path()));
    }
    if packed.is_empty() {
        return Ok(());
    }
    let ref_ms = now_ms.max(newest_ms.unwrap_or(0));
    let cutoff = ref_ms.saturating_sub(keep_days.saturating_mul(DAY_MS));
    packed.sort_by_key(|(ms, _)| *ms);
    let mut removed = false;
    for (ms, pack_path) in packed {
        if ms >= cutoff || Some(ms) == newest_ms {
            continue;
        }
        let _lock = match LockGuard::try_existing(&pack_path) {
            Ok(g) => g,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::WouldBlock) => continue,
            Err(e) => return Err(fault(&pack_path, e)),
        };
        match std::fs::remove_file(&pack_path) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(fault(&pack_path, e)),
        }
    }
    if removed {
        fleetd_infra::fs::sync_dir(dir).map_err(|e| fault(dir, e))?;
    }
    Ok(())
}

/// Packs the closed logs that lie beside this one, also those that a process before this one had no time for,
/// then, where `keep_days` is known, prunes packed logs past it that no reader still needs. A plain one goes only when the packed
/// one was read back and says the same.
fn pack_closed(path: &Path, keep_days: impl Into<Option<u64>>, now_ms: u64) -> Result<(), Fault> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let fault = |at: &Path, e: std::io::Error| Fault(format!("{}: {e}", at.display()));
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Ok(()) };
    let begins = format!("{}.until-", name.to_string_lossy());
    for there in std::fs::read_dir(dir).map_err(|e| fault(dir, e))? {
        let there = there.map_err(|e| fault(dir, e))?;
        let is = |n: &str| n.strip_prefix(&begins).is_some_and(|ms| !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()));
        if !there.file_name().to_str().is_some_and(is) {
            continue;
        }
        let (plain, packed) = (there.path(), beside(&there.path(), PACKED));
        // A crash between the two steps of a fold leaves a second name of the log that is written on. The next fold closes it.
        let node = |at: &Path| std::fs::metadata(at).map(|m| (m.dev(), m.ino()));
        if node(&plain).map_err(|e| fault(&plain, e))? == node(path).map_err(|e| fault(path, e))? {
            continue;
        }
        let part = beside(&plain, &format!("part.{PACKED}"));
        let bytes = ruzstd::encoding::compress_to_vec(text(&plain)?, ruzstd::encoding::CompressionLevel::Fastest);
        File::create(&part).and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all())).map_err(|e| fault(&part, e))?;
        let (mut a, mut b) = (text(&plain)?, text(&part)?);
        loop {
            let (x, y) = (a.fill_buf().map_err(|e| fault(&plain, e))?, b.fill_buf().map_err(|e| fault(&part, e))?);
            let n = x.len().min(y.len());
            if x[..n] != y[..n] || n == 0 && x.len() != y.len() {
                return Err(Fault(format!("{}: packed it does not say the same, so it stays as it is", plain.display())));
            }
            if n == 0 {
                break;
            }
            a.consume(n);
            b.consume(n);
        }
        std::fs::rename(&part, &packed).and_then(|()| fleetd_infra::fs::sync_dir(dir)).map_err(|e| fault(&packed, e))?;
        std::fs::remove_file(&plain).map_err(|e| fault(&plain, e))?;
    }
    keep_days.into().map_or(Ok(()), |days| prune_packed(path, days, now_ms))
}

/// It takes a second or more, and nobody waits for it.
fn pack_later(path: &Path, keep_days: Option<u64>, now_ms: u64) {
    let path = path.to_path_buf();
    std::thread::Builder::new()
        .name("land-log-pack".into())
        .spawn(move || {
            fleetd_infra::dutyio::fold("land-log-pack", || {
                if let Err(Fault(why)) = pack_closed(&path, keep_days, now_ms) {
                    eprintln!("a closed log is not packed: {why}");
                }
            });
        })
        .expect("spawn land-log-pack");
}

/// Reads a log to show it, and only that: the rows of a kind this version does not know are passed over and counted. The
/// second is what to say of them.
pub fn look(path: &Path) -> Result<(Vec<Entry>, Option<String>), Fault> {
    let mut kinds = Strange::new();
    let (rows, _, _) = entries(path, text(path)?, &mut |kind| pass(&mut kinds, kind))?;
    Ok((rows, say(&kinds)))
}

/// The kinds of the rows that this version does not know, and how many of each.
pub(crate) type Strange = std::collections::BTreeMap<String, usize>;

pub(crate) fn pass(kinds: &mut Strange, kind: &str) -> Result<(), String> {
    *kinds.entry(kind.into()).or_default() += 1;
    Ok(())
}

pub(crate) fn say(kinds: &Strange) -> Option<String> {
    let n: usize = kinds.values().sum();
    let names = kinds.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
    (n > 0).then(|| format!("{n} {} of a newer engine not understood: {names}", if n == 1 { "row" } else { "rows" }))
}

/// The two facts a legacy `Event::Through` is rewritten by: the last `Asked` of the change it names, and the change the first `Landed` of its commit belongs to.
pub(crate) trait ThroughFacts {
    fn asked(&self, change: &ChangeId) -> Option<&Change>;
    fn landed_by(&self, commit: &Oid) -> Option<&ChangeId>;
}

impl ThroughFacts for [Entry] {
    fn asked(&self, change: &ChangeId) -> Option<&Change> {
        self.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (c.id == *change).then_some(c) } else { None })
    }
    fn landed_by(&self, commit: &Oid) -> Option<&ChangeId> {
        self.iter().find_map(|e| if let Event::Landed(l) = &e.event { (l.place.commit == *commit).then_some(&l.change) } else { None })
    }
}

/// What an `Event::Through` says once rewritten — the `Asked` it really was, its `through` naming the change
/// the commit's first landing belongs to. `None` leaves the row a `Through`: one whose asked or landed is
/// not among the facts stays as written for every reader.
pub(crate) fn through_as_asked(facts: &(impl ThroughFacts + ?Sized), change: &ChangeId, commit: &Oid) -> Option<Event> {
    let asked = facts.asked(change)?;
    let by = facts.landed_by(commit)?;
    Some(Event::Asked(Change { through: Some(Through { change: by.clone(), commit: commit.clone() }), ..asked.clone() }))
}

/// Reads a log that another process may hold and be writing, to decide from it.
pub fn read(path: &Path) -> Result<Vec<Entry>, Fault> {
    Ok(entries(path, text(path)?, &mut stops)?.0)
}

/// Follows a log that another process writes: a look reads only the lines written since the last.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Tail {
    path: PathBuf,
    /// `(dev, ino)` on unix, `None` elsewhere: a replaced inode voids what was taken, a same one does not.
    file_id: Option<(u64, u64)>,
    read_to: u64,
    passed: Strange,
    catalog: Catalog,
}

impl Tail {
    /// What to say of the rows of a newer engine that were passed over. Who decides from the log stops here.
    pub fn strange(&self) -> Option<String> {
        say(&self.passed)
    }

    /// How far the log has been read: a snapshot carries it so a restarted reader resumes, not re-reads.
    #[cfg(test)]
    pub(crate) fn read_to(&self) -> u64 {
        self.read_to
    }

    /// Streams only the lines written since the last look into `take`, returning `(anew, bytes_read)`.
    /// `anew` is true on another path, a replaced inode (`(dev, ino)` changed), or a shorter file: what was taken from
    /// the one before is then void. When unchanged (`!anew && len == read_to`), reads 0 bytes. Partial trailing lines
    /// (without `\n`) do not advance the cursor. After a fault the same lines are read again.
    pub fn fold(&mut self, path: &Path, mut take: impl FnMut(Entry)) -> Result<(bool, u64), Fault> {
        let fault = |e: String| Fault(format!("{}: {e}", path.display()));
        let mut file = File::open(path).map_err(|e| fault(e.to_string()))?; // fail-open-allow: the error goes out with the path
        let meta = file.metadata().map_err(|e| fault(e.to_string()))?;
        let len = meta.len();
        #[cfg(unix)]
        let file_id = Some((meta.dev(), meta.ino()));
        #[cfg(not(unix))]
        let file_id = None;
        let same_id = self.file_id == file_id;
        let anew = self.path != path || !same_id || len < self.read_to;
        if !anew && len == self.read_to {
            return Ok((false, 0));
        }
        let mut read_to = if anew { 0 } else { self.read_to };
        let mut passed = if anew { Strange::new() } else { self.passed.clone() };
        let mut pending_catalog: Option<Catalog> = anew.then(Catalog::default);
        let mut read_bytes = 0u64;
        file.seek(SeekFrom::Start(read_to)).map_err(|e| fault(e.to_string()))?;
        let (mut from, mut line) = (BufReader::with_capacity(SCAN_BUF_BYTES, file), Vec::new());
        loop {
            line.clear();
            let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
            read_bytes += read as u64;
            if line.last() != Some(&b'\n') {
                break;
            }
            let active_catalog = pending_catalog.as_ref().unwrap_or(&self.catalog);
            if let Some(entry) = whole(&line, active_catalog, &mut |kind| pass(&mut passed, kind)).map_err(|e| fault(format!("the line at byte {read_to}: {e}")))?.1 {
                if let Event::Listed { reads, gone, .. } = &entry.event {
                    pending_catalog.get_or_insert_with(|| self.catalog.clone()).observe_listed(reads, gone);
                }
                take(entry);
            }
            read_to += read as u64;
        }
        let catalog = pending_catalog.unwrap_or_else(|| std::mem::take(&mut self.catalog));
        *self = Self {
            path: path.to_owned(),
            file_id,
            read_to,
            passed,
            catalog,
        };
        Ok((anew, read_bytes))
    }

    /// The new entries, and whether this is another log than at the last look (another path, replaced inode, or a shorter file):
    /// what was taken from the one before is then void. After a fault the same lines are read again.
    pub fn rows(&mut self, path: &Path) -> Result<(bool, Vec<Entry>), Fault> {
        let mut rows = Vec::new();
        let (anew, _) = self.fold(path, |e| rows.push(e))?;
        Ok((anew, rows))
    }
}

/// Incrementally follows a log, keeping only the compact lifecycle entries (`Asked`, `Landed`, `Refused`, `TakenOut`,
/// and rewritten `Through`) while dropping high-volume `Answered`, `Listed`, and `Beat` rows as they stream past.
#[derive(Debug, Default)]
pub struct Lifecycle {
    tail: Tail,
    rows: Vec<Entry>,
}

impl Lifecycle {
    /// Refreshes from `path`, reading only appended delta bytes on warm calls and re-reading from byte 0 on truncation
    /// or inode swap. When `strict` is true, fails closed if the log contains any unknown event kind (matching [`read`]).
    pub fn read(&mut self, path: &Path, strict: bool) -> Result<&[Entry], Fault> {
        let mut delta = Vec::new();
        let (anew, _) = self.tail.fold(path, |entry| {
            if matches!(
                entry.event,
                Event::Asked(_) | Event::Landed(_) | Event::Refused { .. } | Event::TakenOut { .. } | Event::Through { .. }
            ) {
                delta.push(entry);
            }
        })?;
        if strict {
            if let Some(said) = self.tail.strange() {
                return Err(Fault(format!("{}: {said}", path.display())));
            }
        }
        if anew {
            self.rows.clear();
        }
        for mut entry in delta {
            if let Event::Through { change, commit } = &entry.event {
                if let Some(said) = through_as_asked(self.rows.as_slice(), change, commit) {
                    entry.event = said;
                }
            }
            self.rows.push(entry);
        }
        Ok(&self.rows)
    }
}

impl Rows {
    /// The rows that `keep` keeps, out of what is held here: [Log::after] copies every row before anybody drops one.
    pub fn only(&self, keep: impl Fn(&Event) -> bool) -> Vec<Entry> {
        self.lock().rows.iter().filter(|e| keep(&e.event)).cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.shared.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file stays locked while this lives: a second writer, of this process or another, is refused.
    /// Reads both legacy and compact rows, and writes compact rows (`Event::PassedBatch` and catalog-indexed `Landed`/`Listed`) directly.
    pub fn open(path: &Path) -> Result<Self, Fault> {
        Self::open_with(path, true, None)
    }

    /// Like [`Rows::open`], keeping the newest `keep_days` days of packed closed logs beside `path`.
    /// Without a number, as in [`Rows::open`], the project is not known and no pack is deleted.
    pub fn open_keeping(path: &Path, keep_days: impl Into<Option<u64>>) -> Result<Self, Fault> {
        Self::open_with(path, true, keep_days.into())
    }

    /// Updates how many days of packed closed logs are kept beside this log, kicking off a prune pass if changed.
    pub fn set_keep_days(&self, keep_days: u64) {
        let wake = {
            let mut held = self.lock();
            if held.keep_days == Some(keep_days) {
                None
            } else {
                held.keep_days = Some(keep_days);
                held.file.is_some().then(|| (held.path.clone(), held.rows.last().map_or(0, |e| e.at_ms)))
            }
        };
        if let Some((path, now_ms)) = wake {
            pack_later(&path, Some(keep_days), now_ms);
        }
    }

    /// Whether the file of this name is still the one this process holds. Its lock keeps nobody from another file of that name:
    /// with the folder made anew beside a living process, two would write for one project.
    pub fn stands(&self) -> Result<(), Fault> {
        self.lock().stands()
    }

    /// Whether no writer currently holds the log's exclusive lock, without reading or parsing the log.
    /// Mirrors `Rows::open`'s create-and-lock probe, returning `false` if another writer holds the
    /// exclusive lock or the path cannot be opened/locked.
    pub fn lock_free(path: &Path) -> bool {
        // fail-open-allow: lock probe only; an unopenable path is treated as held so the caller waits on the standing process
        if OpenOptions::new().read(true).append(true).create(true).open(path).is_err() {
            return false;
        }
        LockGuard::try_exclusive(path).is_ok()
    }

    /// Test helper: opens the log writing legacy uncompacted rows to build mixed long+short test fixtures.
    #[cfg(test)]
    fn open_legacy(path: &Path) -> Result<Self, Fault> {
        Self::open_with(path, false, None)
    }

    fn open_with(path: &Path, compact_write: bool, keep_days: Option<u64>) -> Result<Self, Fault> {
        let fault = |e: String| Fault(format!("{}: {e}", path.display()));
        let file = OpenOptions::new().read(true).append(true).create(true).open(path).map_err(|e| fault(e.to_string()))?; // fail-open-allow: the error goes out with the path
        let lock = LockGuard::try_exclusive(path).map_err(|e| fault(format!("{HELD} ({e}). Next: ask again when it has ended")))?;
        let (rows, len, catalog) = entries(path, Box::new(BufReader::new(&file)), &mut stops)?;
        let now_ms = rows.last().map_or(0, |e| e.at_ms);
        pack_later(path, keep_days, now_ms);
        if file.metadata().map_err(|e| fault(e.to_string()))?.len() != len {
            file.set_len(len).map_err(|e| fault(e.to_string()))?;
        }
        let held = Held {
            rows,
            file: Some(file),
            path: path.into(),
            _lock: Some(lock),
            len,
            short: SHORT,
            fold_at: SHORT,
            keep_days,
            catalog,
            compact_write,
            // FLEET_LAND_LOG_P25=1 keeps the program-25 `reads`/`inputs` wire form: the opt-out
            // a rollback needs without a rebuild, while readers accept both forms.
            compact_digests: compact_write && std::env::var_os("FLEET_LAND_LOG_P25").is_none(),
            ..Held::default()
        };
        let shared = Arc::new((Mutex::new(held), Condvar::new()));
        let timer = compact_write.then(|| spawn_timer(Arc::clone(&shared)));
        Ok(Self { shared, timer })
    }

    /// Appends unless one of the rows after `seen` is this. False: one is, and nothing was written.
    pub fn append_unless(&self, is: impl Fn(&Event) -> bool, seen: u64, at_ms: u64, event: Event) -> Result<bool, Fault> {
        let mut held = self.lock();
        if !held.waiting.is_empty() {
            held.flush_waiting()?;
            self.shared.1.notify_all();
        }
        if held.rows.iter().rev().take_while(|e| e.seq > seen).any(|e| is(&e.event)) {
            return Ok(false);
        }
        held.append_events(at_ms, vec![event], &self.shared.1).map(|_| true)
    }

}

/// The lines of these rows, the first with the number `n`.
/// When `compact_write` is true, encodes `Landed`, `Listed`, `PassedBatch`, and `Line::Listed` against `catalog`.
/// When `compact_digests` is also true, encodes `Listed.reads` and `PassedBatch.inputs` with per-row digest tables + RLE spans.
/// Always updates `catalog` on `Event::Listed` so toggling compact writing later sees prior listings.
fn lines(n: usize, rows: &[Entry], catalog: &mut Catalog, compact_write: bool, compact_digests: bool) -> Result<Vec<u8>, Fault> {
    #[derive(Serialize)]
    struct Row<E: Serialize> {
        seq: usize,
        at_ms: u64,
        event: E,
    }
    let mut lines = Vec::new();
    for (seq, e) in (n..).zip(rows) {
        if !compact_write {
            serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event: &e.event }).map_err(|e| Fault(e.to_string()))?;
            if let Event::Listed { reads, gone, .. } = &e.event {
                catalog.observe_listed(reads, gone);
            }
            lines.push(b'\n');
            continue;
        }
        match &e.event {
            Event::Landed(l) => {
                let wire = WireEventOut::Landed(WireLanded {
                    change: l.change.clone(),
                    author: l.author.clone(),
                    place: l.place.clone(),
                    touched: l.touched.clone(),
                    chosen: l.chosen.iter().map(|t| catalog.encode_ref(t)).collect(),
                    none_owed: l.none_owed,
                    asked_at_ms: l.asked_at_ms,
                    waited: l.waited.clone(),
                    undoes: l.undoes.clone(),
                    unread: l.unread,
                    lines: l.lines,
                    reader_ms: l.reader_ms,
                    looked_at: l.looked_at.clone(),
                });
                serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event: wire }).map_err(|e| Fault(e.to_string()))?;
            }
            Event::Listed { place, reads, guards, gone } => {
                let (wire_reads, digests, read_runs) = if compact_digests && !reads.is_empty() {
                    let (digests, read_runs) = catalog.encode_read_runs(reads);
                    (Vec::new(), digests, read_runs)
                } else {
                    (reads.iter().map(|(t, d)| (catalog.encode_ref(t), d.clone())).collect(), Vec::new(), Vec::new())
                };
                let wire = WireEventOut::Listed(WireListed {
                    place: place.clone(),
                    reads: wire_reads,
                    digests,
                    read_runs,
                    guards: guards.iter().map(|(t, on)| (catalog.encode_ref(t), *on)).collect(),
                    gone: gone.iter().map(|t| catalog.encode_ref(t)).collect(),
                });
                serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event: wire }).map_err(|e| Fault(e.to_string()))?;
                catalog.observe_listed(reads, gone);
            }
            Event::PassedBatch(b) => {
                let wire = WireEventOut::PassedBatch(catalog.encode_batch(b, compact_digests));
                serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event: wire }).map_err(|e| Fault(e.to_string()))?;
            }
            Event::Line(Line::Listed { commit, reads, guards, gone }) => {
                let (wire_reads, digests, read_runs) = if compact_digests && !reads.is_empty() {
                    let (digests, read_runs) = catalog.encode_read_runs(reads);
                    (Vec::new(), digests, read_runs)
                } else {
                    (reads.iter().map(|(t, d)| (catalog.encode_ref(t), d.clone())).collect(), Vec::new(), Vec::new())
                };
                let wire = WireEventOut::Line(WireLineOut::Listed(WireLineListed {
                    commit: commit.clone(),
                    reads: wire_reads,
                    digests,
                    read_runs,
                    guards: guards.iter().map(|t| catalog.encode_ref(t)).collect(),
                    gone: gone.iter().map(|t| catalog.encode_ref(t)).collect(),
                }));
                serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event: wire }).map_err(|e| Fault(e.to_string()))?;
            }
            event => {
                serde_json::to_writer(&mut lines, &Row { seq, at_ms: e.at_ms, event }).map_err(|e| Fault(e.to_string()))?;
            }
        }
        lines.push(b'\n');
    }
    Ok(lines)
}

impl Held {
    fn last(&self) -> u64 {
        self.rows.last().map_or(0, |e| e.seq)
    }

    fn stands(&self) -> Result<(), Fault> {
        let why = match self._lock.as_ref().map(|lock| lock.names(&self.path)) {
            None | Some(Ok(true)) => return Ok(()),
            Some(Ok(false)) => "another file has its name".to_owned(),
            Some(Err(e)) => e.to_string(),
        };
        Err(Fault(format!("{} is not the log this process holds: {why}", self.path.display())))
    }

    /// Leaves out what no reader asks for any more. Whoever has the old file open reads it to its end; a crash leaves the old
    /// one or the new one, each whole.
    fn fold(&mut self, now_ms: u64) -> Result<(), Fault> {
        let rows = crate::fold::fold(&self.rows, now_ms);
        let mut catalog = Catalog::default();
        let text = lines(1, &rows, &mut catalog, self.compact_write, self.compact_digests)?;
        if text.len() as u64 <= self.len / 2 {
            let new = beside(&self.path, "new");
            let put = || -> std::io::Result<(File, LockGuard)> {
                let mut file = OpenOptions::new().read(true).append(true).create(true).open(&new)?; // fail-open-allow: the error goes out with the path below
                file.set_len(0)?;
                // Locked before it has the name, so that no second writer finds it free.
                let lock = LockGuard::try_exclusive(&new)?;
                file.write_all(&text)?;
                file.sync_data()?;
                std::fs::hard_link(&self.path, beside(&self.path, &format!("until-{now_ms}")))?;
                std::fs::rename(&new, &self.path)?;
                Ok((file, lock))
            };
            let (file, lock) = put().map_err(|e| Fault(format!("{}: {e}", new.display())))?;
            (self.file, self._lock, self.rows, self.len, self.catalog) = (Some(file), Some(lock), rows, text.len() as u64, catalog);
            if let Some(dir) = self.path.parent() {
                fleetd_infra::fs::sync_dir(dir).map_err(|e| Fault(format!("{}: {e}", dir.display())))?;
            }
            pack_later(&self.path, self.keep_days, now_ms);
        }
        Ok(())
    }

    fn projected_seq(&self) -> u64 {
        let mut keys = Vec::new();
        let mut last_idx = 0usize;
        for (_, ev) in &self.waiting {
            if let Some(k) = pass_batch_key(ev) {
                last_idx = match keys.iter().position(|old| *old == k) {
                    Some(idx) => idx,
                    None => {
                        keys.push(k);
                        keys.len() - 1
                    }
                };
            }
        }
        self.last() + 1 + last_idx as u64
    }

    /// All of them in one write, one sync, and one `at_ms`, or none.
    fn write_now(&mut self, at_ms: u64, events: Vec<Event>, clear_waiting: bool) -> Result<(), Fault> {
        let events = if self.compact_write { compact_events(events) } else { events };
        let entries: Vec<Entry> = (self.last() + 1..).zip(events).map(|(seq, event)| Entry::new(seq, at_ms, event)).collect();
        if !entries.is_empty() {
            // What nobody will read is not written: a change without a row does not go to main.
            self.stands()?;
        }
        if let Some(file) = self.file.as_mut().filter(|_| !entries.is_empty()) {
            if self.torn {
                return Err(Fault("the log ends in half a line and takes no more. Next: free its disk and start its process again".into()));
            }
            let has_listed = entries.iter().any(|e| matches!(e.event, Event::Listed { .. }));
            let (lines_buf, next_catalog) = if has_listed {
                let mut next = self.catalog.clone();
                let buf = lines(self.rows.len() + 1, &entries, &mut next, self.compact_write, self.compact_digests)?;
                (buf, Some(next))
            } else {
                let buf = lines(self.rows.len() + 1, &entries, &mut self.catalog, self.compact_write, self.compact_digests)?;
                (buf, None)
            };
            #[cfg(test)]
            let full = self.full;
            #[cfg(not(test))]
            let full = false;
            let written = if full {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            } else {
                file.write_all(&lines_buf).and_then(|()| file.sync_data())
            };
            if let Err(e) = written {
                self.torn = file.set_len(self.len).is_err();
                if clear_waiting {
                    self.flush_failed = true;
                }
                return Err(Fault(e.to_string()));
            }
            if let Some(next) = next_catalog {
                self.catalog = next;
            }
            self.len += lines_buf.len() as u64;
        }
        self.rows.extend(entries);
        if clear_waiting {
            self.waiting.clear();
            self.waiting_since = None;
            self.flush_failed = false;
        }
        if self.file.is_some() && self.len > self.fold_at {
            // The rows are kept, and that was the promise: a log that stays long is slow and nothing else.
            if let Err(Fault(why)) = self.fold(at_ms) {
                eprintln!("the log is not made short: {why}");
            }
            self.fold_at = self.short.max(self.len.saturating_mul(3) / 2);
        }
        Ok(())
    }

    /// Flushes waiting passes (plus any incoming `events`) in one write with one `at_ms`. On failure, `self.waiting` stays intact.
    fn flush_with(&mut self, at_ms: u64, events: Vec<Event>) -> Result<u64, Fault> {
        let write_at = self.waiting.iter().map(|(t, _)| *t).chain((!events.is_empty()).then_some(at_ms)).max().unwrap_or(0);
        let mut all = Vec::with_capacity(self.waiting.len() + events.len());
        all.extend(self.waiting.iter().map(|(_, ev)| ev.clone()));
        all.extend(events);
        self.write_now(write_at, all, true)?;
        Ok(self.last())
    }

    /// Flushes waiting passes to disk in one write with one `at_ms`. On failure, `self.waiting` stays intact.
    fn flush_waiting(&mut self) -> Result<(), Fault> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        self.flush_with(0, Vec::new()).map(drop)
    }

    /// Appends `events`: buffers single-test passes across writes when compact writing is enabled, and writes all owed passes
    /// ahead of any barrier, duplicate test, batch cap, or reader reaching the live tip, in one write with one `at_ms`.
    fn append_events(&mut self, at_ms: u64, events: Vec<Event>, cv: &Condvar) -> Result<u64, Fault> {
        if events.is_empty() {
            return Ok(self.last());
        }
        if !self.compact_write || self.file.is_none() {
            self.write_now(at_ms, events, false)?;
            return Ok(self.last());
        }
        if !events.iter().all(|e| is_pass(e).is_some()) {
            let seq = self.flush_with(at_ms, events)?;
            cv.notify_all();
            return Ok(seq);
        }
        if self.torn {
            return Err(Fault("the log ends in half a line and takes no more. Next: free its disk and start its process again".into()));
        }
        let has_dup = !self.waiting.is_empty() && events.iter().any(|ev| self.waiting.iter().any(|(_, w)| is_pass(w) == is_pass(ev)));
        if self.flush_failed || has_dup {
            self.flush_waiting()?;
            cv.notify_all();
        }
        let max_rows = if self.pass_max_rows == 0 { PASS_MAX_ROWS } else { self.pass_max_rows };
        let self_dup = events.len() > 1 && {
            let mut seen = std::collections::HashSet::with_capacity(events.len());
            events.iter().any(|e| !seen.insert(is_pass(e)))
        };
        if self.waiting.len() + events.len() >= max_rows || self_dup {
            let seq = self.flush_with(at_ms, events)?;
            cv.notify_all();
            return Ok(seq);
        }
        let was_empty = self.waiting.is_empty();
        self.waiting.extend(events.into_iter().map(|ev| (at_ms, ev)));
        if was_empty {
            self.waiting_since = Some(Instant::now());
            cv.notify_all();
        }
        Ok(self.projected_seq())
    }
}

impl Log for Rows {
    fn append(&self, at_ms: u64, event: Event) -> Result<u64, Fault> {
        self.lock().append_events(at_ms, vec![event], &self.shared.1)
    }
    fn append_all(&self, at_ms: u64, events: Vec<Event>) -> Result<(), Fault> {
        self.lock().append_events(at_ms, events, &self.shared.1).map(drop)
    }
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        let mut held = self.lock();
        if !held.waiting.is_empty() {
            let from = held.rows.partition_point(|e| e.seq <= seq);
            let available = held.rows.len().saturating_sub(from);
            if limit == usize::MAX || available < limit {
                held.flush_waiting()?;
                self.shared.1.notify_all();
            }
        }
        let from = held.rows.partition_point(|e| e.seq <= seq);
        Ok(held.rows[from..].iter().take(limit).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clocks::Clocks;
    use crate::kinds::{Answer, Check, Touched, DEFAULT_LOG_KEEP_DAYS};

    impl Rows {
        fn with_compact_write(mut self, compact_write: bool) -> Self {
            let needs_timer = {
                let mut held = self.lock();
                if !compact_write {
                    let _ = held.flush_waiting();
                }
                held.compact_write = compact_write;
                compact_write && held.file.is_some() && self.timer.is_none()
            };
            if needs_timer {
                self.timer = Some(spawn_timer(Arc::clone(&self.shared)));
            }
            self
        }

        fn with_compact_digests(self, compact_digests: bool) -> Self {
            self.lock().compact_digests = compact_digests;
            self
        }

        fn flush(&self) -> Result<(), Fault> {
            let mut held = self.lock();
            held.flush_waiting()?;
            self.shared.1.notify_all();
            Ok(())
        }

        fn with_green_flush_limits(self, max_rows: usize, max_wait_ms: u64) -> Self {
            let mut held = self.lock();
            held.pass_max_rows = max_rows.max(1);
            held.pass_max_wait_ms = max_wait_ms;
            self.shared.1.notify_all();
            drop(held);
            self
        }

        fn set_full(&self, full: bool) {
            self.lock().full = full;
        }

        fn wait_until_flushed(&self) {
            let mut held = self.lock();
            while !held.waiting.is_empty() {
                held = self.shared.1.wait(held).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    // danger: reached-people: the engine's readers wait for its log: a fold that makes it no shorter is never kept, and a day of rounds
    // that write one answer a test and name hundreds of tests a landing grows without end; or a shorter one says something else
    #[test]
    fn a_folded_day_of_rounds_is_short_and_says_the_same() {
        const TESTS: u64 = 2_000;
        const HEADS: u64 = 20;
        const APART_MS: u64 = 6 * 60_000;
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = |n: u64| Place { commit: oid(n + 1000), tree: oid(n + 2000), parent: oid(n + 999) };
        let test = |t: u64| TestId::try_from(["crate-a".to_string(), "suite".into(), format!("some_module::a_test_with_a_name_as_long_as_ours_are_{t}")]).unwrap();
        // Every head changes what nearly every test reads, and twenty names with it.
        let reads = |n: u64| Some(format!("{n:064x}").into());
        let mut events: Vec<(u64, Event)> = vec![(0, Event::Line(Line::Begun { place: place(0), of: oid(1000), left_out: vec![] }))];
        for n in 1..=HEADS {
            let (at, first) = (n * APART_MS, (n - 1) * 20);
            let listed: Vec<u64> = (first..first + TESTS).collect();
            let chosen: Vec<TestId> = listed.iter().rev().take(600).map(|t| test(*t)).collect();
            let landed = Landed { chosen, ..Landed::plain(ChangeId(format!("c{n}")), "a".into(), place(n), at) };
            events.push((at, Event::Landed(landed.kept())));
            events.push((at, Event::Listed { place: place(n), reads: listed.iter().map(|t| (test(*t), reads(n))).collect(), guards: vec![], gone: (first.saturating_sub(20)..first).map(test).collect() }));
            events.extend(listed.iter().map(|&t| {
                // One stays red from the fifth head on.
                let answer = if t == 1_500 && n >= 5 { Answer::Failed } else { Answer::Passed };
                let proof = Proof { check: Check::Test(test(t)), place: place(n), answer, inputs: reads(n), runner: "box".into(), job: format!("job_{n}"), started_ms: at + t, ended_ms: at + t + 1, core_ms: 1 , tests_ms: 0 };
                (at + 1, Event::Answered(proof))
            }));
        }
        let rows: Vec<Entry> = (1..).zip(events).map(|(seq, (at, event))| Entry::new(seq, at, event)).collect();
        let dir = std::env::temp_dir().join(format!("land-day-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (whole, short) = (dir.join("whole.jsonl"), dir.join("short.jsonl"));
        // The rounds have stood still for longer than all rows stay.
        let now_ms = rows.last().unwrap().at_ms + 2 * crate::fold::YOUNG_MS;
        let written = |path: &Path, rows: &[Entry]| {
            std::fs::write(path, lines(1, rows, &mut Catalog::default(), true, false).unwrap()).unwrap();
            let read = entries(path, text(path).unwrap(), &mut stops).unwrap().0;
            (std::fs::metadata(path).unwrap().len(), read)
        };
        let ((long, all), (folded, few)) = (written(&whole, &rows), written(&short, &crate::fold::fold(&rows, now_ms)));
        println!("{long} bytes, folded {folded}");

        let says = |rows: &[Entry]| {
            let mut clocks = Clocks::default();
            clocks.read(rows);
            clocks
        };
        let (a, b) = (says(&all), says(&few));
        // The rows of a written log are numbered anew: a green is told by its commit.
        let green = |c: &Clocks| c.all().map(|(t, k)| (t.clone(), (k.last_green.as_ref().map(|g| (g.commit.clone(), g.at_ms)), k.unsteady))).collect::<std::collections::BTreeMap<_, _>>();
        assert!(green(&a) == green(&b));
        assert!(a.listed().count() as u64 == TESTS && a.listed().all(|t| a.reads(t) == b.reads(t)));
        let open = |rows: &[Entry]| crate::heads::open_reds(rows).into_iter().map(|r| (r.test, r.first_red, r.last_green, r.suspects, r.job)).collect::<Vec<_>>();
        assert!(open(&all) == open(&few) && open(&all).len() == 1);
        let chosen = |rows: &[Entry]| rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l.chosen_count()) } else { None }).collect::<Vec<_>>();
        assert_eq!(chosen(&all), chosen(&few));
        let newest = [place(HEADS).commit.to_string()];
        let stand = |path: &Path| crate::answered::on(path, &newest, now_ms).unwrap();
        assert!(!stand(&whole).is_empty() && stand(&whole) == stand(&short));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(folded < 4 << 20, "{folded} bytes of {long}");
    }

    // danger: reached-people: landing stands still, and a red is let through: each round writes an answer for each of 17,000 tests and the log is
    // read whole at every start, so in days no engine starts in the memory it has; or what is left out of it held a red
    #[test]
    fn rounds_of_17_000_answers_leave_a_short_log_that_says_the_same_of_every_test() {
        const TESTS: u64 = 17_000;
        const HOUR: u64 = 3_600_000;
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = |n: u64| Place { commit: oid(n + 1000), tree: oid(n + 2000), parent: oid(n + 999) };
        let test = |t: u64| TestId::try_from(["crate-a".to_string(), "suite".into(), format!("some_module::a_test_with_a_name_as_long_as_ours_are_{t}")]).unwrap();
        let dir = std::env::temp_dir().join(format!("land-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");
        let (whole, short) = (Rows::default(), Rows::open_legacy(&path).unwrap());
        let most = 32 << 20;
        let set = |h: &mut Held| (h.short, h.fold_at) = (most, most);
        set(&mut short.lock());
        let both = |at_ms: u64, events: Vec<Event>| {
            whole.append_all(at_ms, events.clone()).unwrap();
            short.append_all(at_ms, events).unwrap();
        };
        for n in 1..=8 {
            let at_ms = n * 3 * HOUR;
            let landed = Landed::plain(ChangeId(format!("c{n}")), "a".into(), place(n), at_ms);
            let reads = |t: u64| Some(format!("{:064x}", if t.is_multiple_of(2) { n } else { 1 }).into());
            both(at_ms, vec![Event::Landed(landed), Event::Listed { place: place(n), reads: (0..TESTS).filter(|t| n == 1 || t.is_multiple_of(2)).map(|t| (test(t), reads(t))).collect(), guards: vec![], gone: vec![] }]);
            // Two are red: one from the second head to the third, one since the seventh. A tenth is asked at the first head only.
            let red = |t: u64| t == 4 && (n == 2 || n == 3) || t == 6 && n >= 7;
            let asked = (0..TESTS).filter(|t| n == 1 || !t.is_multiple_of(10));
            let answer = |t: u64| Proof { check: Check::Test(test(t)), place: place(n), answer: if red(t) { Answer::Failed } else { Answer::Passed }, inputs: reads(t), runner: "box".into(), job: format!("job_{n}"), started_ms: at_ms, ended_ms: at_ms + 1, core_ms: 1 , tests_ms: 0 };
            both(at_ms + 1, asked.map(|t| Event::Answered(answer(t))).collect());
            // Live stands still from the first head on, and that keeps no row.
            if n == 1 {
                both(at_ms + 2, vec![Event::Line(Line::Begun { place: place(n), of: oid(n + 1000), left_out: vec![] }), Event::Line(Line::Proven { place: place(n), of: oid(n + 1000), left_out: vec![], guards: 0 })]);
            }
        }
        let says = |rows: &[Entry]| {
            let mut clocks = Clocks::default();
            clocks.read(rows);
            clocks
        };
        let (all, few) = (whole.after(0, usize::MAX).unwrap(), short.after(0, usize::MAX).unwrap());
        let (a, b) = (says(&all), says(&few));
        assert!(a.all().eq(b.all()) && a.all().count() == 17_000);
        assert!((0..TESTS).all(|t| a.reads(&test(t)) == b.reads(&test(t)) && a.reads(&test(t)).is_some()));
        assert_eq!(few.last().map(|e| e.seq), all.last().map(|e| e.seq));
        assert_eq!((few.iter().map(|e| e.seq).max(), short.append(30 * HOUR, Event::Shaky { test: test(4), commit: oid(1) }).unwrap()), (Some(all.len() as u64), all.len() as u64 + 1));
        // What came since a number is found by the number, not by how many rows are left.
        assert!(!short.append_unless(|e| matches!(e, Event::Shaky { .. }), all.len() as u64, 30 * HOUR, Event::Shaky { test: test(4), commit: oid(1) }).unwrap());
        drop(short);
        // Whoever followed the long one begins anew at the short one, also when that has grown as long.
        let mut tail = Tail::default();
        tail.rows(&path).unwrap();
        let grown = tail.read_to;
        std::fs::copy(&path, dir.join("other")).unwrap();
        std::fs::rename(dir.join("other"), &path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), grown);
        assert!(tail.rows(&path).unwrap().0 && !tail.rows(&path).unwrap().0);

        let begun = std::time::Instant::now();
        let again = Rows::open(&path).unwrap().after(0, usize::MAX).unwrap();
        println!("{} rows of {} are read at a start, {} ms", again.len(), all.len(), begun.elapsed().as_millis());
        let bytes = std::fs::metadata(&path).unwrap().len();
        assert!(bytes <= most * 3 / 2 && again.len() * 3 < all.len() * 2, "{bytes} bytes, {} rows of {}", again.len(), all.len());
        let open = |rows: &[Entry]| crate::heads::open_reds(rows).into_iter().map(|r| (r.test, r.first_red, r.last_green, r.suspects, r.job)).collect::<Vec<_>>();
        assert_eq!(open(&again), open(&all));
        assert_eq!(open(&again).len(), 1);
        // That one is open for longer than all rows stay, and all that was said of its test since its last green is there still.
        let of_the_open_one = |rows: &[Entry]| {
            let mut said: Vec<(u64, Event)> = Vec::new();
            for e in rows.iter().filter(|e| e.at_ms >= 6 * 3 * HOUR) {
                match &e.event {
                    Event::Listed { place, reads, .. } => said.extend(reads.iter().filter(|(t, _)| *t == test(6)).map(|r| (e.at_ms, Event::Listed { place: place.clone(), reads: vec![r.clone()], guards: vec![], gone: vec![] }))),
                    event => event.for_each_proof(|p| if p.check == Check::Test(test(6)) { said.push((e.at_ms, Event::Answered(p))) }),
                }
            }
            said
        };
        assert!(open(&all)[0].0 == test(6) && again.last().unwrap().at_ms - 7 * 3 * HOUR > crate::fold::YOUNG_MS);
        assert_eq!(of_the_open_one(&again), of_the_open_one(&all));
        assert_eq!(of_the_open_one(&all).len(), 6);
        // A test that was last green at the first head turns red now: its hunt still begins there.
        let now = |mut rows: Vec<Entry>| {
            let (seq, place) = (rows.last().map_or(0, |e| e.seq) + 1, place(8));
            let proof = Proof { check: Check::Test(test(10)), place, answer: Answer::Failed, inputs: None, runner: "box".into(), job: "job_9".into(), started_ms: 0, ended_ms: 31 * HOUR, core_ms: 1 , tests_ms: 0 };
            rows.push(Entry::new(seq, 31 * HOUR, Event::Answered(proof)));
            let red = says(&rows).red(&test(10)).unwrap();
            (red.last_green.map(|g| g.commit), red.between.len())
        };
        assert_eq!((now(again.clone()), now(all.clone())), ((Some(oid(1001)), 7), (Some(oid(1001)), 7)));
        // What was left out is beside it, whole and packed, also where the process ended before it could be.
        let closed = || std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.to_string_lossy().contains(".until-")).collect::<Vec<_>>();
        std::fs::copy(&path, dir.join("log.jsonl.until-7")).unwrap();
        let second = dir.join("log.jsonl.until-8");
        std::fs::hard_link(&path, &second).unwrap();
        pack_closed(&path, DEFAULT_LOG_KEEP_DAYS, 30 * HOUR).unwrap();
        // A second name of the log that is written on is no closed one.
        assert!(!beside(&second, PACKED).exists());
        std::fs::remove_file(&second).unwrap();
        assert!(closed().len() >= 2 && closed().iter().all(|p| p.extension().is_some_and(|x| x == PACKED)), "{:?}", closed());
        assert_eq!(read(&dir.join("log.jsonl.until-7.zst")).unwrap(), again);
        let first = closed().iter().map(|p| look(p).unwrap().0).max_by_key(Vec::len).unwrap();
        assert!(first == all[..first.len()] && first.len() * 3 > all.len());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // held 4 to 5 GB over a log of 200 MB and grew until its box swapped
    #[test]
    fn readers_of_one_log_share_its_rows() {
        let log = Rows::default();
        for n in 1..=100 {
            log.append(n, Event::Shaky { test: test_id("t"), commit: test_oid(n) }).unwrap();
        }
        let held = log.after(0, usize::MAX).unwrap();
        assert_eq!(held.len(), 100);
        let same = || log.after(0, usize::MAX).unwrap().iter().zip(&held).filter(|(a, b)| std::ptr::eq(&a.event, &b.event)).count();
        std::thread::scope(|s| (0..20).map(|_| s.spawn(same)).collect::<Vec<_>>().into_iter().for_each(|r| assert_eq!(r.join().unwrap(), 100)));
    }

    #[test]
    fn a_pack_later_thread_folds_its_reads_under_its_spawn_name() {
        let dir = std::env::temp_dir().join(format!("land-pack-fold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");
        std::fs::write(&path, b"{}\n").unwrap();
        pack_later(&path, None, 0);
        crate::testwait::until("the pack thread's fold under land-log-pack", || {
            fleetd_infra::dutyio::snapshot().iter().any(|(name, ..)| name == "land-log-pack")
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn test_oid(n: u64) -> Oid {
        Oid::try_from(format!("{n:040x}")).unwrap()
    }

    fn test_place(base: u64, n: u64) -> Place {
        Place { commit: test_oid(base + n), tree: test_oid(base + 100 + n), parent: test_oid(base + n - 1) }
    }

    fn test_id(name: &str) -> TestId {
        TestId::try_from(["crate-a".to_string(), "suite".into(), name.into()]).unwrap()
    }

    fn test_proof(test: &TestId, place: &Place, answer: Answer, inputs: &str, runner: &str, job: &str, at: u64) -> Event {
        Event::Answered(Proof {
            check: Check::Test(test.clone()),
            place: place.clone(),
            answer,
            inputs: Some(inputs.into()),
            runner: runner.into(),
            job: job.into(),
            started_ms: at,
            ended_ms: at + 10,
            core_ms: 10, tests_ms: 0 })
    }

    fn temp_log_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_open_writes_compact_rows_and_reads_both_legacy_and_compact() {
        use crate::seams::Choose;

        let (t1, t2, t3) = (test_id("t_one"), test_id("t_two"), test_id("t_three"));
        let (p1, p2, p3) = (test_place(100, 1), test_place(100, 2), test_place(100, 3));

        let dir = temp_log_dir("land-default-compact-mixed");
        let path = dir.join("log.jsonl");

        // 1. Seed a legacy prefix (as an older engine wrote before upgrade).
        let legacy_log = Rows::open_legacy(&path).unwrap();
        let touched_other = Touched { paths: ["other/unique_trigger.rs".into()].into(), parts: ["other-crate".into()].into(), ..Touched::default() };
        legacy_log
            .append_all(
                100,
                vec![
                    Event::Landed(Landed::plain(ChangeId("c1".into()), "alice".into(), p1.clone(), 100)),
                    Event::Listed { place: p1.clone(), reads: vec![(t1.clone(), Some("d1".into())), (t2.clone(), Some("d2".into())), (t3.clone(), Some("d3".into()))], guards: vec![], gone: vec![] },
                    Event::Landed(Landed { touched: touched_other.clone(), chosen: vec![t2.clone(), t1.clone()], ..Landed::plain(ChangeId("c2".into()), "bob".into(), p2.clone(), 100) }),
                    Event::Line(Line::Listed { commit: p2.commit.clone(), reads: vec![(t1.clone(), Some("d1".into()))], guards: vec![], gone: vec![] }),
                    test_proof(&t1, &p2, Answer::Passed, "d1", "box-a", "j1", 100),
                    test_proof(&t2, &p2, Answer::Passed, "d2", "box-a", "j1", 100),
                    test_proof(&t3, &p2, Answer::Failed, "d3", "box-a", "j1", 100),
                ],
            )
            .unwrap();
        drop(legacy_log);

        let raw_legacy = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_legacy.contains("passed_batch"), "legacy fixture must start uncompacted:\n{raw_legacy}");
        let legacy_lines: Vec<serde_json::Value> = raw_legacy.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(legacy_lines.len(), 7, "all 7 events must start as legacy rows");
        assert_eq!(legacy_lines[0]["event"]["landed"]["chosen"], serde_json::json!([]));
        assert_eq!(legacy_lines[0]["event"]["landed"]["waited"], serde_json::json!([]));
        assert_eq!(
            legacy_lines[2]["event"]["landed"]["chosen"],
            serde_json::json!([["crate-a", "suite", "t_two"], ["crate-a", "suite", "t_one"]])
        );
        for line in raw_legacy.lines() {
            let _: Entry = serde_json::from_str(line).expect("legacy line must deserialize directly as Entry");
        }

        // 2. Before PassedBatch, FromLog selects t3 because it failed on p2 (touching other/unique_trigger.rs).
        let from_log_before = crate::choose::FromLog::new(crate::choose::Rules::default(), std::sync::Arc::new(Rows::open(&path).unwrap()));
        assert_eq!(
            from_log_before.choose(&p3, &touched_other, &crate::seams::Past::default(), 10_000).tests.into_iter().map(|p| p.test).collect::<Vec<_>>(),
            vec![t3.clone()],
            "FromLog must select t3 while its failure on p2 is still un-cleared"
        );
        drop(from_log_before);

        // Append compact rows directly via default Rows::open (no setting) to the same file.
        let mut tail = Tail::default();
        let (anew1, tail_legacy) = tail.rows(&path).unwrap();
        assert!(anew1 && tail_legacy.len() == 7);

        let compact_log = Rows::open(&path).unwrap();
        compact_log
            .append_all(
                200,
                vec![
                    Event::Landed(Landed { chosen: vec![t3.clone(), t1.clone()], ..Landed::plain(ChangeId("c3".into()), "carol".into(), p3.clone(), 200) }),
                    test_proof(&t1, &p3, Answer::Passed, "d1", "box-b", "j2", 200),
                    test_proof(&t2, &p3, Answer::Passed, "d2", "box-b", "j2", 200),
                    test_proof(&t3, &p3, Answer::Passed, "d3", "box-b", "j2", 200),
                    test_proof(&t3, &p2, Answer::Passed, "d3", "box-b", "j2_p2", 200),
                    test_proof(&t1, &p2, Answer::Passed, "d1", "box-b", "j2_p2", 200),
                ],
            )
            .unwrap();
        drop(compact_log);

        let raw_mixed = std::fs::read_to_string(&path).unwrap();
        assert!(raw_mixed.contains("\"passed_batch\""), "default Rows::open must emit passed_batch");
        let c3_line: serde_json::Value = raw_mixed.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).find(|v| v["event"]["landed"]["change"] == "c3").unwrap();
        assert_eq!(c3_line["event"]["landed"]["chosen"], serde_json::json!([2, 0]), "default Rows::open must emit catalog indices in Landed.chosen");

        // 3. Default Rows::open, read(), look(), incremental Tail, and Lifecycle all read mixed legacy + compact seamlessly.
        let reopened_default = Rows::open(&path).unwrap();
        let reopened_rows = reopened_default.after(0, usize::MAX).unwrap();
        let disk_rows = read(&path).unwrap();
        let (look_rows, strange) = look(&path).unwrap();
        assert_eq!(strange, None);
        assert_eq!(reopened_rows, disk_rows);
        assert_eq!(look_rows, disk_rows);

        let (anew2, tail_compact) = tail.rows(&path).unwrap();
        assert!(!anew2 && !tail_compact.is_empty());
        let mut tail_all = tail_legacy;
        tail_all.extend(tail_compact);
        assert_eq!(tail_all, disk_rows);

        let mut life = Lifecycle::default();
        let life_rows = life.read(&path, true).unwrap();
        assert_eq!(life_rows.len(), 3, "Lifecycle must decode all 3 mixed legacy+compact Landed rows");

        // Verify Clocks and choose::FromLog both saw the PassedBatch clear t3's failure on p2.
        let mut clocks = Clocks::default();
        clocks.read(&disk_rows);
        assert_eq!(clocks.of(&t3).and_then(|c| c.last_green.as_ref()).map(|m| &m.commit), Some(&p3.commit));
        let from_log = crate::choose::FromLog::new(crate::choose::Rules::default(), std::sync::Arc::new(reopened_default));
        assert!(
            from_log.choose(&p3, &touched_other, &crate::seams::Past::default(), 10_000).tests.is_empty(),
            "FromLog must clear t3 red on p2 when PassedBatch passes it"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // or compaction silently drops chosen test order, inputs overrides, core_ms, or last_green/open_reds fidelity
    #[test]
    fn compact_journal_733_passing_and_2_red_under_10kb_and_10_rows_with_exact_replay() {
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = |n: u64| Place { commit: oid(n + 1000), tree: oid(n + 2000), parent: oid(n + 999) };
        let test = |t: usize| {
            TestId::try_from([
                "fleetd-fab".to_string(),
                "suite_b".into(),
                format!("placement_wave2_reserves_land::a_busy_p0_below_its_ask_grows_beside_a_p0_whose_cores_are_held_on_another_node_{t:04}"),
            ])
            .unwrap()
        };
        let digest = |t: usize, rev: usize| format!("{:064x}", (t as u64 + 1) * 1_000_003 + rev as u64);

        let dir = std::env::temp_dir().join(format!("land-compact-red-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");

        // Build uncompacted reference oracle directly as Entry list (legacy individual Answered + full chosen).
        let mut oracle: Vec<Entry> = Vec::new();
        let mut push_oracle = |at_ms: u64, event: Event| {
            let seq = oracle.len() as u64 + 1;
            oracle.push(Entry::new(seq, at_ms, event));
        };

        let log = Rows::open(&path).unwrap().with_compact_write(true);

        // Head 1: initial landing + 1,000-test catalog listing + initial greens for the 2 tests that will go red on head 2.
        let h1 = place(1);
        let land1 = Landed::plain(ChangeId("c1".into()), "neon".into(), h1.clone(), 100);
        let catalog_reads: Vec<(TestId, Option<Digest>)> = (0..1000).map(|t| (test(t), Some(digest(t, 1).into()))).collect();
        let listed1 = Event::Listed { place: h1.clone(), reads: catalog_reads.clone(), guards: vec![], gone: vec![] };
        let seed_green = |t: usize| Proof {
            check: Check::Test(test(t)),
            place: h1.clone(),
            answer: Answer::Passed,
            inputs: Some(digest(t, 1).into()),
            runner: "box-a".into(),
            job: "job_seed".into(),
            started_ms: 100,
            ended_ms: 110,
            core_ms: 10, tests_ms: 0 };
        let h1_events = vec![
            Event::Landed(land1),
            listed1,
            Event::Answered(seed_green(998)),
            Event::Answered(seed_green(999)),
        ];
        for ev in &h1_events {
            push_oracle(100, ev.clone());
        }
        log.append_all(100, h1_events).unwrap();

        // Incremental Tail primed right after head 1.
        let mut tail = Tail::default();
        let (anew1, tail_h1) = tail.rows(&path).unwrap();
        assert!(anew1 && !tail_h1.is_empty());

        let bytes_before_h2 = std::fs::metadata(&path).unwrap().len();
        let lines_before_h2 = std::fs::read(&path).unwrap().iter().filter(|&&b| b == b'\n').count();

        // Head 2: realistic landing with 733 chosen tests (non-trivial scattered order, disjoint from the 2 red tests 998 & 999),
        // 733 passing tests + 2 failing tests + types + secrets.
        let h2 = place(2);
        let chosen: Vec<TestId> = (0..733).map(|i| test((i * 17 + 3) % 998)).collect();
        let land2 = Landed { touched: Touched {
                paths: ["rust/crates/fleetd-land/src/log.rs".into()].into(),
                parts: ["rust/crates/fleetd-land".into()].into(),
                ..Touched::default()
            }, chosen: chosen.clone(), ..Landed::plain(ChangeId("lane/rung3d-bench-1223".into()), "fleet-demopc".into(), h2.clone(), 200) };

        let h2_events = vec![
            Event::Landed(land2),
            Event::Answered(Proof {
                check: Check::Secrets,
                place: h2.clone(),
                answer: Answer::Passed,
                inputs: None,
                runner: "hub".into(),
                job: "job_sec".into(),
                started_ms: 200,
                ended_ms: 205,
                core_ms: 5, tests_ms: 0 }),
            Event::Answered(Proof {
                check: Check::Types(["rust/crates/fleetd-land".into()].into()),
                place: h2.clone(),
                answer: Answer::Passed,
                inputs: None,
                runner: "box-b".into(),
                job: "job_types".into(),
                started_ms: 200,
                ended_ms: 250,
                core_ms: 50, tests_ms: 0 }),
        ];

        // 733 passing tests sharing (place, runner, job, started_ms, ended_ms), with 2 having non-default core_ms
        // and 2 having overridden inputs digests, plus 2 failing tests interleaved in the same append_all batch.
        let mut h2_answers: Vec<Event> = Vec::new();
        for (i, t) in chosen.iter().enumerate() {
            let orig_idx = (i * 17 + 3) % 998;
            let inputs = if i == 5 {
                Some(digest(orig_idx, 99).into())
            } else if i == 10 {
                None
            } else {
                Some(digest(orig_idx, 1).into())
            };
            let core_ms = if i == 7 { 999 } else { 472 };
            h2_answers.push(Event::Answered(Proof {
                check: Check::Test(t.clone()),
                place: h2.clone(),
                answer: Answer::Passed,
                inputs,
                runner: "box-a".into(),
                job: "job_73a6eb48b13f05e75a3ca73e".into(),
                started_ms: 250,
                ended_ms: 900,
                core_ms, tests_ms: 0 }));
            if i == 100 {
                h2_answers.push(Event::Answered(Proof {
                    check: Check::Test(test(998)),
                    place: h2.clone(),
                    answer: Answer::Failed,
                    inputs: Some(digest(998, 2).into()),
                    runner: "box-a".into(),
                    job: "job_red_1".into(),
                    started_ms: 250,
                    ended_ms: 910,
                    core_ms: 120, tests_ms: 0 }));
            }
            if i == 400 {
                h2_answers.push(Event::Answered(Proof {
                    check: Check::Test(test(999)),
                    place: h2.clone(),
                    answer: Answer::Failed,
                    inputs: Some(digest(999, 2).into()),
                    runner: "box-b".into(),
                    job: "job_red_2".into(),
                    started_ms: 250,
                    ended_ms: 920,
                    core_ms: 130, tests_ms: 0 }));
            }
        }

        for ev in &h2_events {
            push_oracle(200, ev.clone());
        }
        for ev in &h2_answers {
            push_oracle(900, ev.clone());
        }
        log.append_all(200, h2_events).unwrap();
        log.append_all(900, h2_answers).unwrap();
        drop(log);

        let bytes_after_h2 = std::fs::metadata(&path).unwrap().len();
        let lines_after_h2 = std::fs::read(&path).unwrap().iter().filter(|&&b| b == b'\n').count();
        let delta_bytes = bytes_after_h2 - bytes_before_h2;
        let delta_lines = lines_after_h2 - lines_before_h2;

        // Budget gate: < 10 KB and <= 10 rows for a 733-test landing + 733 passing + 2 red + types + secrets.
        println!("compact head 2: {delta_bytes} bytes, {delta_lines} rows");
        assert!(delta_bytes < 10_000, "head 2 took {delta_bytes} bytes (budget < 10_000 bytes)");
        assert!(delta_lines <= 10, "head 2 took {delta_lines} rows (budget <= 10 rows)");

        // Replay from disk via read(), look(), and incremental Tail, and assert exact state parity with oracle.
        let disk_rows = read(&path).unwrap();
        let (look_rows, strange) = look(&path).unwrap();
        assert_eq!(strange, None);
        assert_eq!(disk_rows, look_rows);

        let (anew2, tail_h2) = tail.rows(&path).unwrap();
        assert!(!anew2);
        let mut tail_all = tail_h1;
        tail_all.extend(tail_h2);
        assert_eq!(tail_all, disk_rows);

        // Verify Landed.chosen was reconstructed in exact original order.
        let landed2 = disk_rows
            .iter()
            .find_map(|e| match &e.event {
                Event::Landed(l) if l.place.commit == h2.commit => Some(l),
                _ => None,
            })
            .unwrap();
        assert_eq!(landed2.chosen, chosen[..NAMED_CHOSEN]);
        assert_eq!(landed2.chosen_count(), 733);

        // Verify Clocks + open_reds match uncompacted oracle identically.
        let mut c_oracle = Clocks::default();
        c_oracle.read(&oracle);
        let mut c_disk = Clocks::default();
        c_disk.read(&disk_rows);

        let all_oracle: Vec<_> = c_oracle.all().map(|(t, c)| (t.clone(), c.last_green.as_ref().map(|m| (&m.commit, m.at_ms)), c.first_red().map(|m| (&m.commit, m.at_ms)), c.unsteady)).collect();
        let all_disk: Vec<_> = c_disk.all().map(|(t, c)| (t.clone(), c.last_green.as_ref().map(|m| (&m.commit, m.at_ms)), c.first_red().map(|m| (&m.commit, m.at_ms)), c.unsteady)).collect();
        assert_eq!(all_disk, all_oracle);

        let reds_oracle: Vec<_> = crate::heads::open_reds(&oracle).into_iter().map(|r| (r.test, r.first_red, r.last_green, r.suspects, r.job)).collect();
        let reds_disk: Vec<_> = crate::heads::open_reds(&disk_rows).into_iter().map(|r| (r.test, r.first_red, r.last_green, r.suspects, r.job)).collect();
        assert_eq!(reds_disk, reds_oracle);
        assert_eq!(reds_disk.len(), 2);

        // Verify sparse overrides (inputs and core_ms) round-tripped identically.
        let mut disk_proofs: Vec<Proof> = Vec::new();
        for e in &disk_rows {
            e.event.for_each_proof(|p| disk_proofs.push(p));
        }
        let find_p = |t: &TestId| disk_proofs.iter().find(|p| p.place == h2 && p.check == Check::Test(t.clone())).unwrap();
        assert_eq!(find_p(&chosen[5]).inputs, Some(digest(5 * 17 + 3, 99).into()));
        assert_eq!(find_p(&chosen[10]).inputs, None);
        assert_eq!(find_p(&chosen[7]).core_ms, 999);
        assert_eq!(find_p(&chosen[8]).core_ms, 472);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_uncompacted_jsonl_replays_and_upgrades_cleanly() {
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = |n: u64| Place { commit: oid(n + 10), tree: oid(n + 20), parent: oid(n + 9) };
        let t1 = TestId::try_from(["crate-a".to_string(), "suite".into(), "legacy_t1".into()]).unwrap();
        let t2 = TestId::try_from(["crate-a".to_string(), "suite".into(), "legacy_t2".into()]).unwrap();

        let dir = std::env::temp_dir().join(format!("land-legacy-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");

        // Write legacy pre-compaction JSONL directly.
        let p1 = place(1);
        let legacy_lines = [
            serde_json::json!({
                "seq": 1, "at_ms": 10,
                "event": {"listed": {"place": p1, "reads": [[["crate-a","suite","legacy_t1"], "d1"], [["crate-a","suite","legacy_t2"], "d2"]], "guards": [], "gone": []}}
            }),
            serde_json::json!({
                "seq": 2, "at_ms": 20,
                "event": {"landed": {
                    "change": "legacy-c1", "author": "alice", "place": p1,
                    "touched": {"paths": ["a.rs"], "parts": ["crate-a"], "dangers": []},
                    "chosen": [["crate-a","suite","legacy_t2"], ["crate-a","suite","legacy_t1"]],
                    "asked_at_ms": 15, "waited": [], "undoes": null
                }}
            }),
            serde_json::json!({
                "seq": 3, "at_ms": 30,
                "event": {"answered": {
                    "check": {"test": ["crate-a","suite","legacy_t1"]}, "place": p1,
                    "answer": "passed", "inputs": "d1", "runner": "box", "job": "j1",
                    "started_ms": 20, "ended_ms": 30, "core_ms": 10
                }}
            }),
        ];
        let mut raw = String::new();
        for l in &legacy_lines {
            raw.push_str(&l.to_string());
            raw.push('\n');
        }
        std::fs::write(&path, &raw).unwrap();

        // Open with default Rows::open (reads legacy + primes catalog), then append a new compact landing + passing batch.
        let log = Rows::open(&path).unwrap();
        let p2 = place(2);
        log.append_all(40, vec![
            Event::Landed(Landed { chosen: vec![t1.clone(), t2.clone()], ..Landed::plain(ChangeId("new-c2".into()), "bob".into(), p2.clone(), 40) }),
            Event::Answered(Proof {
                check: Check::Test(t1.clone()),
                place: p2.clone(),
                answer: Answer::Passed,
                inputs: Some("d1".into()),
                runner: "box".into(),
                job: "j2".into(),
                started_ms: 40,
                ended_ms: 50,
                core_ms: 12, tests_ms: 0 }),
            Event::Answered(Proof {
                check: Check::Test(t2.clone()),
                place: p2.clone(),
                answer: Answer::Passed,
                inputs: Some("d2".into()),
                runner: "box".into(),
                job: "j2".into(),
                started_ms: 40,
                ended_ms: 50,
                core_ms: 12, tests_ms: 0 }),
        ]).unwrap();
        drop(log);

        let rows = read(&path).unwrap();
        let mut clocks = Clocks::default();
        clocks.read(&rows);
        assert_eq!(clocks.of(&t1).and_then(|c| c.last_green.as_ref()).map(|m| &m.commit), Some(&p2.commit));
        assert_eq!(clocks.of(&t2).and_then(|c| c.last_green.as_ref()).map(|m| &m.commit), Some(&p2.commit));
        let landed1 = rows.iter().find_map(|e| match &e.event { Event::Landed(l) if l.change.0 == "legacy-c1" => Some(l), _ => None }).unwrap();
        assert_eq!(landed1.chosen, vec![t2.clone(), t1.clone()]);
        let landed2 = rows.iter().find_map(|e| match &e.event { Event::Landed(l) if l.change.0 == "new-c2" => Some(l), _ => None }).unwrap();
        assert_eq!(landed2.chosen, vec![t1, t2]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // danger: revert: a red that was cured by the next answer stands again, or the other way round, so a change that is not guilty goes out
    #[test]
    fn the_short_form_keeps_the_order_of_two_answers_of_one_test() {
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let place = Place { commit: oid(1), tree: oid(2), parent: oid(3) };
        let test = |n: &str| TestId::try_from(["crate-a".to_string(), "suite".into(), n.into()]).unwrap();
        let answer = |n: &str, answer: Answer| Event::Answered(Proof { check: Check::Test(test(n)), place: place.clone(), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 1, ended_ms: 2, core_ms: 1 , tests_ms: 0 });
        let written = vec![answer("again", Answer::Failed), answer("again", Answer::Passed), answer("other", Answer::Passed)];
        let mut read = Vec::new();
        for event in compact_events(written) {
            event.for_each_proof(|p| {
                if p.check == Check::Test(test("again")) {
                    read.push(p.answer);
                }
            });
        }
        assert_eq!(read, [Answer::Failed, Answer::Passed]);
    }

    #[test]
    fn heads_say_incremental_cache_reads_compact_rows_identically_to_legacy() {
        let (t1, t2, t3) = (test_id("h_one"), test_id("h_two"), test_id("h_three"));
        let (p1, p2, p3) = (test_place(500, 1), test_place(500, 2), test_place(500, 3));

        let dir = temp_log_dir("land-heads-compact-cache");
        let legacy_path = dir.join("legacy.jsonl");
        let compact_path = dir.join("compact.jsonl");

        let phase_a = vec![
            Event::Landed(Landed::plain(ChangeId("c1".into()), "alice".into(), p1.clone(), 100)),
            Event::Listed { place: p1.clone(), reads: vec![(t1.clone(), Some("d1".into())), (t2.clone(), Some("d2".into())), (t3.clone(), Some("d3".into()))], guards: vec![], gone: vec![] },
            Event::Landed(Landed { chosen: vec![t2.clone(), t1.clone()], ..Landed::plain(ChangeId("c2".into()), "bob".into(), p2.clone(), 100) }),
            Event::Line(Line::Listed { commit: p2.commit.clone(), reads: vec![(t1.clone(), Some("d1".into()))], guards: vec![], gone: vec![] }),
            test_proof(&t1, &p2, Answer::Passed, "d1", "box-a", "j1", 100),
            test_proof(&t2, &p2, Answer::Passed, "d2", "box-a", "j1", 100),
            test_proof(&t3, &p2, Answer::Failed, "d3", "box-a", "j1", 100),
        ];

        {
            Rows::open_legacy(&legacy_path).unwrap().append_all(100, phase_a.clone()).unwrap();
            Rows::open(&compact_path).unwrap().append_all(100, phase_a).unwrap();
        }
        assert!(std::fs::read_to_string(&compact_path).unwrap().contains("\"passed_batch\""));

        let now_ms = 1_000;
        let legacy_a = crate::heads::say(&legacy_path, now_ms).unwrap();
        let compact_a = crate::heads::say(&compact_path, now_ms).unwrap();
        assert!(legacy_a[0].contains("2 landed, 0 refused") && compact_a[0].contains("2 landed, 0 refused"), "legacy={legacy_a:?}\ncompact={compact_a:?}");
        assert_eq!(compact_a[1..], legacy_a[1..], "phase A lines after entry-count header must match legacy verbatim");
        assert!(compact_a.iter().any(|l| l.starts_with("RED ") && l.contains("h_three")), "{compact_a:?}");

        // Append Phase B delta (uses catalog indices from Phase A + PassedBatch that clears t3's RED).
        let phase_b = vec![
            Event::Landed(Landed { chosen: vec![t3.clone(), t1.clone()], ..Landed::plain(ChangeId("c3".into()), "carol".into(), p3.clone(), 200) }),
            test_proof(&t1, &p3, Answer::Passed, "d1", "box-a", "j2", 200),
            test_proof(&t2, &p3, Answer::Passed, "d2", "box-a", "j2", 200),
            test_proof(&t3, &p3, Answer::Passed, "d3", "box-a", "j2", 200),
        ];
        {
            Rows::open_legacy(&legacy_path).unwrap().append_all(200, phase_b.clone()).unwrap();
            Rows::open(&compact_path).unwrap().append_all(200, phase_b).unwrap();
        }

        // Warm delta-append scan on compact_path must preserve Catalog across IncrementalCache and clear t3's RED.
        let legacy_b = crate::heads::say(&legacy_path, now_ms).unwrap();
        let compact_b = crate::heads::say(&compact_path, now_ms).unwrap();
        assert!(legacy_b[0].contains("3 landed, 0 refused") && compact_b[0].contains("3 landed, 0 refused"), "legacy={legacy_b:?}\ncompact={compact_b:?}");
        assert!(!compact_b.iter().any(|l| l.starts_with("RED ") && l.contains("h_three")), "{compact_b:?}");
        assert_eq!(compact_b[1..], legacy_b[1..], "every line after entry-count header must match legacy verbatim");

        // Verbatim parity between warm incremental cache and a fresh cold sibling copy.
        let cold_copy = dir.join("compact_cold.jsonl");
        std::fs::copy(&compact_path, &cold_copy).unwrap();
        assert_eq!(compact_b, crate::heads::say(&cold_copy, now_ms).unwrap());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn clock_snap(c: &Clocks) -> Vec<(TestId, Option<Oid>, Option<Oid>, u32)> {
        c.all()
            .map(|(t, s)| (t.clone(), s.last_green.as_ref().map(|m| m.commit.clone()), s.first_red().map(|m| m.commit.clone()), s.unsteady))
            .collect()
    }

    fn passes(rows: &[Entry]) -> usize {
        let mut n = 0;
        rows.iter().for_each(|e| e.event.for_each_proof(|p| n += usize::from(p.answer == Answer::Passed)));
        n
    }

    fn whole_round(asked: usize) -> Event {
        Event::Beat { tally: None, part: "behind".into(), round: 1, did: "ended".into(), ended: Some(Ended { asked, answered: asked }) }
    }

    // danger: reached-people: a round is called whole, or a change is taken out, on passes that only the killed engine ever held.
    // What a kill leaves is what the file holds then, cut anywhere in its last write
    #[test]
    fn a_kill_at_any_byte_leaves_no_row_that_rests_on_a_pass_that_is_not_there() {
        let dir = temp_log_dir("land-kill-window");
        let (path, dead) = (dir.join("log.jsonl"), dir.join("dead.jsonl"));
        let log = Rows::open(&path).unwrap().with_green_flush_limits(512, 3_600_000);
        let (p, tests) = (test_place(1, 1), [test_id("a"), test_id("b"), test_id("c")]);
        log.append(1, Event::Listed { place: p.clone(), reads: tests.iter().map(|t| (t.clone(), Some("d".into()))).collect(), guards: vec![], gone: vec![] }).unwrap();
        let begun = std::fs::metadata(&path).unwrap().len() as usize;
        for (n, t) in tests.iter().enumerate() {
            log.append(10 + n as u64, test_proof(t, &p, Answer::Passed, "d", "box", &format!("j{}", n / 2), 9)).unwrap();
        }
        // Killed now, they were never judged.
        assert_eq!(passes(&read(&path).unwrap()), 0);
        log.append(20, whole_round(3)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for cut in begun..=bytes.len() {
            std::fs::write(&dead, &bytes[..cut]).unwrap();
            let rows = Rows::open(&dead).unwrap().after(0, usize::MAX).unwrap();
            let ended = rows.iter().any(|e| matches!(e.event, Event::Beat { .. }));
            assert!(!ended || passes(&rows) == 3, "cut at {cut}: {rows:?}");
        }
        assert_eq!(passes(&read(&path).unwrap()), 3);
        // Whoever acts outside the log reads it first, and what a reader was told is on the disk.
        log.append(30, test_proof(&tests[0], &p, Answer::Passed, "d", "box", "j9", 29)).unwrap();
        assert_eq!((passes(&log.after(0, usize::MAX).unwrap()), passes(&read(&path).unwrap())), (4, 4));
        drop(log);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // room again a round is called whole without it
    #[test]
    fn a_pass_the_full_disk_did_not_take_is_written_before_any_later_row() {
        let dir = temp_log_dir("land-full-disk");
        let path = dir.join("log.jsonl");
        let log = Rows::open(&path).unwrap().with_green_flush_limits(512, 3_600_000);
        let (p, tests) = (test_place(1, 1), [test_id("a"), test_id("b"), test_id("c")]);
        let pass = |n: usize, job: &str| test_proof(&tests[n], &p, Answer::Passed, "d", "box", job, 9);
        log.append(1, pass(0, "j1")).unwrap();
        log.append(2, pass(1, "j2")).unwrap();
        log.set_full(true);
        // The writer of the two hears nothing of this, as when the clock writes them.
        assert!(log.flush().is_err());
        assert!(log.append(3, whole_round(2)).is_err());
        assert!(log.after(0, usize::MAX).is_err());
        log.set_full(false);
        assert_eq!(log.append(4, Event::Answered(Proof { answer: Answer::Failed, ..match pass(0, "j3") { Event::Answered(p) => p, _ => unreachable!() } })).unwrap(), 3);
        let rows = read(&path).unwrap();
        assert_eq!((passes(&rows), rows.len()), (2, 3), "{rows:?}");
        assert!(matches!(&rows[2].event, Event::Answered(Proof { answer: Answer::Failed, .. })), "the red came last: {rows:?}");
        assert_eq!(log.after(0, usize::MAX).unwrap(), rows);

        // With nothing written after it, the next reader brings it to the disk.
        log.append(5, pass(2, "j4")).unwrap();
        log.set_full(true);
        assert!(log.flush().is_err());
        log.set_full(false);
        assert_eq!(passes(&log.after(0, usize::MAX).unwrap()), 3);
        assert_eq!(read(&path).unwrap(), log.after(0, usize::MAX).unwrap());
        drop(log);
        assert_eq!(passes(&Rows::open(&path).unwrap().after(0, usize::MAX).unwrap()), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // danger: reached-people: landing stands still: the box loses its power in a write, a page of it reads as zeros, and no engine starts on the
    // log again, because the rows after the hole are taken for those of a later write
    #[test]
    fn a_hole_in_a_write_of_passes_given_at_different_times_ends_the_log_there() {
        let dir = temp_log_dir("land-hole");
        let path = dir.join("log.jsonl");
        let log = Rows::open(&path).unwrap().with_green_flush_limits(512, 3_600_000);
        let p = test_place(1, 1);
        log.append(1, whole_round(0)).unwrap();
        let begun = std::fs::metadata(&path).unwrap().len() as usize;
        for n in 0..3u64 {
            log.append(10 + n, test_proof(&test_id(&format!("t{n}")), &p, Answer::Passed, "d", "box", &format!("j{n}"), 9)).unwrap();
        }
        log.append(20, whole_round(3)).unwrap();
        drop(log);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[begun..begun + 40].fill(0);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(look(&path).unwrap().0.len(), 1);
        assert_eq!(Rows::open(&path).unwrap().after(0, usize::MAX).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // danger: revert: rows that are packed together read as other answers than rows written one by one, so an innocent change goes out
    #[test]
    fn single_row_passed_appends_coalesce_with_clocks_parity_and_timer_flush() {
        let dir = temp_log_dir("land-10k-cadence");
        let (compact_path, legacy_path) = (dir.join("compact.jsonl"), dir.join("legacy.jsonl"));
        let tests: Vec<TestId> = (0..100).map(|i| test_id(&format!("cadence_test_{i:04}"))).collect();
        let digests: Vec<String> = (0..100).map(|i| format!("{:064x}", i as u64 + 1)).collect();

        let compact = Rows::open(&compact_path).unwrap().with_green_flush_limits(64, 3_600_000);
        let legacy = Rows::open_legacy(&legacy_path).unwrap();

        let h0 = test_place(10, 1);
        let listed = Event::Listed {
            place: h0.clone(),
            reads: tests.iter().zip(&digests).map(|(t, d)| (t.clone(), Some(d.clone().into()))).collect(),
            guards: vec![],
            gone: vec![],
        };
        compact.append(1, listed.clone()).unwrap();
        legacy.append(1, listed).unwrap();

        // 10 heads x 100 single-row Passed appends (alternating append and 1-element append_all). Each one of the legacy log is a
        // sync of the drive: 10,000 of them took 82 to 120 s on a busy box.
        for head in 1..=10u64 {
            let p = test_place(10, head);
            let land = Event::Landed(Landed::plain(ChangeId(format!("c{head}")), "neon".into(), p.clone(), head * 10_000));
            compact.append(head * 10_000, land.clone()).unwrap();
            legacy.append(head * 10_000, land).unwrap();
            let job = format!("job_head_{head}");
            for i in 0..100usize {
                let at_ms = head * 10_000 + 100 + i as u64;
                let ev = test_proof(&tests[i], &p, Answer::Passed, &digests[i], "box-a", &job, head * 10_000);
                if head % 2 == 1 {
                    compact.append(at_ms, ev.clone()).unwrap();
                } else {
                    compact.append_all(at_ms, vec![ev.clone()]).unwrap();
                }
                legacy.append(at_ms, ev).unwrap();
            }
            if head == 5 {
                let red = test_proof(&tests[7], &p, Answer::Failed, &digests[7], "box-a", "job_red", head * 10_000 + 2_000);
                compact.append(head * 10_000 + 2_000, red.clone()).unwrap();
                legacy.append(head * 10_000 + 2_000, red).unwrap();
            }
        }
        drop(compact);
        drop(legacy);

        let raw_compact = std::fs::read_to_string(&compact_path).unwrap();
        let raw_legacy = std::fs::read_to_string(&legacy_path).unwrap();
        let compact_lines = raw_compact.lines().count();
        let batch_lines = raw_compact.lines().filter(|l| l.contains("\"passed_batch\"")).count();
        assert!((10..=25).contains(&batch_lines), "expected 10..=25 PassedBatch rows for 1,000 single-row passes, got {batch_lines} (total lines {compact_lines})");
        assert!(compact_lines <= 40, "expected <= 40 total compact lines, got {compact_lines}");
        assert!(!raw_legacy.contains("\"passed_batch\""), "open_legacy oracle must remain strictly legacy");
        assert!(raw_compact.len() * 10 < raw_legacy.len(), "expected >10x byte savings: compact={} legacy={}", raw_compact.len(), raw_legacy.len());

        // Exact Clocks + 7.1 reader parity across Rows::open, read(), look(), and Tail.
        let compact_rows = Rows::open(&compact_path).unwrap().after(0, usize::MAX).unwrap();
        let legacy_rows = read(&legacy_path).unwrap();
        assert_eq!(passes(&compact_rows), 1_000);
        assert_eq!(read(&compact_path).unwrap(), compact_rows);
        assert_eq!(look(&compact_path).unwrap(), (compact_rows.clone(), None));
        let mut tail = Tail::default();
        assert_eq!(tail.rows(&compact_path).unwrap().1, compact_rows);

        let (mut c_compact, mut c_legacy) = (Clocks::default(), Clocks::default());
        c_compact.read(&compact_rows);
        c_legacy.read(&legacy_rows);
        assert_eq!(clock_snap(&c_compact), clock_snap(&c_legacy));

        // Idle timer flushes buffered passes on its own within a short window without flush() or drop().
        let timer_path = dir.join("timer.jsonl");
        let timer_log = Rows::open(&timer_path).unwrap().with_green_flush_limits(512, 50);
        timer_log.append(10, test_proof(&tests[0], &h0, Answer::Passed, &digests[0], "box", "jt", 1)).unwrap();
        timer_log.append(11, test_proof(&tests[1], &h0, Answer::Passed, &digests[1], "box", "jt", 1)).unwrap();
        timer_log.wait_until_flushed();
        assert_eq!(passes(&read(&timer_path).unwrap()), 2, "timer thread must flush buffered passes");
        assert!(std::fs::read_to_string(&timer_path).unwrap().contains("\"passed_batch\""));
        drop(timer_log);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // danger: lost-data: folding a mixed legacy+compact log drops catalog entries or corrupts PassedBatch replay
    #[test]
    fn fold_of_mixed_legacy_and_compact_log_writes_compact_and_preserves_clocks() {
        const HOUR: u64 = 3_600_000;
        let dir = temp_log_dir("land-mixed-fold");
        let path = dir.join("log.jsonl");
        let tests: Vec<TestId> = (0..120).map(|i| test_id(&format!("mix_fold_{i:03}"))).collect();
        let digests: Vec<String> = (0..120).map(|i| format!("{:064x}", i as u64 + 1)).collect();
        let (p1, p2, p3) = (test_place(700, 1), test_place(700, 2), test_place(700, 3));

        let mut oracle: Vec<Entry> = Vec::new();
        let mut push_oracle = |at_ms: u64, evs: &[Event]| {
            for ev in evs {
                oracle.push(Entry::new(oracle.len() as u64 + 1, at_ms, ev.clone()));
            }
        };

        // Phase 1: old legacy rows (6 hours old) -> many individual Answered rows.
        let legacy_events: Vec<Event> = std::iter::once(Event::Landed(Landed::plain(ChangeId("c1".into()), "a".into(), p1.clone(), HOUR)))
        .chain(std::iter::once(Event::Listed {
            place: p1.clone(),
            reads: tests.iter().zip(&digests).map(|(t, d)| (t.clone(), Some(d.clone().into()))).collect(),
            guards: vec![], gone: vec![],
        }))
        .chain((0..120).map(|i| test_proof(&tests[i], &p1, Answer::Passed, &digests[i], "box", "j1", HOUR)))
        .collect();
        push_oracle(HOUR, &legacy_events);
        Rows::open_legacy(&path).unwrap().append_all(HOUR, legacy_events).unwrap();

        // Phase 2: open with default compact Rows::open, lower fold threshold, write compact head 2 + head 3 (triggering fold).
        let log = Rows::open(&path).unwrap();
        {
            let mut h = log.lock();
            (h.short, h.fold_at) = (10_000, 10_000);
        }
        let h2_events: Vec<Event> = std::iter::once(Event::Landed(Landed { chosen: tests[..20].to_vec(), ..Landed::plain(ChangeId("c2".into()), "b".into(), p2.clone(), 4 * HOUR) }))
        .chain((0..120).map(|i| test_proof(&tests[i], &p2, if i == 5 { Answer::Failed } else { Answer::Passed }, &digests[i], "box", "j2", 4 * HOUR)))
        .collect();
        push_oracle(4 * HOUR, &h2_events);
        log.append_all(4 * HOUR, h2_events).unwrap();

        let h3_events: Vec<Event> = std::iter::once(Event::Landed(Landed { chosen: tests[..20].to_vec(), ..Landed::plain(ChangeId("c3".into()), "c".into(), p3.clone(), 8 * HOUR) }))
        .chain((0..120).map(|i| test_proof(&tests[i], &p3, Answer::Passed, &digests[i], "box", "j3", 8 * HOUR)))
        .collect();
        push_oracle(8 * HOUR, &h3_events);
        log.append_all(8 * HOUR, h3_events).unwrap();
        drop(log);

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"passed_batch\""), "folded log must stay compact");
        let rows = read(&path).unwrap();
        let (mut c_folded, mut c_oracle) = (Clocks::default(), Clocks::default());
        c_folded.read(&rows);
        c_oracle.read(&oracle);
        assert_eq!(clock_snap(&c_folded), clock_snap(&c_oracle));
        assert_eq!(crate::heads::open_reds(&rows).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cache_entry_nobody_asked_for_goes_at_the_census() {
        let cache = IncrementalCache::<u64>::new(8);
        cache.read(Path::new("/dev/null"), |_, _, _| Ok(()), |_| ()).unwrap();
        fleetd_infra::heap::sweep();
        assert_eq!(cache.entries_len(), 1, "just asked: it stays");
        for (asked, _) in cache.inner.lock().unwrap().entries.values_mut() {
            *asked -= fleetd_infra::filecache::IDLE;
        }
        fleetd_infra::heap::sweep();
        assert_eq!(cache.entries_len(), 0);
    }

    #[test]
    fn incremental_cache_concurrent_readers_do_not_rescan_from_zero() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}, mpsc};
        let dir = std::env::temp_dir().join(format!("land-inc-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("land.jsonl");
        let payload = "x".repeat(512 * 1024);
        std::fs::write(&path, &payload).unwrap();

        let cache = Arc::new(IncrementalCache::<u64>::new(8));
        let scans = Arc::new(AtomicUsize::new(0));
        let (tx_rescan, rx_rescan) = mpsc::channel::<()>();
        let make_scan = |scans: &Arc<AtomicUsize>, tx: Option<mpsc::Sender<()>>| {
            let scans = Arc::clone(scans);
            move |file: &mut File, read_to: &mut u64, state: &mut u64| -> Result<(), Fault> {
                if scans.fetch_add(1, Ordering::SeqCst) > 0 { if let Some(t) = &tx { let _ = t.send(()); } }
                file.seek(SeekFrom::Start(*read_to)).map_err(|e| Fault(e.to_string()))?;
                let got = std::io::copy(file, &mut std::io::sink()).map_err(|e| Fault(e.to_string()))?;
                *read_to += got;
                *state = *read_to;
                Ok(())
            }
        };

        assert_eq!(cache.read(&path, make_scan(&scans, None), |s| *s).unwrap(), payload.len() as u64);
        let (tx_in, rx_in) = mpsc::channel::<()>();
        let (c1, p1, s1) = (Arc::clone(&cache), path.clone(), Arc::clone(&scans));
        let t1 = std::thread::spawn(move || {
            c1.read(&p1, make_scan(&s1, None), |s| {
                let _ = tx_in.send(());
                let _ = rx_rescan.recv_timeout(std::time::Duration::from_millis(80));
                *s
            }).unwrap()
        });
        rx_in.recv().unwrap();
        assert_eq!(cache.read(&path, make_scan(&scans, Some(tx_rescan)), |s| *s).unwrap(), payload.len() as u64);
        assert_eq!(t1.join().unwrap(), payload.len() as u64);
        assert_eq!(scans.load(Ordering::SeqCst), 1, "concurrent reader rescanned from byte 0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// causing the next reader to see stamp.len == cur.read_to with cur.stamp != stamp and rescan a 500 MB log from byte 0 forever
    #[test]
    fn incremental_cache_does_not_rescan_from_zero_when_append_lands_during_scan() {
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        let dir = temp_log_dir("land-inc-append-during-scan");
        let path = dir.join("land.jsonl");
        let initial = "a".repeat(512 * 1024);
        std::fs::write(&path, &initial).unwrap();

        let cache = IncrementalCache::<u64>::new(8);
        let scans = AtomicUsize::new(0);
        let bytes_scanned = AtomicU64::new(0);
        let appended_during_first = AtomicBool::new(false);
        let scan = |file: &mut File, read_to: &mut u64, state: &mut u64| -> Result<(), Fault> {
            scans.fetch_add(1, Ordering::SeqCst);
            if !appended_during_first.swap(true, Ordering::SeqCst) {
                let mut w = OpenOptions::new().append(true).open(&path).unwrap();
                w.write_all("b".repeat(256).as_bytes()).unwrap();
                w.sync_data().unwrap();
            }
            file.seek(SeekFrom::Start(*read_to)).map_err(|e| Fault(e.to_string()))?;
            let got = std::io::copy(file, &mut std::io::sink()).map_err(|e| Fault(e.to_string()))?;
            bytes_scanned.fetch_add(got, Ordering::SeqCst);
            *read_to += got;
            *state = *read_to;
            Ok(())
        };

        let len1 = (initial.len() + 256) as u64;
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), len1);
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        // Call 2 with no new bytes: stamp.len == cur.read_to, must NOT rescan from byte 0.
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), len1);
        assert_eq!(scans.load(Ordering::SeqCst), 1, "append during first scan busted cache on call 2");
        assert_eq!(bytes_scanned.load(Ordering::SeqCst), len1);

        // Same-inode mtime bump with identical bytes must NOT rescan from byte 0.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(past).unwrap();
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), len1);
        assert_eq!(scans.load(Ordering::SeqCst), 1, "same-inode mtime bump with matching probes busted cache");

        // Subsequent append must scan only the 256 B delta.
        {
            let mut w = OpenOptions::new().append(true).open(&path).unwrap();
            w.write_all("c".repeat(256).as_bytes()).unwrap();
        }
        let len2 = len1 + 256;
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), len2);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(bytes_scanned.load(Ordering::SeqCst), len2, "append must scan delta only");

        // Truncation and inode swap still rebuild cleanly from byte 0.
        OpenOptions::new().write(true).open(&path).unwrap().set_len(128).unwrap();
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), 128);
        assert_eq!(scans.load(Ordering::SeqCst), 3);

        let rotated = dir.join("land.jsonl.rot");
        std::fs::write(&rotated, "d".repeat(128)).unwrap();
        std::fs::rename(&rotated, &path).unwrap();
        assert_eq!(cache.read(&path, scan, |s| *s).unwrap(), 128);
        assert_eq!(scans.load(Ordering::SeqCst), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_list_of_an_older_row_reads_as_its_first_names_and_a_count() {
        let names: Vec<[String; 3]> = (0..NAMED_CHOSEN + 3).map(|n| ["app".into(), "suite".into(), format!("t{n}")]).collect();
        let oid = |c: char| c.to_string().repeat(40);
        let row = |chosen: serde_json::Value| {
            serde_json::to_vec(&serde_json::json!({"seq": 1, "at_ms": 1, "event": {"landed": {"change": "c", "author": "a",
                "place": {"commit": oid('1'), "tree": oid('2'), "parent": oid('3')}, "touched": {"paths": [], "parts": []}, "chosen": chosen, "asked_at_ms": 1}}}))
            .unwrap()
        };
        let mut catalog = Catalog::default();
        catalog.observe_listed(&names.iter().map(|n| (TestId::try_from(n.clone()).unwrap(), None)).collect::<Vec<_>>(), &[]);
        for chosen in [serde_json::json!(names), serde_json::json!((0..names.len()).collect::<Vec<_>>())] {
            let entry = whole(&row(chosen), &catalog, &mut |_| Ok(())).unwrap().1.unwrap();
            let Event::Landed(l) = &entry.event else { panic!("{entry:?}") };
            assert_eq!((l.chosen.len(), l.chosen_count()), (NAMED_CHOSEN, NAMED_CHOSEN as u64 + 3));
            assert_eq!(l.chosen.last().unwrap(), &TestId::try_from(names[NAMED_CHOSEN - 1].clone()).unwrap());
            // Every follower of a log holds its landings: room for the names it dropped was 40 MB in each of them.
            assert_eq!(l.chosen.capacity(), NAMED_CHOSEN);
            // Written again it says the same.
            let text = lines(1, std::slice::from_ref(&entry), &mut catalog.clone(), true, false).unwrap();
            assert_eq!(whole(&text[..text.len() - 1], &catalog, &mut |_| Ok(())).unwrap().1.unwrap(), entry);
        }
    }

    // bumping mtime/ctime and busting heads_cache / IncrementalCache on the next read.
    #[test]
    fn rows_open_on_clean_log_preserves_stamp_and_still_trims_torn_tail() {
        let dir = std::env::temp_dir().join(format!("land-log-noop-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        {
            let rows = Rows::open(&path).unwrap();
            rows.append(100, Event::Read { tip: Oid::try_from("a".repeat(40)).unwrap(), by: "ann".into(), family: "f".into() , said: None, why: None }).unwrap();
        }
        let clean_len = std::fs::metadata(&path).unwrap().len();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(past).unwrap();
        let stamp_before = FileStamp::of(&std::fs::metadata(&path).unwrap());
        {
            let rows = Rows::open(&path).unwrap();
            assert_eq!(rows.after(0, 10).unwrap().len(), 1);
        }
        let stamp_after = FileStamp::of(&std::fs::metadata(&path).unwrap());
        assert_eq!(stamp_before, stamp_after, "Rows::open on a clean log must not bump mtime/ctime");

        // Torn tail is still truncated.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"seq\":2,\"torn").unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() > clean_len);
        {
            let rows = Rows::open(&path).unwrap();
            assert_eq!(rows.after(0, 10).unwrap().len(), 1);
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), clean_len, "torn half-line tail must be truncated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: packed closed logs grow ~100 MB/day forever unless pruned past keep_days,
    // while deleting the newest pack breaks answered::closed_ms (false-green on thinned commits)
    // and deleting a pack an active reader holds cuts off that reader.
    #[test]
    fn pack_pruning_deletes_expired_keeps_window_newest_and_active_reader_packs() {
        let dir = temp_log_dir("land-pack-prune");
        let path = dir.join("proj.jsonl");
        let seed_log = Rows::open(&path).unwrap();
        let p = test_place(900, 1);
        seed_log
            .append(
                100 * DAY_MS,
                Event::Landed(Landed::plain(ChangeId("c1".into()), "a".into(), p.clone(), 100 * DAY_MS)),
            )
            .unwrap();
        drop(seed_log);

        let seed_bytes = std::fs::read(&path).unwrap();
        let make_plain = |day: u64| {
            let p = dir.join(format!("proj.jsonl.until-{}", day * DAY_MS));
            std::fs::write(&p, &seed_bytes).unwrap();
            p
        };
        let packed_at = |day: u64| dir.join(format!("proj.jsonl.until-{}.zst", day * DAY_MS));

        // Create plain closed logs spanning days 10, 40, 69, 70, 95 (with now = day 100, keep_days = 30 -> cutoff = day 70).
        for day in [10, 40, 69, 70, 95] {
            make_plain(day);
        }
        // Pack first at day 95 with default 30 days? First pack all at day 95 with 100 days so all 5 exist as .zst,
        // then test active reader + pruning cleanly at day 100 with 30 days.
        pack_closed(&path, 100, 95 * DAY_MS).unwrap();
        for day in [10, 40, 69, 70, 95] {
            assert!(packed_at(day).is_file(), "day {day} pack must exist after initial packing");
        }

        // Hold an active reader on expired day 40 pack via text() (shared flock).
        let reader_40 = text(&packed_at(40)).unwrap();
        // A fork on another thread holds a second descriptor of a reader's open file until its child runs its program, and
        // so for a moment past the reader's end. Here it holds it to the end of the test.
        let forked = fleetd_infra::fs::open_shared_locked(&packed_at(40)).unwrap();
        let _in_the_child = forked.try_clone().unwrap();

        // Prune at day 100 with default 30 days (cutoff = day 70):
        // - day 10, day 69 (< 70, not newest, no reader) -> DELETED
        // - day 40 (< 70, not newest, BUT held by active reader) -> KEPT
        // - day 70, day 95 (>= 70) -> KEPT
        pack_closed(&path, DEFAULT_LOG_KEEP_DAYS, 100 * DAY_MS).unwrap();
        assert!(!packed_at(10).exists(), "expired day 10 pack without reader must be deleted");
        assert!(!packed_at(69).exists(), "expired day 69 pack without reader must be deleted");
        assert!(packed_at(40).is_file(), "expired day 40 pack held by active reader must stay");
        assert!(packed_at(70).is_file(), "day 70 pack on cutoff boundary must stay");
        assert!(packed_at(95).is_file(), "day 95 pack within 30 days must stay");

        // Once the reader drops its handle, the next prune pass deletes day 40.
        drop((reader_40, forked));
        pack_closed(&path, DEFAULT_LOG_KEEP_DAYS, 100 * DAY_MS).unwrap();
        assert!(!packed_at(40).exists(), "day 40 pack must be deleted once its reader finishes");
        assert!(packed_at(70).is_file() && packed_at(95).is_file());

        // Custom keep_days = 7 at day 100 (cutoff = day 93): day 70 goes, day 95 stays.
        pack_closed(&path, 7, 100 * DAY_MS).unwrap();
        assert!(!packed_at(70).exists(), "day 70 pack must go under keep_days=7");
        assert!(packed_at(95).is_file(), "day 95 pack must stay under keep_days=7");

        // Even when ALL packs are older than keep_days (now = day 200, keep_days = 30, or keep_days = 0),
        // the newest pack (day 95) MUST stay so answered::closed_ms still knows when the log was last folded.
        pack_closed(&path, DEFAULT_LOG_KEEP_DAYS, 200 * DAY_MS).unwrap();
        assert!(packed_at(95).is_file(), "newest closed pack must stay even past keep_days for answered::closed_ms");
        pack_closed(&path, 0, 200 * DAY_MS).unwrap();
        assert!(packed_at(95).is_file(), "newest closed pack must stay even with keep_days=0");
        // End-to-end check with answered::on: a commit listed before the day-95 fold stays excluded (not false-green).
        let old_p = test_place(901, 1);
        let old_t = test_id("thinned_check");
        {
            let log_check = Rows::open(&path).unwrap();
            log_check
                .append_all(
                    10 * DAY_MS,
                    vec![
                        Event::Listed { place: old_p.clone(), reads: vec![(old_t.clone(), Some("d".into()))], guards: vec![], gone: vec![] },
                        test_proof(&old_t, &old_p, Answer::Passed, "d", "box", "j", 10 * DAY_MS),
                    ],
                )
                .unwrap();
        }
        assert!(
            crate::answered::on(&path, &[old_p.commit.to_string()], 200 * DAY_MS).unwrap().is_empty(),
            "newest pack must keep answered::on from trusting commits listed before the last fold"
        );

        // Verify Project row JSON defaults log_keep_days to 30 and honors custom N.
        let base_row = serde_json::json!({
            "url": "/tmp/p", "trunk": "main", "secrets": [], "types": [], "test": [],
            "parts": [], "door_core_ms": 1, "chosen_core_ms": 1
        });
        let p_default = crate::project::named("p", &[format!("p={base_row}")]).unwrap();
        assert_eq!(p_default.log_keep_days, 30);
        let mut custom_row = base_row.clone();
        custom_row["log_keep_days"] = serde_json::json!(14);
        let p_custom = crate::project::named("p", &[format!("p={custom_row}")]).unwrap();
        assert_eq!(p_custom.log_keep_days, 14);

        // Verify Rows::open_keeping triggers background pruning with custom N.
        make_plain(80);
        pack_closed(&path, 100, 100 * DAY_MS).unwrap();
        assert!(packed_at(80).is_file() && packed_at(95).is_file());
        let reopened = Rows::open_keeping(&path, 7).unwrap();
        crate::testwait::until("open_keeping prunes expired pack day 80", || !packed_at(80).exists());
        assert!(packed_at(95).is_file(), "newest day 95 pack must stay after open_keeping(7)");
        drop(reopened);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a caller that does not know the project's log_keep_days deleted its packs by the default number.
    #[test]
    fn a_log_opened_without_the_projects_keep_days_deletes_no_pack() {
        struct At(u64);
        impl crate::seams::Time for At {
            fn now_ms(&self) -> u64 {
                self.0
            }
        }
        let home = temp_log_dir("land-pack-unknown-keep");
        let path = crate::desk::log_of(&home, "p");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let beat = Event::Beat { tally: None, part: "x".into(), round: 1, did: "y".into(), ended: None };
        Rows::open(&path).unwrap().append(100 * DAY_MS, beat).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let old = dir.join(format!("{name}.until-{}.zst", 60 * DAY_MS));
        std::fs::write(&old, b"a pack 40 days old").unwrap();
        let plain = dir.join(format!("{name}.until-{}", 99 * DAY_MS));
        std::fs::copy(&path, &plain).unwrap();
        let row = serde_json::json!({
            "url": "/tmp/p", "trunk": "main", "secrets": [], "types": [], "test": [],
            "parts": [], "door_core_ms": 1, "chosen_core_ms": 1, "log_keep_days": 90
        });
        let project = crate::project::named("p", &[format!("p={row}")]).unwrap();
        // The first open of this desk is the read's, which is given no number. What the read answers is not this test's.
        let desk = crate::desk::Desk::new(&home);
        let _ = desk.read(&project, &"1".repeat(40), "bob", &|_| None, &At(100 * DAY_MS), (None, None));
        crate::testwait::until("the closed log is packed", || !plain.exists());
        // Packing and pruning hold one lock, so this returns after that pass has ended.
        pack_closed(&home.join("none"), 90, 0).unwrap();
        assert!(old.is_file(), "a pack 40 days old of a project that keeps 90 days was deleted");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phase1_readers_decode_digest_table_listed_and_passed_batch() {
        let dir = temp_log_dir("land-digest-rle-read");
        let path = dir.join("log.jsonl");
        let p1 = test_place(701, 1);
        let p2 = test_place(702, 2);
        let t0 = test_id("alpha");
        let t1 = test_id("beta");
        let t2 = test_id("gamma");
        let d_old = "a".repeat(64);
        let d_new = "b".repeat(64);
        let d_other = "c".repeat(64);

        let line1 = serde_json::json!({
            "seq": 1, "at_ms": 100,
            "event": { "listed": {
                "place": p1,
                "reads": [[t0, d_old], [t1, d_old], [t2, d_old]]
            }}
        });
        let line2 = serde_json::json!({
            "seq": 2, "at_ms": 200,
            "event": { "listed": {
                "place": p2,
                "reads": [],
                "digests": [d_new, d_other],
                "read_runs": [[[0, 2], 0], [2, 1]]
            }}
        });
        let line3 = serde_json::json!({
            "seq": 3, "at_ms": 300,
            "event": { "passed_batch": {
                "place": p2,
                "runner": "box",
                "job": "j1",
                "started_ms": 250,
                "ended_ms": 300,
                "core_ms": 10,
                "tests": [[0, 3]],
                "digests": [d_other, d_new],
                "input_runs": [[[0, 2], 0], [2, null]]
            }}
        });
        std::fs::write(&path, format!("{line1}\n{line2}\n{line3}\n")).unwrap();

        let got = read(&path).expect("Phase 1 reader must decode digest-table read_runs and input_runs");
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[1].event,
            Event::Listed {
                place: p2.clone(),
                reads: vec![(t0.clone(), Some(d_new.clone().into())), (t1.clone(), Some(d_new.clone().into())), (t2.clone(), Some(d_other.clone().into()))],
                guards: vec![],
                gone: vec![],
            }
        );
        assert_eq!(
            got[2].event,
            Event::PassedBatch(PassedBatch {
                place: p2,
                runner: "box".into(),
                job: "j1".into(),
                started_ms: 250,
                ended_ms: 300,
                core_ms: 10,
                tests: vec![
                    PassedTest { test: t0, inputs: Some(d_other.clone().into()), core_ms: None },
                    PassedTest { test: t1, inputs: Some(d_other.into()), core_ms: None },
                    PassedTest { test: t2, inputs: None, core_ms: None },
                ],
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: default writes emit digest-table + RLE read_runs/input_runs cutting Listed + PassedBatch >10x while the opt-out keeps program-25 form, and both read back identically through every reader and across a fold
    #[test]
    fn compact_digests_on_by_default_and_opt_out_keeps_program_25_form_with_exact_parity() {
        let dir = temp_log_dir("land-digest-rle-roundtrip");
        let p25_path = dir.join("p25.jsonl");
        let diet_path = dir.join("diet.jsonl");
        let n_tests = 2_000usize;
        let tests: Vec<TestId> = (0..n_tests).map(|i| test_id(&format!("t{i:04}"))).collect();
        let d1 = [
            "1".repeat(64),
            "2".repeat(64),
            "3".repeat(64),
            "4".repeat(64),
        ];
        let d2 = [
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64),
            "d".repeat(64),
        ];
        let p1 = test_place(801, 1);
        let p2 = test_place(802, 2);
        let p3 = test_place(803, 3);
        let extra = test_id("brand_new_test");

        let reads1: Vec<(TestId, Option<Digest>)> = tests.iter().enumerate().map(|(i, t)| (t.clone(), Some(d1[i / 500].clone().into()))).collect();
        // Round 2: all 2,000 cataloged tests get new crate digests, plus a None digest, plus a brand-new test at the end.
        let mut reads2: Vec<(TestId, Option<Digest>)> = tests
            .iter()
            .enumerate()
            .map(|(i, t)| (t.clone(), if i == 777 { None } else { Some(d2[i / 500].clone().into()) }))
            .collect();
        reads2.push((extra.clone(), Some(d2[0].clone().into())));

        // PassedBatch written BEFORE round 2's Event::Listed (matching round_parts), so every test's digest differs from catalog!
        let batch_before_listed = Event::PassedBatch(PassedBatch {
            place: p2.clone(),
            runner: "box".into(),
            job: "job_round_parts".into(),
            started_ms: 150,
            ended_ms: 190,
            core_ms: 42,
            tests: tests
                .iter()
                .enumerate()
                .map(|(i, t)| PassedTest {
                    test: t.clone(),
                    inputs: if i == 1234 { None } else { Some(d2[i / 500].clone().into()) },
                    core_ms: (i == 5).then_some(99),
                })
                .collect(),
        });
        let empty_listed = Event::Listed { place: p3.clone(), reads: vec![], guards: vec![], gone: vec![] };
        let line_listed = Event::Line(Line::Listed {
            commit: p2.commit.clone(),
            reads: tests.iter().take(400).map(|t| (t.clone(), Some(d2[0].clone().into()))).collect(),
            guards: vec![tests[0].clone()],
            gone: vec![],
        });

        let events = vec![
            Event::Listed { place: p1.clone(), reads: reads1, guards: vec![(tests[0].clone(), true)], gone: vec![] },
            batch_before_listed,
            Event::Listed { place: p2.clone(), reads: reads2, guards: vec![], gone: vec![tests[1999].clone()] },
            empty_listed,
            line_listed,
        ];

        Rows::open(&diet_path).unwrap().append_all(100, events.clone()).unwrap();
        Rows::open(&p25_path).unwrap().with_compact_digests(false).append_all(100, events).unwrap();

        let p25_text = std::fs::read_to_string(&p25_path).unwrap();
        let diet_text = std::fs::read_to_string(&diet_path).unwrap();

        // The default writer emits read_runs + input_runs and shrinks the log >10x (round 2 Listed + PassedBatch >50x).
        assert!(diet_text.contains("\"read_runs\":"), "default writer must emit read_runs");
        assert!(diet_text.contains("\"input_runs\":"), "default writer must emit input_runs");
        let p25_r2_bytes = p25_text.lines().nth(1).unwrap().len() + p25_text.lines().nth(2).unwrap().len();
        let diet_r2_bytes = diet_text.lines().nth(1).unwrap().len() + diet_text.lines().nth(2).unwrap().len();
        assert!(
            diet_r2_bytes * 20 < p25_r2_bytes,
            "expected >20x reduction on round 2 Listed+PassedBatch: p25={p25_r2_bytes} B, diet={diet_r2_bytes} B"
        );

        // The opt-out stays 100% program-25-compatible: no new wire keys and `"reads":[` always present.
        assert!(!p25_text.contains("\"read_runs\":"), "opt-out writer must not emit read_runs");
        assert!(!p25_text.contains("\"input_runs\":"), "opt-out writer must not emit input_runs");
        assert!(!p25_text.contains("\"digests\":"), "opt-out writer must not emit digests");
        let empty_listed_line = p25_text.lines().nth(3).unwrap();
        assert!(empty_listed_line.contains("\"reads\":[]"), "empty Listed must keep reads:[] for program 25");

        // Exact roundtrip parity across read(), look(), Tail, and Rows::open().
        let expected = read(&p25_path).unwrap();
        assert_eq!(read(&diet_path).unwrap(), expected);
        assert_eq!(look(&diet_path).unwrap().0, expected);
        assert_eq!(Rows::open(&diet_path).unwrap().after(0, usize::MAX).unwrap(), expected);
        let mut tail = Tail::default();
        assert_eq!(tail.rows(&diet_path).unwrap().1, expected);

        // Mixed log + fold: start with a program-25 file, reopen under the default-on writer, trigger fold, verify shrink + parity.
        {
            let mixed = Rows::open(&p25_path).unwrap();
            {
                let mut h = mixed.lock();
                h.short = 1_000;
                h.fold_at = 1_000;
            }
            mixed.append(100 + 2 * crate::fold::YOUNG_MS, Event::Beat { tally: None, part: "b".into(), round: 1, did: "folded".into(), ended: None }).unwrap();
        }
        let folded_bytes = std::fs::metadata(&p25_path).unwrap().len() as usize;
        assert!(folded_bytes * 2 <= p25_text.len(), "folding a Phase 1 log under compact_digests must shrink it by >=2x: before={} after={folded_bytes}", p25_text.len());
        let after_fold = read(&p25_path).unwrap();
        assert_eq!(after_fold.iter().filter(|e| matches!(e.event, Event::Listed { .. })).count(), 3);
        assert_eq!(Rows::open(&p25_path).unwrap().after(0, usize::MAX).unwrap(), after_fold);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_digests_fail_closed_on_malformed_wire() {
        let p1 = test_place(850, 1);
        let t0 = test_id("x0");
        let t1 = test_id("x1");
        let mut cat = Catalog::default();
        cat.observe_listed(&[(t0.clone(), Some("d0".into())), (t1.clone(), Some("d1".into()))], &[]);

        let bad_cases = [
            // Listed with both reads and read_runs
            serde_json::json!({"seq":1,"at_ms":1,"event":{"listed":{"place":p1,"reads":[[0,"d0"]],"digests":["d0"],"read_runs":[[0,0]]}}}),
            // Listed with digests but empty read_runs
            serde_json::json!({"seq":1,"at_ms":1,"event":{"listed":{"place":p1,"reads":[],"digests":["d0"]}}}),
            // Listed with out-of-bounds digest index
            serde_json::json!({"seq":1,"at_ms":1,"event":{"listed":{"place":p1,"reads":[],"digests":["d0"],"read_runs":[[0,1]]}}}),
            // Listed with out-of-bounds catalog range
            serde_json::json!({"seq":1,"at_ms":1,"event":{"listed":{"place":p1,"reads":[],"digests":["d0"],"read_runs":[[[0,5],0]]}}}),
            // PassedBatch with both inputs and input_runs
            serde_json::json!({"seq":1,"at_ms":1,"event":{"passed_batch":{"place":p1,"runner":"b","job":"j","started_ms":1,"ended_ms":2,"tests":[0],"inputs":[[0,"d0"]],"digests":["d0"],"input_runs":[[0,0]]}}}),
            // PassedBatch with digests but empty input_runs
            serde_json::json!({"seq":1,"at_ms":1,"event":{"passed_batch":{"place":p1,"runner":"b","job":"j","started_ms":1,"ended_ms":2,"tests":[0],"digests":["d0"]}}}),
            // PassedBatch with out-of-bounds digest index
            serde_json::json!({"seq":1,"at_ms":1,"event":{"passed_batch":{"place":p1,"runner":"b","job":"j","started_ms":1,"ended_ms":2,"tests":[0],"digests":["d0"],"input_runs":[[0,2]]}}}),
            // PassedBatch with out-of-bounds position range
            serde_json::json!({"seq":1,"at_ms":1,"event":{"passed_batch":{"place":p1,"runner":"b","job":"j","started_ms":1,"ended_ms":2,"tests":[0],"digests":["d0"],"input_runs":[[[0,3],0]]}}}),
        ];
        for (i, case) in bad_cases.iter().enumerate() {
            let line = serde_json::to_vec(case).unwrap();
            let res = whole(&line, &cat, &mut stops);
            assert!(res.is_err(), "malformed case {i} must fail closed, got {res:?}");
        }
        // Empty-catalog PassedBatch with malformed input_runs must also fail closed (not fall through to Entry).
        let empty_cat = Catalog::default();
        let bad_empty_cat = serde_json::to_vec(&serde_json::json!({
            "seq":1,"at_ms":1,"event":{"passed_batch":{"place":p1,"runner":"b","job":"j","started_ms":1,"ended_ms":2,"tests":[],"digests":["d0"],"input_runs":[[0,0]]}}
        }))
        .unwrap();
        assert!(whole(&bad_empty_cat, &empty_cat, &mut stops).is_err(), "empty-catalog malformed input_runs must fail closed");
    }
}
