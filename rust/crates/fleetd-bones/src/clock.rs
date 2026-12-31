//! The one clock (docs/duty5-bones.md section 2). A job runs only when an input it declared changed or a deadline it holds
//! came due; with nothing due and nothing moving the clock thread sleeps in one poll(2) with no timeout, so it makes no
//! wakeup at all. Inputs are subscribed once each (inotify through their directory, a pidfd, a PSI trigger, the front's
//! own events). A directory that does not exist yet, or went away, is waited for through its nearest existing ancestor:
//! its creation arms the real watch, with no restart and no polling. A file input whose stat key did not move triggers
//! nothing; a ledger input hands its job only the bytes appended since its last run; a job whose result did not change dirties nothing downstream; every run records the
//! input or deadline that caused it, and its CPU, wall time and bytes read.

use crate::settings::Settings;
use fleetd_infra::proc;
use fleetd_infra::tail::{stat_key, Delta, StatKey, Tail};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::wait::{Signal, Waiter, Waker};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Wall-clock UTC timestamp via `fleetd_infra::time::UtcTimestamp`.
pub fn now_utc() -> UtcTimestamp {
    UtcTimestamp::now().unwrap_or_else(|| {
        UtcTimestamp::from_unix_parts(0, 0).expect("unix epoch is in UtcTimestamp range")
    })
}

/// Convert a `UtcTimestamp` to `SystemTime` for existing kernel/q fields without calling `SystemTime::now` directly.
pub fn utc_to_system_time(ts: UtcTimestamp) -> SystemTime {
    let (secs, nanos) = ts.unix_parts();
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::new(secs.unsigned_abs(), 0))
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nanos))))
            .unwrap_or(UNIX_EPOCH)
    }
}

pub(crate) fn now_system_time() -> SystemTime {
    utc_to_system_time(now_utc())
}

/// Upper bound for relative durations converted from `f64` or added to `Instant`/`SystemTime` (1 year).
pub(crate) const MAX_DURATION_S: f64 = fleetd_infra::time::MAX_DURATION_S;
const MAX_ARM: Duration = Duration::from_secs(86_400 * 365);

pub(crate) fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

pub(crate) fn safe_system_time(epoch_s: f64) -> SystemTime {
    fleetd_infra::time::safe_system_time(epoch_s)
}

pub(crate) fn add_instant(base: Instant, dur: Duration) -> Instant {
    base.checked_add(dur)
        .or_else(|| base.checked_add(MAX_ARM))
        .unwrap_or(base)
}

pub(crate) fn add_system_time(base: SystemTime, dur: Duration) -> SystemTime {
    base.checked_add(dur)
        .or_else(|| base.checked_add(MAX_ARM))
        .unwrap_or(base)
}

/// What a job declares it reads (rule 1). Nothing else wakes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// A file, seen through its directory: created, written, replaced or removed. A change that leaves its stat key
    /// as it was (a second event for one write) is no change.
    File(PathBuf),
    /// Any entry of a directory.
    Dir(PathBuf),
    /// An append-only record: the job is handed the whole lines appended since its last run (`Ctx::deltas`).
    Ledger(PathBuf),
    /// An append-only record tailed from its current end at mount: pre-existing bytes written before mount are
    /// skipped, and the job receives only lines appended later (resetting to 0 on rotation or truncation).
    LedgerFromEnd(PathBuf),
    /// A process's exit.
    Process(u32),
    /// Tasks stalled on a resource (cpu, memory, io) for `stall` within a `window` (a PSI trigger).
    Pressure {
        resource: String,
        stall: Duration,
        window: Duration,
    },
    /// An event the server posts itself (a task write, a chat post, a land): `Bones::post`.
    Event(String),
    /// Another job's result, when it changed.
    Job(String),
}

impl Input {
    /// The id a run's trigger and `fleet q sources` name the input by.
    pub fn id(&self) -> String {
        match self {
            Input::File(p) => format!("file:{}", p.display()),
            Input::Dir(p) => format!("dir:{}", p.display()),
            Input::Ledger(p) | Input::LedgerFromEnd(p) => format!("ledger:{}", p.display()),
            Input::Process(pid) => format!("process:{pid}"),
            Input::Pressure { resource, .. } => format!("pressure:{resource}"),
            Input::Event(kind) => format!("event:{kind}"),
            Input::Job(name) => format!("job:{name}"),
        }
    }
}

/// What a run answers. Only `Changed` dirties the jobs that read this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Changed,
    Unchanged,
    /// The body is not built: the duty that owns it.
    NotImplemented(Option<u8>),
    /// The owner dropped the job (`Registration::dropped`): its divergence and his words. Nothing ran.
    Dropped(String),
    /// A mapped job whose divergence names the service that already does its work.
    ServedElsewhere(String),
    /// A release-gated body this front deliberately does not mount (a test front, `Bones::note_test_front_gated`): the gate names the front, not a duty debt.
    NotMounted(String),
    Failed(String),
}

impl Outcome {
    pub fn text(&self) -> String {
        match self {
            Outcome::Changed => "changed".into(),
            Outcome::Unchanged => "unchanged".into(),
            Outcome::NotImplemented(Some(d)) => {
                format!("not_implemented: duty {d} has not built this body")
            }
            Outcome::NotImplemented(None) => {
                "not_implemented: no duty owns this body yet".into()
            }
            Outcome::Dropped(why) => format!("dropped: {why}"),
            Outcome::ServedElsewhere(by) => format!("served by {by}: no job of its own"),
            Outcome::NotMounted(why) if why.is_empty() => "not mounted in a test front".into(),
            Outcome::NotMounted(why) => format!("not mounted in a test front: {why}"),
            Outcome::Failed(why) => format!("failed: {why}"),
        }
    }
}

/// One event in the kernel's ring (`fleet q events`).
#[derive(Clone, Debug)]
pub struct Event {
    pub seq: u64,
    pub at: SystemTime,
    pub etype: String,
    pub key: String,
    pub data: Value,
    pub source: String,
}

thread_local! {
    static PASS_READS: std::cell::RefCell<Option<Vec<(String, u64)>>> = const { std::cell::RefCell::new(None) };
}

/// Whether a body run installed [`PASS_READS`] on this thread: `note_spent` measures only then, so a reader
/// called off a pass pays nothing for the attribution it could not keep.
fn pass_reads_armed() -> bool {
    PASS_READS.with(|slot| slot.borrow().is_some())
}

pub fn note_read(name: &str, bytes: u64) {
    PASS_READS.with(|slot| {
        if let Some(notes) = slot.borrow_mut().as_mut() {
            notes.push((name.to_owned(), bytes));
        }
    });
}

/// Run `work` and [`note_read`] the bytes it read on this thread under `name`, when it read any and a pass
/// is running — the `Spent::of` + `note_read` pair every instrumented reader spells out, in one call. With
/// no pass armed it runs `work` unmeasured, exactly as before.
pub fn note_spent<T>(name: &str, work: impl FnOnce() -> T) -> T {
    if !pass_reads_armed() {
        return work();
    }
    let (out, spent) = Spent::of(work);
    if let Some(bytes) = spent.read {
        note_read(name, bytes);
    }
    out
}

/// Arms [`PASS_READS`] for one body run and drains it through [`PassReadArm::take`]; on drop the previous
/// arm (a nested run on this thread) is restored, so a note always lands on the pass running when it was made.
struct PassReadArm {
    prev: Option<Vec<(String, u64)>>,
}

impl PassReadArm {
    fn enter() -> Self {
        let prev = PASS_READS.with(|slot| slot.borrow_mut().replace(Vec::new()));
        Self { prev }
    }

    /// The notes the run made, leaving the slot disarmed for the restore.
    fn take(&mut self) -> Vec<(String, u64)> {
        PASS_READS.with(|slot| slot.borrow_mut().take().unwrap_or_default())
    }
}

impl Drop for PassReadArm {
    fn drop(&mut self) {
        if self.prev.is_some() {
            PASS_READS.with(|slot| *slot.borrow_mut() = self.prev.take());
        }
    }
}

/// How a job asked to be armed after its run ends: a relative delay (`wake_in`) or the next whole wall-clock
/// multiple (`wake_on`), resolved post-run so the body's own runtime never phase-shifts the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    In(Duration),
    On(Duration),
}

/// Minimum fraction of a `wake_on` period kept between run end and the next boundary (half a period).
const WAKE_ON_MIN_SHARE: f64 = 0.5;

impl Wake {
    fn resolve(self, now: SystemTime) -> (Duration, Option<Duration>) {
        match self {
            Self::In(after) => (after, (after > Duration::ZERO).then_some(after)),
            Self::On(every) => {
                let step = every.as_secs_f64();
                if !step.is_finite() || step <= 0.0 {
                    return (Duration::ZERO, None);
                }
                let now_s = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
                let left = step - now_s.rem_euclid(step);
                let after = fleetd_infra::time::safe_duration_secs(if left < step * WAKE_ON_MIN_SHARE { left + step } else { left });
                let period = after.max(every);
                (after, (period > Duration::ZERO).then_some(period))
            }
        }
    }
}

/// What one run is handed and may answer besides its outcome.
pub struct Ctx {
    /// The input id, `deadline`, `start`, `asked` or `more` that caused this run.
    pub trigger: String,
    pub now: SystemTime,
    /// Each ledger input's appended whole lines since the last run (only inputs that gained bytes or restarted).
    pub deltas: Vec<(PathBuf, Delta)>,
    /// The events of each `Input::Event` kind it declared, posted or emitted since its last run, in their order.
    heard: Vec<Event>,
    wake: Option<Wake>,
    retire: bool,
    events: Vec<(String, String, Value, Option<SystemTime>)>,
    more: Option<String>,
    revalidate: bool,
    worker: Option<Spent>,
    reads: Vec<(String, u64)>,
    /// The body's own named sub-steps' CPU, wall and read cost this run (`time_part` / `note_part`), kept on
    /// `PassRecord::parts` for `fleet q clock --passes` and `framecard`'s `bones clock job` PARTS line.
    parts: Vec<PartSpent>,
    cases_seen: u64,
    cases_acted: u64,
    case_window: Option<CaseWindow>,
    pub job_budget_until: Option<Instant>,
    live: crate::settings::Live,
}

impl Ctx {
    /// The settings as the file stands at this run.
    pub fn settings(&self) -> Arc<Settings> {
        self.live.now()
    }

    pub fn revalidate(&mut self) {
        self.revalidate = true;
    }

    /// Hold a deadline: run again `after` from now (the trigger reads `deadline`), unless an input comes first.
    pub fn wake_in(&mut self, after: Duration) {
        self.wake = Some(Wake::In(after));
    }

    /// Run again at the next whole `every` of the wall clock, no nearer than half of one, resolved after this run
    /// finishes so the body's own runtime never phase-shifts the deadline. Ticks of one period then come due
    /// together, so the one walk of the process table a pass holds (30 s census TTL) answers them all.
    pub fn wake_on(&mut self, every: Duration) {
        self.wake = Some(Wake::On(every));
    }

    /// This job has nothing left to watch: its inputs and deadline are dropped after this run.
    pub fn retire(&mut self) {
        self.retire = true;
    }

    pub fn events(&self) -> &[Event] {
        &self.heard
    }

    /// What a pass this body ran on a thread of its own spent: booked as the job's `JobBook::worker`, beside its cost and
    /// never in it, since the clock did not wait on it.
    pub fn worker_spent(&mut self, spent: Spent) {
        self.worker = Some(spent);
    }

    pub fn note_read(&mut self, name: &str, bytes: u64) {
        self.reads.push((name.to_owned(), bytes));
    }

    /// Record one named sub-step's CPU, wall and read cost on this pass (`PassRecord::parts`).
    pub fn note_part(&mut self, name: &str, spent: &Spent) {
        self.parts.push(PartSpent {
            name: name.to_owned(),
            cpu_ms: spent.cpu.as_secs_f64() * 1000.0,
            wall_ms: spent.wall.as_secs_f64() * 1000.0,
            read_bytes: spent.read,
        });
    }

    /// Measure one named sub-step on this thread via `Spent::of` and record it on this pass.
    pub fn time_part<T>(&mut self, name: &str, work: impl FnOnce() -> T) -> T {
        let (out, spent) = Spent::of(work);
        self.note_part(name, &spent);
        out
    }

    /// The named sub-step timings recorded so far in this run.
    pub fn parts(&self) -> &[PartSpent] {
        &self.parts
    }

    /// An event into the ring, handed to every other job that declared its kind (`Input::Event`), which then runs.
    pub fn emit(&mut self, etype: &str, key: &str, data: Value) {
        self.events.push((etype.into(), key.into(), data, None));
    }

    pub fn emit_at(&mut self, etype: &str, key: &str, data: Value, at: SystemTime) {
        self.events.push((etype.into(), key.into(), data, Some(at)));
    }

    pub fn more(&mut self, why: impl Into<String>) {
        self.more = Some(why.into());
    }

    /// Whether this run is already owed another (a ledger read cut at its bound, or the body's own `more`): a body that
    /// must not act on part of a record waits for the run that reads the rest.
    pub fn more_due(&self) -> bool {
        self.more.is_some()
    }

    pub fn cases(&mut self, seen: u64, acted: u64) {
        self.cases_seen = self.cases_seen.saturating_add(seen);
        self.cases_acted = self.cases_acted.saturating_add(acted);
    }

    pub fn cases_window(&mut self, window: CaseWindow) {
        self.case_window = Some(window);
    }

    #[cfg(test)]
    pub(crate) fn for_test(now: SystemTime) -> Ctx {
        Ctx {
            trigger: "test".into(),
            now,
            deltas: Vec::new(),
            heard: Vec::new(),
            wake: None,
            retire: false,
            events: Vec::new(),
            more: None,
            revalidate: false,
            worker: None,
            reads: Vec::new(),
            parts: Vec::new(),
            cases_seen: 0,
            cases_acted: 0,
            case_window: None,
            job_budget_until: None,
            live: crate::settings::Live::new(Path::new("/nonexistent"), &Settings::defaults()),
        }
    }
}

/// A job's body. Runs on the clock thread, never under a lock a reader takes.
pub trait Body: Send {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome;

    /// Cheap pre-run filter for `file:` triggers: a body whose watched JSONL ledger (e.g. `follow.jsonl`) grew with
    /// unrelated rows may inspect only the appended bytes and answer `false` so the clock skips the run entirely
    /// (zero `runs`, zero `cost.calls`, zero full scan). Only called for `file:` triggers when no events are queued;
    /// `start`, `deadline`, `asked`, `dir:`, `job:`, `event:`, `ledger:`, and look-clock jobs always run.
    fn wants(&mut self, _trigger: &str) -> bool {
        true
    }

    /// A projection answers `fleet q <name> [ARGS]` here; None is not a projection.
    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        None
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        self.query(args).map(Ok)
    }

    fn answer_at(&self, args: &[String], _cwd: Option<&str>) -> Option<Result<Vec<String>, String>> {
        self.answer(args)
    }
}

/// A body and what it declares, handed to `Bones::mount`.
pub struct Mount {
    pub inputs: Vec<Input>,
    /// A first deadline, from the mount.
    pub due_in: Option<Duration>,
    /// Run once at mount, before any change (a fold of a record that is already on disk).
    pub at_start: bool,
    pub doc: String,
    pub body: Box<dyn Body>,
}

/// One named sub-step's measured CPU, wall time, and bytes read within a single clock pass.
#[derive(Clone, Debug, PartialEq)]
pub struct PartSpent {
    pub name: String,
    pub cpu_ms: f64,
    pub wall_ms: f64,
    pub read_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReleaseLine {
    pub job: String,
    pub release: String,
    pub first_ms: f64,
    pub mean_ms: f64,
    pub at: f64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ReleaseWindow {
    calls: u64,
    first_ms: f64,
    sum_2_11_ms: f64,
    written: bool,
}

pub fn releases_file(root: &Path) -> PathBuf {
    root.join(".state").join("clock-releases.jsonl")
}

pub const RELEASE_LINES_KEEP: usize = 12;

/// Read the call-window ledger: the last `keep` lines of `job`, oldest first.
pub fn read_release_lines(root: &Path, job: &str, keep: usize) -> Vec<ReleaseLine> {
    let Ok(bytes) = fleetd_infra::fs::read_no_follow(&releases_file(root), u64::MAX, false) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes.0) else {
        return Vec::new();
    };
    let mut all: Vec<ReleaseLine> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<ReleaseLine>(line) else {
            return Vec::new();
        };
        all.push(parsed);
    }
    let matching: Vec<ReleaseLine> = all.into_iter().filter(|l| l.job == job).collect();
    let start = matching.len().saturating_sub(keep);
    matching[start..].to_vec()
}

pub fn keep_release_line(root: &Path, line: &ReleaseLine, keep: usize) {
    let path = releases_file(root);
    let mut all = read_release_lines_all(&path);
    all.retain(|l| !(l.job == line.job && l.release == line.release));
    all.push(line.clone());
    // Keep the last `keep` lines per job; every other job's lines stay as they are.
    let mut kept: Vec<ReleaseLine> = Vec::with_capacity(all.len());
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for l in all.iter().rev() {
        let n = counts.entry(l.job.as_str()).or_insert(0);
        if *n < keep {
            *n += 1;
            kept.push(l.clone());
        }
    }
    kept.reverse();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut out = String::new();
    for l in &kept {
        if let Ok(json) = serde_json::to_string(l) {
            out.push_str(&json);
            out.push('\n');
        }
    }
    let _ = fleetd_infra::fs::replace_atomic(&path, out.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

fn read_release_lines_all(path: &Path) -> Vec<ReleaseLine> {
    let Ok(bytes) = fleetd_infra::fs::read_no_follow(path, u64::MAX, false) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes.0) else {
        return Vec::new();
    };
    let mut all: Vec<ReleaseLine> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<ReleaseLine>(line) else {
            return Vec::new();
        };
        all.push(parsed);
    }
    all
}

pub(crate) fn note_call(shared: &Shared, job: &str, wall: Duration) {
    let mut windows = hold(&shared.release_windows);
    let entry = windows.entry((job.to_string(), shared.release.clone())).or_default();
    if entry.written {
        return;
    }
    entry.calls += 1;
    let ms = wall.as_secs_f64() * 1000.0;
    if entry.calls == 1 {
        entry.first_ms = ms;
    } else if entry.calls <= 11 {
        entry.sum_2_11_ms += ms;
    }
    if entry.calls != 11 {
        return;
    }
    entry.written = true;
    let line = ReleaseLine {
        job: job.to_string(),
        release: shared.release.clone(),
        first_ms: entry.first_ms,
        mean_ms: entry.sum_2_11_ms / 10.0,
        at: now_system_time().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64(),
    };
    drop(windows);
    keep_release_line(&shared.live.root(), &line, RELEASE_LINES_KEEP);
}

#[derive(Clone, Debug)]
pub struct PassRecord {
    pub name: String,
    pub read_bytes: Option<u64>,
    pub millis: f64,
    /// (piece name, bytes it read on the pass's thread), in the order the body noted them.
    pub reads: Vec<(String, u64)>,
    /// Named sub-step timings recorded via `Ctx::time_part` / `Ctx::note_part`.
    pub parts: Vec<PartSpent>,
}

#[derive(Clone, Debug, Default)]
pub struct Cost {
    pub cpu: Duration,
    /// The first call's CPU since this process started: the call that fills every in-memory cache a restart emptied.
    pub first: Duration,
    pub max: Duration,
    pub last: Duration,
    pub wall: Duration,
    /// Slowest single run's wall time (used for automatic slow-pass offload past `clock.offload_slow_s`).
    pub max_wall: Duration,
    pub calls: u64,
    pub read: Option<u64>,
}

impl Cost {
    fn book(&mut self, spent: &Spent) {
        self.cpu += spent.cpu;
        self.last = spent.cpu;
        self.max = self.max.max(spent.cpu);
        self.wall += spent.wall;
        self.max_wall = self.max_wall.max(spent.wall);
        self.calls += 1;
        if self.calls == 1 {
            self.first = spent.cpu;
        }
        self.read = match (self.read, spent.read) {
            (Some(a), Some(b)) => Some(a + b),
            (None, Some(b)) if self.calls == 1 => Some(b),
            _ => None,
        };
    }
}

/// What one piece of work spent on the thread that ran it.
#[derive(Clone, Debug, Default)]
pub struct Spent {
    pub cpu: Duration,
    pub wall: Duration,
    /// None while procfs cannot say.
    pub read: Option<u64>,
}

impl Spent {
    /// Run `work` on this thread and say what it spent.
    pub fn of<T>(work: impl FnOnce() -> T) -> (T, Spent) {
        let (cpu0, read0, wall0) = (proc::thread_cpu(), proc::thread_read_bytes(), Instant::now());
        let out = work();
        let cpu = match (cpu0, proc::thread_cpu()) {
            (Some(a), Some(b)) => b.saturating_sub(a),
            _ => Duration::ZERO,
        };
        let read = match (read0, proc::thread_read_bytes()) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        };
        (out, Spent { cpu, wall: wall0.elapsed(), read })
    }

    /// Start measuring a sub-step on this thread without wrapping it in a closure (pair with [`Self::elapsed`]).
    pub fn start() -> (Option<Duration>, Option<u64>, Instant) {
        (proc::thread_cpu(), proc::thread_read_bytes(), Instant::now())
    }

    /// Complete a measurement started by [`Self::start`].
    pub fn finish((cpu0, read0, wall0): (Option<Duration>, Option<u64>, Instant)) -> Spent {
        let cpu = match (cpu0, proc::thread_cpu()) {
            (Some(a), Some(b)) => b.saturating_sub(a),
            _ => Duration::ZERO,
        };
        let read = match (read0, proc::thread_read_bytes()) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        };
        Spent { cpu, wall: wall0.elapsed(), read }
    }
}

#[derive(Clone, Debug)]
pub struct Run {
    pub at: SystemTime,
    pub trigger: String,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Default)]
pub struct CaseWindow {
    pub seen: u64,
    pub acted: u64,
    /// Cases currently in breach (0 when healthy, below bar, or off).
    pub unacted: u64,
    /// Instant of the latest recorded act in the durable ledger, if known.
    pub last_act: Option<SystemTime>,
    /// Optional fault detail appended to the job's RED beat line (e.g. blind seat and first error).
    pub detail: Option<String>,
}

/// A job as the readers see it.
#[derive(Clone, Debug)]
pub struct JobBook {
    pub duty: Option<u8>,
    pub kind: String,
    pub doc: String,
    pub mounted: bool,
    pub ledgered: bool,
    pub inputs: Vec<String>,
    pub runs: u64,
    pub last: Option<Run>,
    pub last_act: Option<SystemTime>,
    pub cases_seen: u64,
    pub cases_acted: u64,
    pub unacted_cases: u64,
    pub unacted_detail: Option<String>,
    pub cost: Cost,
    /// What its passes on a thread of their own spent, off the clock (`Ctx::worker_spent`): no part of `cost`, which is
    /// what the clock's own bars judge.
    pub worker: Cost,
    pub due: Option<SystemTime>,
    /// The armed interval (`ctx.wake_in` / `due_in`), kept while a periodic job is scheduled or mid-run.
    pub period: Option<Duration>,
    /// When the job's body was mounted (or when a held clock opened), for initial-grace staleness before its first run.
    pub mounted_at: Option<SystemTime>,
    pub queryable: bool,
    /// The ledger puts it on the look clock (`Registration::looks`).
    pub look: bool,
    /// Runs on an off-clock worker thread (`"clock": "worker"` in `ledger/duty5.jsonl`, or promoted past `clock.offload_slow_s`).
    pub offload: bool,
    /// Why its last run stopped at its job budget with work left (`Ctx::more`), until a run finishes.
    pub more: Option<String>,
    /// The ledger's disposition, if the job has no body of its own.
    pub(crate) no_body: Option<Outcome>,
}

impl JobBook {
    pub(crate) fn record_cases(
        &mut self,
        seen: u64,
        acted: u64,
        window: Option<CaseWindow>,
        outcome: &Outcome,
        finished_at: SystemTime,
    ) {
        if let Some(w) = window {
            self.cases_seen = w.seen;
            self.cases_acted = w.acted;
            self.unacted_cases = w.unacted;
            self.unacted_detail = if w.unacted > 0 { w.detail } else { None };
            if w.last_act.is_some() {
                self.last_act = w.last_act;
            }
            return;
        }
        self.cases_seen = self.cases_seen.saturating_add(seen);
        self.cases_acted = self.cases_acted.saturating_add(acted);
        if acted > 0 {
            self.unacted_cases = 0;
            self.unacted_detail = None;
            self.last_act = Some(finished_at);
        } else {
            self.unacted_cases = self.unacted_cases.saturating_add(seen);
            if seen == 0 && *outcome == Outcome::Changed {
                self.last_act = Some(finished_at);
            }
        }
    }

    /// What an unmounted job answers when asked: the ledger's disposition or the body its duty owes.
    pub fn unbuilt(&self) -> Outcome {
        self.no_body.clone().unwrap_or(Outcome::NotImplemented(self.duty))
    }

    pub(crate) fn unbuilt_schedule(&self) -> &'static str {
        unbuilt_schedule(self.no_body.as_ref())
    }
}

pub(crate) fn unbuilt_schedule(no_body: Option<&Outcome>) -> &'static str {
    match no_body {
        Some(Outcome::Dropped(_)) => "dropped",
        Some(Outcome::ServedElsewhere(_)) => "served",
        _ => "not built",
    }
}

/// An input as the readers see it: what it has signalled and why it is not read, if it is not.
#[derive(Clone, Debug, Default)]
pub struct InputBook {
    pub why: Option<String>,
    pub signals: u64,
    pub jobs: Vec<String>,
}

/// Everything the clock tells its readers. Held only for a bookkeeping step, never across a job's run.
pub struct Book {
    pub jobs: BTreeMap<String, JobBook>,
    pub inputs: BTreeMap<String, InputBook>,
    pub ring: VecDeque<Event>,
    pub seq: u64,
    pub wakeups: u64,
    pub runs: u64,
    pub clock_tid: Option<u32>,
    pub started: Instant,
    /// When the clock last finished a wake, and its thread's CPU then: the start of the current rest.
    pub rested_at: Instant,
    pub rest_cpu_from: Option<Duration>,
    pub error: Option<String>,
    /// The jobs a clock thread is running now (the one clock's and the look clock's).
    pub running: BTreeSet<String>,
}

impl Book {
    pub fn emit(&mut self, cap: usize, etype: String, key: String, data: Value, source: &str) -> Event {
        self.emit_at(cap, etype, key, data, source, None)
    }

    /// `emit` at `at` (None: now).
    pub fn emit_at(&mut self, cap: usize, etype: String, key: String, data: Value, source: &str, at: Option<SystemTime>) -> Event {
        self.seq += 1;
        let event = Event { seq: self.seq, at: at.unwrap_or_else(now_system_time), etype, key, data, source: source.into() };
        self.ring.push_back(event.clone());
        while self.ring.len() > cap {
            self.ring.pop_front();
        }
        event
    }
}

type Cell = Arc<Mutex<Box<dyn Body>>>;

pub(crate) enum Command {
    Mount {
        id: String,
        inputs: Vec<Input>,
        due_in: Option<Duration>,
        at_start: bool,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Ask(String),
    /// Events already in the ring, handed to the jobs that declared their kinds; never to the job that emitted one.
    Heard(Vec<Event>),
    /// A look clock job's result changed: the jobs that read it run.
    Changed(String),
    /// A look clock job retired: its inputs are dropped.
    Retire(String),
    /// An off-clock worker thread finished one run of a pass: the clock books its answer, stats and downstream wakes.
    WorkerDone(Box<WorkerFinished>),
    /// The front serves: a held clock runs what came due while it was held, and runs as usual from now on.
    Open,
    Stop,
}

/// One finished run on an off-clock worker thread, handed back to `bones-clock` to book and propagate.
pub(crate) struct WorkerFinished {
    job: String,
    trigger: String,
    outcome: Outcome,
    worker_spent: Spent,
    extra_worker: Option<Spent>,
    wake: Option<Wake>,
    retire: bool,
    more: Option<String>,
    revalidate: bool,
    events: Vec<(String, String, Value, Option<SystemTime>)>,
    reads: Vec<(String, u64)>,
    parts: Vec<PartSpent>,
    cases_seen: u64,
    cases_acted: u64,
    case_window: Option<CaseWindow>,
    finished_at: SystemTime,
}

struct InFlight {
    handle: std::thread::JoinHandle<()>,
    dispatch_spent: Spent,
}

/// What the clock thread and its readers share.
pub struct Shared {
    pub settings: Settings,
    /// The settings as the file stands now, for every read after the start (`settings::Live`).
    pub live: crate::settings::Live,
    pub book: Mutex<Book>,
    /// Rung when a run ends, for a reader waiting on that job.
    pub idle: Condvar,
    pub(crate) bodies: Mutex<HashMap<String, Cell>>,
    pub(crate) commands: Mutex<Vec<Command>>,
    pub(crate) waker: Waker,
    /// One record per pass of a timer or duty (batch 70): its name, bytes read, milliseconds, from
    /// `/proc/thread-self/io` at start and end. Bounded; the oldest records fall off the front.
    pub(crate) pass_records: Mutex<VecDeque<PassRecord>>,
    pub(crate) release: String,
    pub(crate) release_windows: Mutex<BTreeMap<(String, String), ReleaseWindow>>,
    pub(crate) muted: bool,
    /// A held clock (`Bones::start_held`) whose start pass has not finished: the runs held while the front composed
    /// have not each run once. The front's warm mark waits on it (`Duty::warm`), so its phase record says
    /// ready-not-warm, a start a hook waits out, through the start pass.
    pub(crate) warming: std::sync::atomic::AtomicBool,
    /// Set under `commands` lock when `Command::Stop` begins shutdown so in-flight worker threads never block on `Mount`.
    pub(crate) stopping: std::sync::atomic::AtomicBool,
}

/// Lock, taking over a lock a panicking holder left: the book is plain data, and a reader must still answer.
pub fn hold<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub(crate) fn command(&self, c: Command) -> Result<(), String> {
        let mut q = hold(&self.commands);
        if !matches!(c, Command::Stop) && self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err("bones clock: stopping".into());
        }
        q.push(c);
        drop(q);
        self.waker
            .wake()
            .map_err(|e| format!("bones clock: wake: {e}"))
    }

    /// The body of a mounted job, once no run of it is in flight, waiting at most `wait`. None: it stayed busy.
    pub fn body_when_idle(&self, job: &str, wait: Duration) -> Option<Option<Cell>> {
        let until = add_instant(Instant::now(), wait);
        let mut book = hold(&self.book);
        while book.running.contains(job) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            book = self
                .idle
                .wait_timeout(book, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(book);
        Some(hold(&self.bodies).get(job).cloned())
    }
}

/// Start the clock thread over a book that already lists every registration.
pub(crate) fn start(
    settings: Settings,
    live: crate::settings::Live,
    book: Book,
    held: bool,
) -> Result<(Arc<Shared>, std::thread::JoinHandle<()>), String> {
    let waiter =
        Waiter::new(crate::settings::INOTIFY_BUFFER_BYTES).map_err(|e| format!("bones clock: {e}"))?;
    let shared = Arc::new(Shared {
        settings,
        live,
        book: Mutex::new(book),
        idle: Condvar::new(),
        bodies: Mutex::new(HashMap::new()),
        commands: Mutex::new(Vec::new()),
        waker: waiter.waker(),
        pass_records: Mutex::new(VecDeque::new()),
        release: proc::own_release().unwrap_or_default(),
        release_windows: Mutex::new(BTreeMap::new()),
        muted: false,
        warming: std::sync::atomic::AtomicBool::new(held),
        stopping: std::sync::atomic::AtomicBool::new(false),
    });
    let static_offload: HashSet<String> = hold(&shared.book)
        .jobs
        .iter()
        .filter(|(_, j)| j.offload)
        .map(|(id, _)| id.clone())
        .collect();
    let mut clock = Clock {
        shared: Arc::clone(&shared),
        waiter,
        files: HashMap::new(),
        dirs: HashMap::new(),
        keys: HashMap::new(),
        paths: HashMap::new(),
        tails: HashMap::new(),
        by_input: HashMap::new(),
        tokens: HashMap::new(),
        next_token: 0,
        wheel: BTreeSet::new(),
        due: HashMap::new(),
        inputs_of: HashMap::new(),
        again: Vec::new(),
        inbox: HashMap::new(),
        looked: HashSet::new(),
        look: None,
        static_offload,
        in_flight: HashMap::new(),
        pending_worker: HashMap::new(),
        waiting: HashMap::new(),
        held: held.then(Vec::new),
        start_pass_workers: None,
        deferred_workers: VecDeque::new(),
    };
    // The look clock is unconditional (was `bones.look_clock`, off as its rollback): its jobs always run on their own
    // thread, so a slow look never queues behind the one clock's other jobs.
    {
        clock.looked = hold(&shared.book)
            .jobs
            .iter()
            .filter(|(_, j)| j.look)
            .map(|(id, _)| id.clone())
            .collect();
        let (tx, rx) = mpsc::channel();
        let mut look = LookClock {
            shared: Arc::clone(&shared),
            rx,
            wheel: BTreeSet::new(),
            due: HashMap::new(),
            again: Vec::new(),
        };
        let thread = std::thread::Builder::new()
            .name("bones-look".into())
            .spawn(move || look.serve())
            .map_err(|e| format!("bones look clock: spawn: {e}"))?;
        clock.look = Some((tx, thread));
    }
    let thread = std::thread::Builder::new()
        .name("bones-clock".into())
        .spawn(move || clock.serve())
        .map_err(|e| format!("bones clock: spawn: {e}"))?;
    Ok((shared, thread))
}

pub(crate) fn compose(settings: Settings, live: crate::settings::Live, book: Book) -> Result<Arc<Shared>, String> {
    let waiter =
        Waiter::new(crate::settings::INOTIFY_BUFFER_BYTES).map_err(|e| format!("bones clock: {e}"))?;
    Ok(Arc::new(Shared {
        settings,
        live,
        book: Mutex::new(book),
        idle: Condvar::new(),
        bodies: Mutex::new(HashMap::new()),
        commands: Mutex::new(Vec::new()),
        waker: waiter.waker(),
        pass_records: Mutex::new(VecDeque::new()),
        release: proc::own_release().unwrap_or_default(),
        release_windows: Mutex::new(BTreeMap::new()),
        muted: true,
        warming: std::sync::atomic::AtomicBool::new(false),
        stopping: std::sync::atomic::AtomicBool::new(false),
    }))
}

/// Test fixture (debug builds only): a held clock that reads this many milliseconds here holds its start pass that long
/// once the front serves, before the held runs run, as a slow first pass does on the hub (tests/reload_swap.rs).
#[cfg(debug_assertions)]
pub const START_PASS_HOLD_ENV: &str = "FLEETD_START_PASS_HOLD_MS";

/// The fixture's hold: see [`START_PASS_HOLD_ENV`]. Nothing in a release build.
fn start_pass_fixture_hold() {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(START_PASS_HOLD_ENV).ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

struct Clock {
    shared: Arc<Shared>,
    waiter: Waiter,
    /// (directory, entry name) -> the file and ledger inputs it is.
    files: HashMap<(PathBuf, OsString), Vec<String>>,
    /// directory -> the dir inputs on it.
    dirs: HashMap<PathBuf, Vec<String>>,
    /// A file or ledger input's last stat key: an event that leaves it as it was is no change.
    keys: HashMap<String, Option<StatKey>>,
    paths: HashMap<String, PathBuf>,
    /// (job, ledger path) -> its cursor.
    tails: HashMap<(String, PathBuf), Tail>,
    by_input: HashMap<String, Vec<String>>,
    tokens: HashMap<u64, String>,
    next_token: u64,
    wheel: BTreeSet<(Instant, String)>,
    due: HashMap<String, Instant>,
    inputs_of: HashMap<String, Vec<Input>>,
    /// Jobs that answered `more`: they run again at the clock's next turn, after what is due now.
    again: Vec<(String, String)>,
    /// Each job's events not yet handed to a run (`Ctx::events`).
    inbox: HashMap<String, Vec<Event>>,
    /// The jobs the look clock runs.
    looked: HashSet<String>,
    /// The look clock's door and thread.
    look: Option<(mpsc::Sender<Look>, std::thread::JoinHandle<()>)>,
    /// Jobs declared `"clock": "worker"` in `ledger/duty5.jsonl`: always run on an off-clock worker thread.
    static_offload: HashSet<String>,
    /// Active off-clock worker threads, at most one per job id.
    in_flight: HashMap<String, InFlight>,
    /// Coalesced follow-up trigger for a non-deadline wake that arrived while a job was already in flight on a worker.
    pending_worker: HashMap<String, String>,
    /// A watched ancestor -> the (missing directory, input) pairs waiting on it to appear.
    waiting: HashMap<PathBuf, Vec<(PathBuf, String)>>,
    /// Until `Command::Open` (the front serves), the runs that came due: mounts are answered at once and nothing runs, so
    /// no mount waits on a pass's first run. None once open, and for a clock started open.
    held: Option<Vec<(String, String)>>,
    /// goal/12: `bones.start_pass_workers` armed at `Command::Open` — the most worker threads the start pass's
    /// catch-up may run at once; `None` is no cap. Dropped once the pass's deferred and in-flight workers have all
    /// landed (`finish_worker`), so steady-state worker runs are never capped.
    start_pass_workers: Option<usize>,
    /// goal/12: start-pass runs whose worker slot the cap refused, retried FIFO — one per `WorkerDone` — through
    /// `dirty`, where `run_all`'s cap check re-defers them if the freed slot went to another dispatch first.
    deferred_workers: VecDeque<(String, String)>,
}

impl Clock {
    fn serve(&mut self) {
        let tid = proc::thread_id();
        {
            let mut book = hold(&self.shared.book);
            book.clock_tid = tid;
            book.rest_cpu_from = proc::thread_cpu();
        }
        loop {
            let timeout = if self.again.is_empty() {
                self.wheel
                    .first()
                    .map(|(at, _)| at.saturating_duration_since(Instant::now()))
            } else {
                Some(Duration::ZERO)
            };
            let signals = match self.waiter.wait(timeout) {
                Ok(s) => s,
                Err(e) => {
                    hold(&self.shared.book).error =
                        Some(format!("the clock's wait failed, so it stopped: {e}"));
                    return;
                }
            };
            let mut dirty: Vec<(String, String)> = std::mem::take(&mut self.again);
            let mut opened: Option<(usize, Instant)> = None;
            let commands = std::mem::take(&mut *hold(&self.shared.commands));
            if is_spurious_waker_turn(
                commands.is_empty(),
                dirty.is_empty(),
                &signals,
                self.wheel.first().map(|(at, _)| *at),
                Instant::now(),
            ) {
                continue;
            }
            hold(&self.shared.book).wakeups += 1;
            let mut commands = commands.into_iter();
            while let Some(c) = commands.next() {
                match c {
                    Command::Stop => {
                        // What was taken with the Stop ends unanswered too: a worker whose mount came just after it waited for this
                        // thread, which joins that worker below, and neither ever ended.
                        drop(commands);
                        {
                            let mut q = hold(&self.shared.commands);
                            self.shared.stopping.store(true, std::sync::atomic::Ordering::Release);
                            q.clear();
                        }
                        if let Some((tx, thread)) = self.look.take() {
                            let _ = tx.send(Look::Stop);
                            let _ = thread.join();
                        }
                        for (_, slot) in self.in_flight.drain() {
                            let _ = slot.handle.join();
                        }
                        return;
                    }
                    Command::WorkerDone(done) => self.finish_worker(*done, &mut dirty),
                    Command::Open => {
                        // Only the held clock's first open drains a start pass; a second open (or a clock
                        // started open) must not re-arm the worker cap over steady-state runs.
                        let held_pass = self.held.is_some();
                        let held = self.held.take().unwrap_or_default();
                        let opened_at = now_system_time();
                        for job in hold(&self.shared.book).jobs.values_mut() {
                            if job.mounted && job.last.is_none() {
                                job.mounted_at = Some(opened_at);
                            }
                        }
                        opened = Some((held.len(), Instant::now()));
                        // goal/12: cap the start pass's worker threads at `bones.start_pass_workers` (0 lifts the
                        // cap), so the held `"clock": "worker"` jobs' scans trickle out instead of all at once.
                        if held_pass {
                            let workers = self.shared.live.now().start_pass_workers;
                            self.start_pass_workers = (workers > 0).then_some(workers);
                        }
                        dirty.extend(held);
                        start_pass_fixture_hold();
                    }
                    Command::Changed(job) => self.fire(&format!("job:{job}"), &mut dirty),
                    Command::Retire(job) => self.unmount(&job),
                    Command::Mount {
                        id,
                        inputs,
                        due_in,
                        at_start,
                        reply,
                    } => {
                        let answer = self.mount(&id, inputs, due_in);
                        if answer.is_ok() && at_start {
                            dirty.push((id, "start".into()));
                        }
                        let _ = reply.send(answer);
                    }
                    Command::Ask(id) => dirty.push((id, "asked".into())),
                    Command::Heard(events) => self.hear(events, &mut dirty),
                }
            }
            for s in signals {
                match s {
                    Signal::Dir { dir, name, settled } => self.on_dir(&dir, name, settled, &mut dirty),
                    Signal::Overflow => {
                        let all: Vec<String> = self.paths.keys().cloned().collect();
                        for input in all {
                            self.on_path(&input, &mut dirty);
                        }
                        let dirs: Vec<String> = self.dirs.values().flatten().cloned().collect();
                        for input in dirs {
                            self.fire(&input, &mut dirty);
                        }
                        let waits: Vec<PathBuf> = self.waiting.keys().cloned().collect();
                        for anc in waits {
                            self.retry(&anc, None, &mut dirty);
                        }
                    }
                    Signal::Exited(t) | Signal::Pressure(t) => {
                        if let Some(input) = self.tokens.get(&t).cloned() {
                            if matches!(s, Signal::Exited(_)) {
                                self.tokens.remove(&t);
                            }
                            self.fire(&input, &mut dirty);
                        }
                    }
                    Signal::Woken => {}
                }
            }
            let now = Instant::now();
            while let Some((at, job)) = self.wheel.first().cloned() {
                if at > now {
                    break;
                }
                self.wheel.remove(&(at, job.clone()));
                self.due.remove(&job);
                if let Some(j) = hold(&self.shared.book).jobs.get_mut(&job) {
                    j.due = None;
                }
                dirty.push((job, "deadline".into()));
            }
            match &mut self.held {
                Some(held) => held.append(&mut dirty),
                None => {
                    self.run_all(dirty);
                    // goal/12: the worker cap outlives the open drain while workers it dispatched or deferred
                    // still run; `finish_worker` drops it once the last one lands.
                    if opened.is_some() && self.deferred_workers.is_empty() && self.in_flight.is_empty() {
                        self.start_pass_workers = None;
                    }
                }
            }
            if let Some((runs, began)) = opened {
                eprintln!("fleetd-bones: start pass: {runs} held runs in {:.2} s", began.elapsed().as_secs_f64());
                self.shared.warming.store(false, std::sync::atomic::Ordering::Release);
            }
            let mut book = hold(&self.shared.book);
            book.rested_at = Instant::now();
            book.rest_cpu_from = proc::thread_cpu();
        }
    }

    fn mount(
        &mut self,
        id: &str,
        inputs: Vec<Input>,
        due_in: Option<Duration>,
    ) -> Result<(), String> {
        if self.looked.contains(id) && inputs.iter().any(|i| matches!(i, Input::Ledger(_) | Input::LedgerFromEnd(_))) {
            return Err(format!(
                "{id} runs on the look clock, which hands no ledger lines: declare the record as a File"
            ));
        }
        let mut ids = Vec::new();
        for input in &inputs {
            let iid = input.id();
            self.by_input
                .entry(iid.clone())
                .or_default()
                .push(id.to_string());
            hold(&self.shared.book)
                .inputs
                .entry(iid.clone())
                .or_default()
                .jobs
                .push(id.to_string());
            if let Err(why) = self.subscribe(input, id) {
                self.say(&iid, Some(why));
            }
            ids.push(iid);
        }
        self.inputs_of.insert(id.to_string(), inputs);
        if let Some(after) = due_in {
            self.arm_wake(id, Wake::In(after));
        }
        let mut book = hold(&self.shared.book);
        let job = book
            .jobs
            .get_mut(id)
            .ok_or_else(|| format!("{id}: no such job"))?;
        job.inputs = ids;
        Ok(())
    }

    /// Subscribe one input of `job` with the kernel. An input that cannot be watched answers why; it is listed so.
    fn subscribe(&mut self, input: &Input, job: &str) -> Result<(), String> {
        let iid = input.id();
        match input {
            Input::File(path) | Input::Ledger(path) | Input::LedgerFromEnd(path) => {
                let (dir, name) = split(path)?;
                let at = self.files.entry((dir.clone(), name)).or_default();
                if !at.contains(&iid) {
                    at.push(iid.clone());
                }
                if !self.keys.contains_key(&iid) {
                    self.keys.insert(iid.clone(), stat_key(path).ok().flatten());
                }
                self.paths.insert(iid.clone(), path.clone());
                match input {
                    Input::Ledger(path) => {
                        self.tails
                            .entry((job.to_string(), path.clone()))
                            .or_insert_with(|| Tail::new(path));
                    }
                    Input::LedgerFromEnd(path) => {
                        self.tails
                            .entry((job.to_string(), path.clone()))
                            .or_insert_with(|| Tail::at_end(path));
                    }
                    _ => {}
                }
                self.watch(&dir, &iid)?;
            }
            Input::Dir(dir) => {
                let at = self.dirs.entry(dir.clone()).or_default();
                if !at.contains(&iid) {
                    at.push(iid.clone());
                }
                self.watch(dir, &iid)?;
            }
            Input::Process(pid) => {
                let t = self.token(&iid);
                self.waiter
                    .watch_exit(*pid, t)
                    .map_err(|e| format!("not watched: {e}"))?;
            }
            Input::Pressure {
                resource,
                stall,
                window,
            } => {
                let t = self.token(&iid);
                self.waiter
                    .watch_pressure(resource, *stall, *window, t)
                    .map_err(|e| format!("no pressure trigger: {e}"))?;
            }
            Input::Event(_) | Input::Job(_) => {}
        }
        Ok(())
    }

    /// Watch `dir` for `iid`; while it is missing, wait for it through its nearest existing ancestor (`waiting`).
    /// Answers whether the real watch is armed.
    fn watch(&mut self, dir: &Path, iid: &str) -> Result<bool, String> {
        let not = |e: std::io::Error| format!("{}: not watched: {e}", dir.display());
        let mut held: Option<PathBuf> = None;
        // Each pass that finds a deeper directory than the last ends nearer `dir`, so its depth bounds the passes.
        for _ in 0..=dir.components().count() {
            let anc = dir
                .ancestors()
                .find_map(|a| match self.waiter.watch_dir(a) {
                    Ok(()) => Some(Ok(a.to_path_buf())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => Some(Err(e)),
                })
                .unwrap_or_else(|| Err(std::io::ErrorKind::NotFound.into()))
                .map_err(not)?;
            if let Some(old) = held.replace(anc.clone()).filter(|o| *o != anc) {
                self.release(&old);
            }
            if anc == dir {
                self.say(iid, None);
                return Ok(true);
            }
            // A directory made below `anc` before its watch began sent it no event: look again from there.
            let next = dir
                .strip_prefix(&anc)
                .ok()
                .and_then(|r| r.components().next());
            if !next.is_some_and(|c| anc.join(c).is_dir()) {
                break;
            }
        }
        let anc = held.expect("the loop ran once");
        self.say(
            iid,
            Some(format!(
                "waiting for {} (watching {})",
                dir.display(),
                anc.display()
            )),
        );
        let at = self.waiting.entry(anc).or_default();
        if !at.iter().any(|(d, i)| d == dir && i == iid) {
            at.push((dir.to_path_buf(), iid.to_string()));
        }
        Ok(false)
    }

    /// True when some process holds `path` open. The clock's catch-up of a directory that just
    /// appeared would otherwise run a write that has not closed, and the close would run it again.
    fn file_held_open(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        let (dev, ino) = (meta.dev(), meta.ino());
        let Ok(proc) = std::fs::read_dir("/proc") else {
            return false;
        };
        for ent in proc.flatten() {
            let Some(name) = ent.file_name().into_string().ok() else {
                continue;
            };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(ent.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(held) = std::fs::metadata(fd.path()) else {
                    continue;
                };
                if held.dev() == dev && held.ino() == ino {
                    return true;
                }
            }
        }
        false
    }

    /// Drop the watch on `dir` when no input reads it and nothing waits through it.
    fn release(&mut self, dir: &Path) {
        let used = self.dirs.contains_key(dir)
            || self.waiting.contains_key(dir)
            || self.files.keys().any(|(d, _)| d == dir);
        if !used {
            self.waiter.unwatch_dir(dir);
        }
    }

    /// Set what `fleet q sources` says of an input: None reads it.
    fn say(&self, iid: &str, why: Option<String>) {
        hold(&self.shared.book)
            .inputs
            .entry(iid.to_string())
            .or_default()
            .why = why;
    }

    /// Something moved in `anc`, a directory inputs wait through (`name` None: the directory itself, or every entry).
    /// Each input whose path runs through that entry tries its real watch again; one armed reads what it missed.
    fn retry(&mut self, anc: &Path, name: Option<&OsString>, dirty: &mut Vec<(String, String)>) {
        let Some(all) = self.waiting.remove(anc) else {
            return;
        };
        let (now, later): (Vec<_>, Vec<_>) = all.into_iter().partition(|(dir, _)| {
            name.is_none_or(|n| {
                dir.strip_prefix(anc)
                    .ok()
                    .and_then(|r| r.components().next())
                    == Some(std::path::Component::Normal(n.as_os_str()))
            })
        });
        if !later.is_empty() {
            self.waiting.insert(anc.to_path_buf(), later);
        }
        for (dir, iid) in now {
            match self.watch(&dir, &iid) {
                Ok(true) if iid.starts_with("dir:") => self.fire(&iid, dirty),
                Ok(true) => {
                    // The create and the close of one write are two turns when the directory appears
                    // under load. A file somebody still holds is that write, so the catch-up is not a
                    // run: the close is. A file nobody holds is already complete, and its close was
                    // lost when this watch armed, so the catch-up is the one run. A ledger still reads
                    // now, because an append may not close.
                    let open = iid.starts_with("file:")
                        && self.paths.get(&iid).is_some_and(|p| Self::file_held_open(p));
                    if !open {
                        self.on_path(&iid, dirty);
                    }
                }
                Ok(false) => {}
                Err(why) => self.say(&iid, Some(why)),
            }
        }
        self.release(anc);
    }

    fn token(&mut self, iid: &str) -> u64 {
        self.next_token += 1;
        self.tokens.insert(self.next_token, iid.to_string());
        self.next_token
    }

    fn arm_wake(&mut self, job: &str, wake: Wake) {
        if self.looked.contains(job) {
            if let Some((tx, _)) = &self.look {
                let _ = tx.send(Look::Arm(job.to_string(), wake));
            }
            return;
        }
        if let Some(old) = self.due.remove(job) {
            self.wheel.remove(&(old, job.to_string()));
        }
        let now_wall = now_system_time();
        let (after, period) = wake.resolve(now_wall);
        let at = add_instant(Instant::now(), after);
        self.wheel.insert((at, job.to_string()));
        self.due.insert(job.to_string(), at);
        if let Some(j) = hold(&self.shared.book).jobs.get_mut(job) {
            j.due = Some(add_system_time(now_wall, after));
            if let Some(period) = period {
                j.period = Some(period);
            }
        }
    }

    fn on_dir(&mut self, dir: &Path, name: Option<OsString>, settled: bool, dirty: &mut Vec<(String, String)>) {
        self.retry(dir, name.as_ref(), dirty);
        if !settled {
            // The create and the modify are one write still open. A file waits for the close, so the two kernel
            // events are one run even when load puts them on different turns. A ledger still reads the modify:
            // an append may not close. No timer. The close is the event.
            if let Some(name) = &name {
                if let Some(inputs) = self.files.get(&(dir.to_path_buf(), name.clone())).cloned() {
                    for input in inputs {
                        if input.starts_with("ledger:") {
                            self.on_path(&input, dirty);
                        }
                    }
                }
            }
            return;
        }
        if let Some(name) = name {
            if let Some(inputs) = self.files.get(&(dir.to_path_buf(), name)).cloned() {
                for input in inputs {
                    self.on_path(&input, dirty);
                }
            }
        } else {
            let inputs: Vec<String> = self
                .files
                .iter()
                .filter(|((d, _), _)| d == dir)
                .flat_map(|(_, v)| v.clone())
                .collect();
            for input in inputs {
                self.on_path(&input, dirty);
            }
            if !self.waiter.watching(dir) {
                // The directory went away: wait for it again through what is left of its path.
                let gone: Vec<String> = self
                    .files
                    .iter()
                    .filter(|((d, _), _)| d == dir)
                    .flat_map(|(_, v)| v.clone())
                    .chain(self.dirs.get(dir).cloned().unwrap_or_default())
                    .collect();
                for iid in gone {
                    if let Err(why) = self.watch(dir, &iid) {
                        self.say(&iid, Some(why));
                    }
                }
            }
        }
        if let Some(inputs) = self.dirs.get(dir).cloned() {
            for input in inputs {
                self.fire(&input, dirty);
            }
        }
    }

    /// A file or ledger input saw an event: a change only when its stat key moved.
    fn on_path(&mut self, input: &str, dirty: &mut Vec<(String, String)>) {
        let Some(path) = self.paths.get(input).cloned() else {
            return;
        };
        let now = stat_key(&path).ok().flatten();
        if self.keys.get(input) == Some(&now) {
            return;
        }
        self.keys.insert(input.to_string(), now);
        self.fire(input, dirty);
    }

    /// Hand each event to the jobs that declared its kind (never the job that emitted it), which then run.
    fn hear(&mut self, events: Vec<Event>, dirty: &mut Vec<(String, String)>) {
        for event in events {
            let input = format!("event:{}", event.etype);
            let jobs = self.by_input.get(&input).cloned().unwrap_or_default();
            if let Some(ib) = hold(&self.shared.book).inputs.get_mut(&input) {
                ib.signals += 1;
            }
            for job in jobs.into_iter().filter(|j| *j != event.source) {
                self.inbox.entry(job.clone()).or_default().push(event.clone());
                dirty.push((job, input.clone()));
            }
        }
    }

    fn fire(&mut self, input: &str, dirty: &mut Vec<(String, String)>) {
        let jobs = self.by_input.get(input).cloned().unwrap_or_default();
        if let Some(ib) = hold(&self.shared.book).inputs.get_mut(input) {
            ib.signals += 1;
        }
        for job in jobs {
            dirty.push((job, input.to_string()));
        }
    }

    fn job_wants(&self, job: &str, trigger: &str) -> bool {
        let Some(cell) = hold(&self.shared.bodies).get(job).cloned() else {
            return true;
        };
        catch_unwind(AssertUnwindSafe(|| hold(&cell).wants(trigger))).unwrap_or(true)
    }

    fn run_all(&mut self, dirty: Vec<(String, String)>) {
        let mut queue: VecDeque<(String, String)> = dirty.into();
        let mut ran: HashSet<String> = HashSet::new();
        while let Some((job, trigger)) = queue.pop_front() {
            if ran.contains(&job) {
                // An event handed to a job after its run this turn is not lost: it runs again at the next turn.
                if self.inbox.get(&job).is_some_and(|e| !e.is_empty()) && !self.again.iter().any(|(j, _)| *j == job) {
                    self.again.push((job, trigger));
                }
                continue;
            }
            // A job already in flight on a worker thread holds its body mutex; coalesce non-deadline triggers
            // before calling `job_wants` so a `file:` wake never blocks `bones-clock` waiting on the worker.
            if self.in_flight.contains_key(&job) {
                if trigger != "deadline" {
                    let replace = self
                        .pending_worker
                        .get(&job)
                        .is_none_or(|prev| prev.starts_with("file:") && !trigger.starts_with("file:"));
                    if replace {
                        self.pending_worker.insert(job, trigger);
                    }
                }
                continue;
            }
            if trigger.starts_with("file:")
                && !self.looked.contains(&job)
                && self.inbox.get(&job).is_none_or(Vec::is_empty)
                && !self.job_wants(&job, &trigger)
            {
                continue;
            }
            ran.insert(job.clone());
            if self.looked.contains(&job) {
                let heard = self.inbox.remove(&job).unwrap_or_default();
                // Its run is the look clock's, never queued behind this clock's jobs; a change it makes comes back as
                // `Command::Changed`.
                if let Some((tx, _)) = &self.look {
                    let _ = tx.send(Look::Run(job, trigger, heard));
                }
                continue;
            }
            if self.should_offload(&job) {
                if hold(&self.shared.bodies).contains_key(&job) {
                    // goal/12: the start pass runs at most `bones.start_pass_workers` worker threads at once; a
                    // held run that finds every slot busy waits in `deferred_workers` for the next `WorkerDone`
                    // — retried through `dirty`, never spun on and never failed. One already waiting keeps its
                    // place: its stored trigger covers this wake.
                    if self.deferred_workers.iter().any(|(j, _)| j == &job) {
                        continue;
                    }
                    if self.start_pass_workers.is_some_and(|cap| self.in_flight.len() >= cap) {
                        self.deferred_workers.push_back((job, trigger));
                        continue;
                    }
                    let heard = self.inbox.remove(&job).unwrap_or_default();
                    self.dispatch_worker(&job, trigger, heard);
                    continue;
                }
            }
            let heard = self.inbox.remove(&job).unwrap_or_default();
            let (outcome, said) = self.run_one(&job, trigger, heard);
            let mut more = Vec::new();
            self.hear(said, &mut more);
            queue.extend(more);
            if outcome == Outcome::Changed {
                let downstream = format!("job:{job}");
                for d in self.by_input.get(&downstream).cloned().unwrap_or_default() {
                    if d == job {
                        continue;
                    }
                    if ran.contains(&d) {
                        // Upstream changed after downstream already ran this turn (e.g. start-pass order): run downstream next turn.
                        if !self.again.iter().any(|(j, _)| *j == d) {
                            self.again.push((d, downstream.clone()));
                        }
                    } else {
                        queue.push_back((d, downstream.clone()));
                    }
                }
                if let Some(ib) = hold(&self.shared.book).inputs.get_mut(&downstream) {
                    ib.signals += 1;
                }
            }
        }
    }

    fn should_offload(&self, job: &str) -> bool {
        if self.static_offload.contains(job) {
            return true;
        }
        let threshold = self.shared.live.now().offload_slow;
        if threshold.is_zero() {
            return false;
        }
        hold(&self.shared.book)
            .jobs
            .get(job)
            .is_some_and(|j| j.cost.max_wall >= threshold || j.worker.max_wall >= threshold)
    }

    fn prepare_run(&mut self, job: &str) -> (Vec<(PathBuf, Delta)>, Before) {
        let mut deltas = Vec::new();
        let mut failed = None;
        let ledgers: Vec<PathBuf> = self
            .tails
            .keys()
            .filter(|(j, _)| j == job)
            .map(|(_, p)| p.clone())
            .collect();
        let live = self.shared.live.now();
        let max = crate::settings::LEDGER_READ_MAX_BYTES;
        let mut left = None;
        let tail_read0 = (!ledgers.is_empty()).then(proc::thread_read_bytes).flatten();
        for path in ledgers {
            let tail = self
                .tails
                .get_mut(&(job.to_string(), path.clone()))
                .expect("listed");
            match tail.read(max) {
                Ok(d) => {
                    // Rule 4: the rest of a read cut at the cap comes on the next run, which the clock asks for itself
                    // (`more`); waiting for the next append would leave a backlog unread until the record moved again.
                    let start = tail.at().saturating_sub(d.bytes.len() as u64);
                    let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                    if size.saturating_sub(start) > max {
                        left = Some(format!(
                            "ledger {}: {} bytes past the ledger read bound",
                            path.display(),
                            size.saturating_sub(tail.at())
                        ));
                    }
                    if !d.bytes.is_empty() || d.reset {
                        deltas.push((path, d));
                    }
                }
                Err(e) => failed = Some(format!("ledger {}: {e}", path.display())),
            }
        }
        let tail_read = match (tail_read0, proc::thread_read_bytes()) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        };
        let budget = live.job_budget;
        let budget_until = (budget > Duration::ZERO).then(|| Instant::now() + budget);
        (deltas, Before { failed, left, budget_until, tail_read })
    }

    fn dispatch_worker(&mut self, job: &str, trigger: String, heard: Vec<Event>) {
        let dispatch_t0 = Spent::start();
        let Some(cell) = hold(&self.shared.bodies).get(job).cloned() else {
            return;
        };
        let (deltas, before) = self.prepare_run(job);
        {
            let mut book = hold(&self.shared.book);
            book.running.insert(job.to_string());
            if let Some(j) = book.jobs.get_mut(job) {
                j.offload = true;
            }
        }
        let shared = Arc::clone(&self.shared);
        let job_id = job.to_string();
        let trigger_copy = trigger.clone();
        match std::thread::Builder::new()
            .name("bones-worker".into())
            .spawn(move || run_on_worker(shared, cell, job_id, trigger_copy, deltas, heard, before))
        {
            Ok(handle) => {
                let dispatch_spent = Spent::finish(dispatch_t0);
                self.in_flight.insert(job.to_string(), InFlight { handle, dispatch_spent });
            }
            Err(e) => {
                let clock_spent = Spent::finish(dispatch_t0);
                let mut book = hold(&self.shared.book);
                book.running.remove(job);
                book.runs += 1;
                if let Some(j) = book.jobs.get_mut(job) {
                    j.runs += 1;
                    j.last = Some(Run {
                        at: now_system_time(),
                        trigger,
                        outcome: Outcome::Failed(format!("bones worker spawn: {e}")),
                    });
                    j.cost.book(&clock_spent);
                }
                drop(book);
                self.shared.idle.notify_all();
            }
        }
    }

    fn finish_worker(&mut self, done: WorkerFinished, dirty: &mut Vec<(String, String)>) {
        let finish_t0 = Spent::start();
        let dispatch_spent = self
            .in_flight
            .remove(&done.job)
            .map(|slot| {
                let _ = slot.handle.join();
                slot.dispatch_spent
            })
            .unwrap_or_default();
        {
            let mut records = hold(&self.shared.pass_records);
            records.push_back(PassRecord {
                name: done.job.clone(),
                read_bytes: done.worker_spent.read,
                millis: done.worker_spent.wall.as_secs_f64() * 1000.0,
                reads: done.reads,
                parts: done.parts,
            });
            while records.len() > PASS_RECORDS_MAX {
                records.pop_front();
            }
        }
        let finish_spent = Spent::finish(finish_t0);
        let clock_spent = combine_spent(&dispatch_spent, &finish_spent);
        let cap = self.shared.settings.ring_events;
        let said: Vec<Event> = {
            let mut book = hold(&self.shared.book);
            let said = done
                .events
                .into_iter()
                .map(|(etype, key, data, at)| book.emit_at(cap, etype, key, data, &done.job, at))
                .collect();
            book.runs += 1;
            book.running.remove(&done.job);
            if let Some(j) = book.jobs.get_mut(&done.job) {
                j.runs += 1;
                j.last = Some(Run {
                    at: done.finished_at,
                    trigger: done.trigger,
                    outcome: done.outcome.clone(),
                });
                j.record_cases(done.cases_seen, done.cases_acted, done.case_window, &done.outcome, done.finished_at);
                j.more = done.more.clone();
                j.cost.book(&clock_spent);
                j.worker.book(&done.worker_spent);
                if let Some(extra) = &done.extra_worker {
                    j.worker.book(extra);
                }
                if done.retire {
                    j.mounted = false;
                    j.inputs.clear();
                    j.due = None;
                    j.period = None;
                }
            }
            said
        };
        self.shared.idle.notify_all();
        note_call(&self.shared, &done.job, done.worker_spent.wall);
        if let Some(wake) = done.wake {
            self.arm_wake(&done.job, wake);
        } else if !matches!(done.outcome, Outcome::Failed(_)) {
            if let Some(j) = hold(&self.shared.book).jobs.get_mut(&done.job) {
                j.period = None;
            }
        }
        if done.retire {
            self.pending_worker.remove(&done.job);
            self.unmount(&done.job);
        } else if done.more.is_some() {
            self.pending_worker.remove(&done.job);
            self.again.push((done.job.clone(), "more".into()));
        } else if let Some(pending_trigger) = self.pending_worker.remove(&done.job) {
            dirty.push((done.job.clone(), pending_trigger));
        } else if self.inbox.get(&done.job).is_some_and(|e| !e.is_empty()) {
            dirty.push((done.job.clone(), "event".into()));
        }
        // goal/12: the finished worker frees one start-pass slot, so the oldest deferred held run tries again
        // through the ordinary dirty path; `run_all`'s cap check re-defers it if the slot went to another
        // dispatch first, so the cap never over-books. The cap drops once nothing deferred or in flight remains.
        if let Some((job, trigger)) = self.deferred_workers.pop_front() {
            dirty.push((job, trigger));
        }
        if self.deferred_workers.is_empty() && self.in_flight.is_empty() {
            self.start_pass_workers = None;
        }
        if done.revalidate {
            let mut moved = Vec::new();
            for input in self.paths.keys().cloned().collect::<Vec<_>>() {
                self.on_path(&input, &mut moved);
            }
            self.again.extend(moved);
        }
        self.hear(said, dirty);
        if done.outcome == Outcome::Changed {
            let downstream = format!("job:{}", done.job);
            for d in self.by_input.get(&downstream).cloned().unwrap_or_default() {
                if d == done.job {
                    continue;
                }
                dirty.push((d, downstream.clone()));
            }
            if let Some(ib) = hold(&self.shared.book).inputs.get_mut(&downstream) {
                ib.signals += 1;
            }
        }
    }

    fn run_one(&mut self, job: &str, trigger: String, heard: Vec<Event>) -> (Outcome, Vec<Event>) {
        let (deltas, before) = self.prepare_run(job);
        let began = Instant::now();
        let said = trigger.clone();
        let ran = run_body(&self.shared, job, trigger, deltas, heard, before);
        if began.elapsed() >= crate::SLOW {
            eprintln!("fleetd-bones: {job} ran ({said}) for {:.2} s", began.elapsed().as_secs_f64());
        }
        let threshold = self.shared.live.now().offload_slow;
        if !threshold.is_zero() && ran.wall >= threshold {
            if let Some(j) = hold(&self.shared.book).jobs.get_mut(job) {
                j.offload = true;
            }
        }
        if let Some(wake) = ran.wake {
            self.arm_wake(job, wake);
        } else if !matches!(ran.outcome, Outcome::Failed(_)) {
            if let Some(j) = hold(&self.shared.book).jobs.get_mut(job) {
                j.period = None;
            }
        }
        if ran.retire {
            self.unmount(job);
        } else if ran.more {
            self.again.push((job.to_string(), "more".into()));
        }
        if ran.revalidate {
            let mut moved = Vec::new();
            for input in self.paths.keys().cloned().collect::<Vec<_>>() {
                self.on_path(&input, &mut moved);
            }
            self.again.extend(moved);
        }
        (ran.outcome, ran.said)
    }

    /// Drop a retired job's inputs and deadline; its body and book stay for the readers.
    fn unmount(&mut self, job: &str) {
        self.inbox.remove(job);
        self.pending_worker.remove(job);
        self.deferred_workers.retain(|(j, _)| j != job);
        self.again.retain(|(j, _)| j != job);
        if let Some(held) = self.held.as_mut() {
            held.retain(|(j, _)| j != job);
        }
        if let Some(at) = self.due.remove(job) {
            self.wheel.remove(&(at, job.to_string()));
        }
        let mut release_dirs: Vec<PathBuf> = Vec::new();
        for input in self.inputs_of.remove(job).unwrap_or_default() {
            let iid = input.id();
            let iid_str = iid.as_str();
            let last_subscriber = match self.by_input.get_mut(&iid) {
                Some(jobs) => {
                    jobs.retain(|j| j != job);
                    jobs.is_empty()
                }
                None => true,
            };
            if last_subscriber {
                self.by_input.remove(&iid);
            }
            {
                let mut book = hold(&self.shared.book);
                let remove_input = match book.inputs.get_mut(&iid) {
                    Some(ib) => {
                        ib.jobs.retain(|j| j != job);
                        ib.jobs.is_empty()
                    }
                    None => false,
                };
                if remove_input {
                    book.inputs.remove(&iid);
                }
            }
            if let Input::Ledger(p) | Input::LedgerFromEnd(p) = &input {
                self.tails.remove(&(job.to_string(), p.clone()));
            }
            if !last_subscriber {
                continue;
            }
            match &input {
                Input::File(path) | Input::Ledger(path) | Input::LedgerFromEnd(path) => {
                    self.keys.remove(&iid);
                    self.paths.remove(&iid);
                    if let Ok((dir, name)) = split(path) {
                        let key = (dir.clone(), name);
                        let remove_file = match self.files.get_mut(&key) {
                            Some(ids) => {
                                ids.retain(|i| i.as_str() != iid_str);
                                ids.is_empty()
                            }
                            None => false,
                        };
                        if remove_file {
                            self.files.remove(&key);
                        }
                        release_dirs.push(dir);
                    }
                }
                Input::Dir(dir) => {
                    let remove_dir = match self.dirs.get_mut(dir) {
                        Some(ids) => {
                            ids.retain(|i| i.as_str() != iid_str);
                            ids.is_empty()
                        }
                        None => false,
                    };
                    if remove_dir {
                        self.dirs.remove(dir);
                    }
                    release_dirs.push(dir.clone());
                }
                Input::Process(_) | Input::Pressure { .. } => {
                    self.tokens.retain(|_, v| v.as_str() != iid_str);
                }
                Input::Event(_) | Input::Job(_) => {}
            }
            let mut emptied_ancestors: Vec<PathBuf> = Vec::new();
            for (anc, entries) in &mut self.waiting {
                let before = entries.len();
                entries.retain(|(_, i)| i.as_str() != iid_str);
                if entries.len() != before && entries.is_empty() {
                    emptied_ancestors.push(anc.clone());
                }
            }
            for anc in emptied_ancestors {
                self.waiting.remove(&anc);
                release_dirs.push(anc);
            }
        }
        for dir in release_dirs {
            self.release(&dir);
        }
    }
}

/// What one run answered besides its outcome.
struct Ran {
    outcome: Outcome,
    wall: Duration,
    wake: Option<Wake>,
    retire: bool,
    more: bool,
    /// The run asked for the file inputs to be re-statted (`Ctx::revalidate`).
    revalidate: bool,
    /// The events the run emitted, as the ring holds them.
    said: Vec<Event>,
}

fn combine_spent(a: &Spent, b: &Spent) -> Spent {
    Spent {
        cpu: a.cpu + b.cpu,
        wall: a.wall + b.wall,
        read: match (a.read, b.read) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
    }
}

/// Run one offloaded job's body on its dedicated worker thread and hand the finished result back to `bones-clock`.
fn run_on_worker(
    shared: Arc<Shared>,
    cell: Cell,
    job: String,
    trigger: String,
    deltas: Vec<(PathBuf, Delta)>,
    heard: Vec<Event>,
    before: Before,
) {
    let mut ctx = Ctx {
        trigger: trigger.clone(),
        now: now_system_time(),
        deltas,
        heard,
        wake: None,
        retire: false,
        events: Vec::new(),
        more: None,
        revalidate: false,
        worker: None,
        reads: Vec::new(),
        parts: Vec::new(),
        cases_seen: 0,
        cases_acted: 0,
        case_window: None,
        job_budget_until: before.budget_until,
        live: shared.live.clone(),
    };
    if let Some(why) = before.left {
        ctx.more(why);
    }
    let mut arm = PassReadArm::enter();
    let (outcome, mut spent) = Spent::of(|| {
        fleetd_infra::dutyio::fold(&job, || match before.failed {
            Some(why) => Outcome::Failed(why),
            None => catch_unwind(AssertUnwindSafe(|| hold(&cell).run(&mut ctx)))
                .unwrap_or_else(|_| Outcome::Failed("the body panicked".into())),
        })
    });
    let deep_reads = arm.take();
    spent.read = match (before.tail_read, spent.read) {
        (Some(t), Some(b)) => Some(t.saturating_add(b)),
        (Some(t), None) => Some(t),
        (None, b) => b,
    };
    let mut reads = deep_reads;
    reads.append(&mut ctx.reads);
    let finished = WorkerFinished {
        job,
        trigger,
        outcome,
        worker_spent: spent,
        extra_worker: ctx.worker,
        wake: ctx.wake,
        retire: ctx.retire,
        more: ctx.more,
        revalidate: ctx.revalidate,
        events: ctx.events,
        reads,
        parts: ctx.parts,
        cases_seen: ctx.cases_seen,
        cases_acted: ctx.cases_acted,
        case_window: ctx.case_window,
        finished_at: now_system_time(),
    };
    let _ = shared.command(Command::WorkerDone(Box::new(finished)));
}

struct Before {
    failed: Option<String>,
    left: Option<String>,
    budget_until: Option<Instant>,
    /// Bytes read while tailing this job's `Input::Ledger*` deltas before its body ran, included in `cost.read`.
    tail_read: Option<u64>,
}

/// Run one job's body on the calling clock thread, under its job budget, and book the run: its trigger, outcome, cost
/// and events. The one clock and the look clock both run their jobs through here.
fn run_body(
    shared: &Shared,
    job: &str,
    trigger: String,
    deltas: Vec<(PathBuf, Delta)>,
    heard: Vec<Event>,
    before: Before,
) -> Ran {
    let cell = hold(&shared.bodies).get(job).cloned();
    let cap = shared.settings.ring_events;
    let Some(cell) = cell else {
        let mut book = hold(&shared.book);
        let outcome = match book.jobs.get_mut(job) {
            Some(j) => {
                let outcome = j.unbuilt();
                j.runs += 1;
                j.last = Some(Run {
                    at: now_system_time(),
                    trigger,
                    outcome: outcome.clone(),
                });
                book.runs += 1;
                outcome
            }
            None => Outcome::Unchanged,
        };
        return Ran { outcome, wall: Duration::ZERO, wake: None, retire: false, more: false, revalidate: false, said: Vec::new() };
    };
    hold(&shared.book).running.insert(job.to_string());
    let mut ctx = Ctx {
        trigger: trigger.clone(),
        now: now_system_time(),
        deltas,
        heard,
        wake: None,
        retire: false,
        events: Vec::new(),
        more: None,
        revalidate: false,
        worker: None,
        reads: Vec::new(),
        parts: Vec::new(),
        cases_seen: 0,
        cases_acted: 0,
        case_window: None,
        job_budget_until: before.budget_until,
        live: shared.live.clone(),
    };
    if let Some(why) = before.left {
        ctx.more(why);
    }
    let mut arm = PassReadArm::enter();
    let (outcome, mut spent) = Spent::of(|| match before.failed {
        Some(why) => Outcome::Failed(why),
        None => catch_unwind(AssertUnwindSafe(|| hold(&cell).run(&mut ctx)))
            .unwrap_or_else(|_| Outcome::Failed("the body panicked".into())),
    });
    let deep_reads = arm.take();
    spent.read = match (before.tail_read, spent.read) {
        (Some(t), Some(b)) => Some(t.saturating_add(b)),
        (Some(t), None) => Some(t),
        (None, b) => b,
    };
    let mut reads = deep_reads;
    reads.append(&mut ctx.reads);
    // The per-pass counter (batch 70): one record per pass of a timer or duty — its name, the bytes its thread read
    // during the pass, and the pass's milliseconds. Bounded: the oldest fall off the front.
    {
        let mut records = hold(&shared.pass_records);
        records.push_back(PassRecord {
            name: job.to_string(),
            read_bytes: spent.read,
            millis: spent.wall.as_secs_f64() * 1000.0,
            reads,
            parts: std::mem::take(&mut ctx.parts),
        });
        while records.len() > PASS_RECORDS_MAX {
            records.pop_front();
        }
    }
    let mut book = hold(&shared.book);
    let said: Vec<Event> = ctx.events.into_iter().map(|(etype, key, data, at)| book.emit_at(cap, etype, key, data, job, at)).collect();
    book.runs += 1;
    book.running.remove(job);
    if let Some(j) = book.jobs.get_mut(job) {
        let finished_at = now_system_time();
        j.runs += 1;
        j.last = Some(Run {
            at: finished_at,
            trigger,
            outcome: outcome.clone(),
        });
        j.record_cases(ctx.cases_seen, ctx.cases_acted, ctx.case_window, &outcome, finished_at);
        j.more = ctx.more.clone();
        j.cost.book(&spent);
        if let Some(worker) = &ctx.worker {
            j.worker.book(worker);
        }
        if ctx.retire {
            j.mounted = false;
            j.inputs.clear();
            j.due = None;
            j.period = None;
        }
    }
    drop(book);
    note_call(shared, job, spent.wall);
    shared.idle.notify_all();
    Ran {
        outcome,
        wall: spent.wall,
        wake: ctx.wake,
        retire: ctx.retire,
        more: ctx.more.is_some(),
        revalidate: ctx.revalidate,
        said,
    }
}

/// How many per-pass records the clock keeps: the newest `PASS_RECORDS_MAX` passes, oldest falling off the front.
const PASS_RECORDS_MAX: usize = 4096;

/// Maximum newly appended bytes [`JsonlCursor::any_relevant`] inspects in one delta check before
/// failing open and waking the job.
const JSONL_FILTER_MAX_BYTES: u64 = 256 * 1024;

/// Lightweight byte-offset cursor over an append-only JSONL ledger (e.g. `follow.jsonl` or `tasks.jsonl`),
/// used from [`Body::wants`] to skip `file:` wakes whose newly appended task rows cannot affect a consumer.
///
/// Fail-open by construction: unsynced state, file creation/truncation/rotation/inode change, unlocked
/// identical-length overwrite (new mtime/ctime), read error, burst above [`JSONL_FILTER_MAX_BYTES`], unlocked
/// incomplete trailing line, or any line that is not a valid JSON object carrying a non-empty string `"id"`
/// returns `true` so the job runs normally. An in-flight ledger append holding `<path>.lock` (e.g. a
/// concurrent `write(2)` split across a 4096 B page boundary by Linux `generic_perform_write`, or
/// `file_update_time` ahead of `i_size_write`) defers to its imminent `IN_CLOSE_WRITE` after checking all
/// complete lines ahead of it.
#[derive(Debug, Default)]
pub struct JsonlCursor {
    id: Option<(u64, u64)>,
    offset: u64,
    last_key: Option<StatKey>,
}

/// own-stamp: fold: StatKey is the identity as its own struct
fn meta_stat_key(m: &std::fs::Metadata) -> StatKey {
    StatKey {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
        ctime_ns: m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
    }
}

impl JsonlCursor {
    /// Snapshot `(dev, ino, size)` of `path` BEFORE a full read so any append landing during or after the read
    /// is inspected on the next `file:` wake (never skipped).
    pub fn sync(&mut self, path: &Path) {
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                self.id = Some((m.dev(), m.ino()));
                self.offset = m.size();
                self.last_key = None;
            }
            _ => {
                self.id = None;
                self.offset = 0;
                self.last_key = None;
            }
        }
    }

    /// Inspect only the bytes appended to `path` past the cursor. Returns `false` (skip the wake and advance the
    /// cursor) ONLY when the file strictly grew on the same inode with complete newline-terminated JSON objects
    /// carrying a non-empty string `"id"` and `relevant` returned `false` for every one of them — when the
    /// exact `StatKey` was already inspected and rejected on the immediately preceding coalesced event — or
    /// when a concurrent ledger writer holding `<path>.lock` is mid-`write(2)` (leaving a partial tail or
    /// same-size mtime bump whose `IN_CLOSE_WRITE` has not yet landed, after every preceding complete line
    /// proved unrelated).
    pub fn any_relevant(
        &mut self,
        path: &Path,
        relevant: impl Fn(&serde_json::Map<String, Value>) -> bool,
    ) -> bool {
        let Some(prev_id) = self.id else {
            return true;
        };
        let Ok(Some(mut cur_key)) = stat_key(path) else {
            return true;
        };
        if self.last_key == Some(cur_key) {
            return false;
        }
        if (cur_key.dev, cur_key.ino) != prev_id || cur_key.size < self.offset {
            return true;
        }
        if cur_key.size == self.offset {
            if fleetd_infra::fs::chain::lock_held(path) {
                self.last_key = None;
                return false;
            }
            let Ok(Some(rechecked)) = stat_key(path) else {
                return true;
            };
            if (rechecked.dev, rechecked.ino) != prev_id || rechecked.size <= self.offset {
                return true;
            }
            cur_key = rechecked;
        }
        if cur_key.size - self.offset > JSONL_FILTER_MAX_BYTES {
            return true;
        }
        // fail-open-allow: returning true wakes the job so its canonical reader surfaces UNKNOWN on any open error
        let Ok(mut file) = fleetd_infra::fs::open_no_follow(
            path,
            std::fs::OpenOptions::new().read(true),
            true,
        ) else {
            return true;
        };
        for _ in 0..4 {
            let Ok(opened) = file.metadata() else {
                return true;
            };
            if !opened.is_file() {
                return true;
            }
            let opened_key = meta_stat_key(&opened);
            if (opened_key.dev, opened_key.ino) != prev_id || opened_key.size < self.offset {
                return true;
            }
            if opened_key.size == self.offset {
                if fleetd_infra::fs::chain::lock_held(path) {
                    self.last_key = None;
                    return false;
                }
                return true;
            }
            let delta = opened_key.size - self.offset;
            if delta > JSONL_FILTER_MAX_BYTES {
                return true;
            }
            if file.seek(SeekFrom::Start(self.offset)).is_err() {
                return true;
            }
            let mut buf = Vec::with_capacity(delta as usize);
            if Read::by_ref(&mut file).take(delta).read_to_end(&mut buf).is_err() {
                return true;
            }
            if buf.len() as u64 != delta || buf.is_empty() {
                return true;
            }
            let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            for raw in buf[..complete].split(|b| *b == b'\n') {
                if raw.is_empty() {
                    continue;
                }
                let Ok(Value::Object(map)) = fleetd_infra::json::decode::<Value>(raw) else {
                    return true;
                };
                if !map.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                    return true;
                }
                if relevant(&map) {
                    return true;
                }
            }
            if complete == buf.len() {
                self.offset += delta;
                let after_key = file.metadata().ok().map(|m| meta_stat_key(&m));
                self.last_key = (after_key == Some(opened_key)).then_some(opened_key);
                return false;
            }
            // Mid-write page-boundary split (`generic_perform_write` updates `i_size` per 4096 B page):
            // advance only past the verified complete prefix, never past the partial tail.
            self.offset += complete as u64;
            self.last_key = None;
            let grew = |f: &std::fs::File| {
                f.metadata()
                    .ok()
                    .is_some_and(|m| m.is_file() && m.size() > opened_key.size)
            };
            if grew(&file) {
                continue;
            }
            if fleetd_infra::fs::chain::lock_held(path) {
                return false;
            }
            if grew(&file) {
                continue;
            }
            return true;
        }
        true
    }
}

pub const FILE_WATCH: &str = "timer:pass:file-watch";
/// How often the file-watch pass re-stats watched files for moves no inotify event reports.
pub(crate) const WATCH_REVALIDATE: Duration = Duration::from_secs(30);

struct FileWatch;

impl Body for FileWatch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.revalidate();
        ctx.wake_in(WATCH_REVALIDATE);
        Outcome::Unchanged
    }
}

/// The file-watch pass, mounted by the kernel itself on its own clock, first due one interval after start.
pub(crate) fn file_watch(every: Duration) -> Mount {
    let doc = "re-stats each watched file for a move no inotify event reports".into();
    Mount { inputs: Vec::new(), due_in: Some(every), at_start: false, doc, body: Box::new(FileWatch) }
}

/// What the one clock hands the look clock.
enum Look {
    /// Run this job now (an input it declared moved, or it was asked), its trigger named, with the events it was handed.
    Run(String, String, Vec<Event>),
    /// Hold this job's deadline.
    Arm(String, Wake),
    Stop,
}

struct LookClock {
    shared: Arc<Shared>,
    rx: mpsc::Receiver<Look>,
    wheel: BTreeSet<(Instant, String)>,
    due: HashMap<String, Instant>,
    /// Jobs that answered `more`, run again at this clock's next turn.
    again: Vec<String>,
}

impl LookClock {
    fn serve(&mut self) {
        loop {
            let wait = if self.again.is_empty() {
                self.wheel.first().map(|(at, _)| at.saturating_duration_since(Instant::now()))
            } else {
                Some(Duration::ZERO)
            };
            let first = match wait {
                Some(w) => match self.rx.recv_timeout(w) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                },
                None => match self.rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return,
                },
            };
            let mut runs: Vec<(String, String, Vec<Event>)> =
                std::mem::take(&mut self.again).into_iter().map(|j| (j, "more".into(), Vec::new())).collect();
            let handed: Vec<Look> = first.into_iter().chain(std::iter::from_fn(|| self.rx.try_recv().ok())).collect();
            for m in handed {
                match m {
                    Look::Stop => return,
                    Look::Arm(job, wake) => self.arm_wake(&job, wake),
                    Look::Run(job, trigger, heard) => runs.push((job, trigger, heard)),
                }
            }
            let now = Instant::now();
            while let Some((at, job)) = self.wheel.first().cloned() {
                if at > now {
                    break;
                }
                self.wheel.remove(&(at, job.clone()));
                self.due.remove(&job);
                if let Some(j) = hold(&self.shared.book).jobs.get_mut(&job) {
                    j.due = None;
                }
                runs.push((job, "deadline".into(), Vec::new()));
            }
            // A job handed twice this turn runs once, with every event either hand carried.
            let mut merged: Vec<(String, String, Vec<Event>)> = Vec::new();
            for (job, trigger, heard) in runs {
                match merged.iter_mut().find(|(j, _, _)| *j == job) {
                    Some((_, _, all)) => all.extend(heard),
                    None => merged.push((job, trigger, heard)),
                }
            }
            for (job, trigger, heard) in merged {
                self.run(&job, trigger, heard);
            }
        }
    }

    fn arm_wake(&mut self, job: &str, wake: Wake) {
        if let Some(old) = self.due.remove(job) {
            self.wheel.remove(&(old, job.to_string()));
        }
        let now_wall = now_system_time();
        let (after, period) = wake.resolve(now_wall);
        let at = add_instant(Instant::now(), after);
        self.wheel.insert((at, job.to_string()));
        self.due.insert(job.to_string(), at);
        if let Some(j) = hold(&self.shared.book).jobs.get_mut(job) {
            j.due = Some(add_system_time(now_wall, after));
            if let Some(period) = period {
                j.period = Some(period);
            }
        }
    }

    fn run(&mut self, job: &str, trigger: String, heard: Vec<Event>) {
        let ran = run_body(
            &self.shared,
            job,
            trigger,
            Vec::new(),
            heard,
            Before { failed: None, left: None, budget_until: None, tail_read: None },
        );
        if let Some(wake) = ran.wake {
            self.arm_wake(job, wake);
        } else if !matches!(ran.outcome, Outcome::Failed(_)) {
            if let Some(j) = hold(&self.shared.book).jobs.get_mut(job) {
                j.period = None;
            }
        }
        if ran.retire {
            if let Some(at) = self.due.remove(job) {
                self.wheel.remove(&(at, job.to_string()));
            }
            let _ = self.shared.command(Command::Retire(job.to_string()));
        } else if ran.more {
            self.again.push(job.to_string());
        }
        if !ran.said.is_empty() {
            let _ = self.shared.command(Command::Heard(ran.said));
        }
        if ran.outcome == Outcome::Changed {
            let _ = self.shared.command(Command::Changed(job.to_string()));
        }
    }
}

fn split(path: &Path) -> Result<(PathBuf, OsString), String> {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => {
            Ok((dir.to_path_buf(), name.to_os_string()))
        }
        _ => Err(format!(
            "{}: a watched file is named by its full path",
            path.display()
        )),
    }
}

/// A stale waker token (whose command was already drained on an earlier turn) or an empty wait
/// before any wheel deadline is not a real clock wakeup.
fn is_spurious_waker_turn(
    commands_empty: bool,
    dirty_empty: bool,
    signals: &[Signal],
    next_due: Option<Instant>,
    now: Instant,
) -> bool {
    commands_empty
        && dirty_empty
        && signals.iter().all(|s| matches!(s, Signal::Woken))
        && next_due.is_none_or(|at| at > now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window_shared(root: &Path, release: &str) -> Arc<Shared> {
        let settings = Settings::defaults();
        Arc::new(Shared {
            settings: settings.clone(),
            live: crate::settings::Live::new(root, &settings),
            book: Mutex::new(Book {
                jobs: BTreeMap::new(),
                inputs: BTreeMap::new(),
                ring: VecDeque::new(),
                seq: 0,
                wakeups: 0,
                runs: 0,
                clock_tid: None,
                started: Instant::now(),
                rested_at: Instant::now(),
                rest_cpu_from: None,
                error: None,
                running: BTreeSet::new(),
            }),
            idle: Condvar::new(),
            bodies: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            waker: Waiter::new(4096).unwrap().waker(),
            pass_records: Mutex::new(VecDeque::new()),
            release: release.to_string(),
            release_windows: Mutex::new(BTreeMap::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[test]
    fn eleven_calls_write_one_line_and_ten_write_none() {
        let root = std::env::temp_dir().join(format!("g5-window-17918-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = window_shared(&root, "b039ed6634ff47648804fc425b815e97aca6798a");
        for _ in 0..10 {
            note_call(&shared, "timer:kernel:tick:stack-fab", Duration::from_millis(100));
        }
        assert!(
            read_release_lines(&root, "timer:kernel:tick:stack-fab", 12).is_empty(),
            "ten calls must write no line"
        );
        note_call(&shared, "timer:kernel:tick:stack-fab", Duration::from_millis(100));
        let lines = read_release_lines(&root, "timer:kernel:tick:stack-fab", 12);
        assert_eq!(lines.len(), 1, "the eleventh call writes one line");
        assert_eq!(lines[0].release, "b039ed6634ff47648804fc425b815e97aca6798a");
        assert_eq!(lines[0].job, "timer:kernel:tick:stack-fab");
        // Calls 2 to 11 are ten calls of 100 ms; the mean is 100.0, the first call apart.
        assert!((lines[0].mean_ms - 100.0).abs() < 0.001, "mean of calls 2 to 11: {}", lines[0].mean_ms);
        // A twelfth call writes nothing more: the window is written once.
        note_call(&shared, "timer:kernel:tick:stack-fab", Duration::from_millis(100));
        assert_eq!(read_release_lines(&root, "timer:kernel:tick:stack-fab", 12).len(), 1, "one line per job and release");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_release_writes_a_second_line() {
        let root = std::env::temp_dir().join(format!("g5-window-17918b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let job = "timer:kernel:tick:stack-fab";
        let shared_a = window_shared(&root, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        for _ in 0..11 {
            note_call(&shared_a, job, Duration::from_millis(100));
        }
        let shared_b = window_shared(&root, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        for _ in 0..11 {
            note_call(&shared_b, job, Duration::from_millis(200));
        }
        let lines = read_release_lines(&root, job, 12);
        assert_eq!(lines.len(), 2, "two releases, two lines");
        let releases: Vec<&str> = lines.iter().map(|l| l.release.as_str()).collect();
        assert!(releases.contains(&"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), "{releases:?}");
        assert!(releases.contains(&"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"), "{releases:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_file_reads_as_empty_and_is_written_anew() {
        let root = std::env::temp_dir().join(format!("g5-window-17918c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let job = "timer:kernel:tick:stack-fab";
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(releases_file(&root), b"{not json at all\n").unwrap();
        assert!(read_release_lines(&root, job, 12).is_empty(), "a broken file reads as empty");
        let shared = window_shared(&root, "cccccccccccccccccccccccccccccccccccccccc");
        for _ in 0..11 {
            note_call(&shared, job, Duration::from_millis(100));
        }
        let lines = read_release_lines(&root, job, 12);
        assert_eq!(lines.len(), 1, "the broken file is written anew");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unmount_clears_inbox_for_retired_job() {
        let waiter = Waiter::new(4096).unwrap();
        let shared = Arc::new(Shared {
            settings: Settings::defaults(),
            live: crate::settings::Live::new(Path::new("/nonexistent"), &Settings::defaults()),
            book: Mutex::new(Book {
                jobs: BTreeMap::new(),
                inputs: BTreeMap::new(),
                ring: VecDeque::new(),
                seq: 0,
                wakeups: 0,
                runs: 0,
                clock_tid: None,
                started: Instant::now(),
                rested_at: Instant::now(),
                rest_cpu_from: None,
                error: None,
                running: BTreeSet::new(),
            }),
            idle: Condvar::new(),
            bodies: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            waker: waiter.waker(),
            pass_records: Mutex::new(VecDeque::new()),
            release: String::new(),
            release_windows: Mutex::new(BTreeMap::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
        });
        let mut clock = Clock {
            shared,
            waiter,
            files: HashMap::new(),
            dirs: HashMap::new(),
            keys: HashMap::new(),
            paths: HashMap::new(),
            tails: HashMap::new(),
            by_input: HashMap::new(),
            tokens: HashMap::new(),
            next_token: 0,
            wheel: BTreeSet::new(),
            due: HashMap::new(),
            inputs_of: HashMap::new(),
            again: Vec::new(),
            inbox: HashMap::new(),
            looked: HashSet::new(),
            look: None,
            static_offload: HashSet::new(),
            in_flight: HashMap::new(),
            pending_worker: HashMap::new(),
            waiting: HashMap::new(),
            held: None,
            start_pass_workers: None,
            deferred_workers: VecDeque::new(),
        };
        let ev = Event {
            seq: 1,
            at: now_system_time(),
            etype: "land.pushed".into(),
            key: "k".into(),
            data: Value::Null,
            source: "src".into(),
        };
        clock.inbox.insert("job:retired".into(), vec![ev]);
        clock.unmount("job:retired");
        assert!(
            !clock.inbox.contains_key("job:retired"),
            "unmount leaked queued inbox events for retired job"
        );
    }

    #[test]
    fn unmount_releases_unshared_watches_maps_and_book_inputs_while_preserving_shared() {
        let root = std::env::temp_dir().join(format!("g5-clock-unmount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_a = root.join("dir_a");
        let dir_b = root.join("dir_b");
        let dir_shared = root.join("dir_shared");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_shared).unwrap();

        let waiter = Waiter::new(4096).unwrap();
        let mut jobs = BTreeMap::new();
        for name in ["job:solo", "job:shared1", "job:shared2"] {
            jobs.insert(
                name.to_string(),
                JobBook {
                    duty: None,
                    kind: "test".into(),
                    doc: String::new(),
                    mounted: true,
                    ledgered: false,
                    inputs: Vec::new(),
                    runs: 0,
                    last: None,
                    last_act: None,
                    cases_seen: 0,
                    cases_acted: 0,
                    unacted_cases: 0,
                    unacted_detail: None,
                    cost: Cost::default(),
                    worker: Cost::default(),
                    due: None,
                    period: None,
                    mounted_at: None,
                    queryable: false,
                    look: false,
                    offload: false,
                    more: None,
                    no_body: None,
                },
            );
        }
        let shared = Arc::new(Shared {
            settings: Settings::defaults(),
            live: crate::settings::Live::new(Path::new("/nonexistent"), &Settings::defaults()),
            book: Mutex::new(Book {
                jobs,
                inputs: BTreeMap::new(),
                ring: VecDeque::new(),
                seq: 0,
                wakeups: 0,
                runs: 0,
                clock_tid: None,
                started: Instant::now(),
                rested_at: Instant::now(),
                rest_cpu_from: None,
                error: None,
                running: BTreeSet::new(),
            }),
            idle: Condvar::new(),
            bodies: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            waker: waiter.waker(),
            pass_records: Mutex::new(VecDeque::new()),
            release: String::new(),
            release_windows: Mutex::new(BTreeMap::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
        });
        let mut clock = Clock {
            shared: Arc::clone(&shared),
            waiter,
            files: HashMap::new(),
            dirs: HashMap::new(),
            keys: HashMap::new(),
            paths: HashMap::new(),
            tails: HashMap::new(),
            by_input: HashMap::new(),
            tokens: HashMap::new(),
            next_token: 0,
            wheel: BTreeSet::new(),
            due: HashMap::new(),
            inputs_of: HashMap::new(),
            again: Vec::new(),
            inbox: HashMap::new(),
            looked: HashSet::new(),
            look: None,
            static_offload: HashSet::new(),
            in_flight: HashMap::new(),
            pending_worker: HashMap::new(),
            waiting: HashMap::new(),
            held: Some(vec![("job:solo".into(), "start".into())]),
            start_pass_workers: None,
            deferred_workers: VecDeque::new(),
        };

        let solo_file = dir_a.join("solo.txt");
        let missing_file = dir_b.join("missing/sub/file.txt");
        let shared_file = dir_shared.join("common.txt");
        let sibling_file = dir_shared.join("sibling.txt");
        clock
            .mount(
                "job:solo",
                vec![
                    Input::File(solo_file.clone()),
                    Input::Dir(dir_a.clone()),
                    Input::File(missing_file.clone()),
                ],
                None,
            )
            .unwrap();
        clock
            .mount("job:shared1", vec![Input::File(shared_file.clone())], None)
            .unwrap();
        clock
            .mount(
                "job:shared2",
                vec![Input::File(shared_file.clone()), Input::File(sibling_file.clone())],
                None,
            )
            .unwrap();
        assert_eq!(clock.waiter.watch_count(), 3, "dir_a, dir_b (ancestor), dir_shared");

        // Unmounting job:solo releases dir_a, dir_b ancestor wait, held entry, and all solo maps.
        clock.unmount("job:solo");
        assert_eq!(clock.waiter.watch_count(), 1, "only dir_shared must stay watched");
        assert!(clock.waiting.is_empty(), "waiting ancestor must be cleared");
        assert!(clock.dirs.is_empty(), "solo dir subscription must be removed");
        assert!(clock.held.as_ref().is_some_and(Vec::is_empty), "held entry must be dropped");
        assert!(!clock.paths.contains_key(&Input::File(solo_file.clone()).id()));
        assert!(!clock.keys.contains_key(&Input::File(solo_file.clone()).id()));
        assert!(!clock.by_input.contains_key(&Input::File(solo_file.clone()).id()));
        assert!(!hold(&shared.book).inputs.contains_key(&Input::File(solo_file).id()));
        assert!(!hold(&shared.book).inputs.contains_key(&Input::File(missing_file).id()));

        // Unmounting job:shared1 keeps shared_file and dir_shared alive for job:shared2.
        clock.unmount("job:shared1");
        assert_eq!(clock.waiter.watch_count(), 1);
        assert!(clock.paths.contains_key(&Input::File(shared_file.clone()).id()));
        assert_eq!(
            hold(&shared.book).inputs.get(&Input::File(shared_file.clone()).id()).map(|i| i.jobs.clone()),
            Some(vec!["job:shared2".to_string()])
        );

        // Unmounting job:shared2 frees every remaining map entry and releases dir_shared.
        clock.unmount("job:shared2");
        assert_eq!(clock.waiter.watch_count(), 0);
        assert!(clock.files.is_empty());
        assert!(clock.keys.is_empty());
        assert!(clock.paths.is_empty());
        assert!(clock.by_input.is_empty());
        assert!(hold(&shared.book).inputs.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn spurious_waker_turn_skips_stale_woken_and_keeps_real_signals() {
        let now = Instant::now();
        let future = Some(now + Duration::from_secs(30));
        assert!(is_spurious_waker_turn(true, true, &[Signal::Woken], future, now));
        assert!(is_spurious_waker_turn(true, true, &[], None, now));
        assert!(!is_spurious_waker_turn(false, true, &[Signal::Woken], future, now));
        assert!(!is_spurious_waker_turn(true, false, &[Signal::Woken], future, now));
        assert!(!is_spurious_waker_turn(
            true,
            true,
            &[Signal::Dir { dir: PathBuf::from("watched"), name: None, settled: false }],
            future,
            now,
        ));
        assert!(!is_spurious_waker_turn(true, true, &[], Some(now), now));
        let at = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
        assert_eq!(Wake::On(Duration::from_secs(60)).resolve(at(3612)), (Duration::from_secs(48), Some(Duration::from_secs(60))));
        assert_eq!(Wake::On(Duration::from_secs(60)).resolve(at(3640)), (Duration::from_secs(80), Some(Duration::from_secs(80))));
        assert_eq!(Wake::On(Duration::from_secs(60)).resolve(at(3665)), (Duration::from_secs(55), Some(Duration::from_secs(60))));
        assert_eq!(Wake::On(Duration::ZERO).resolve(at(3612)), (Duration::ZERO, None));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn body_when_idle_and_arm_do_not_panic_on_overflowing_duration() {
        let waiter = Waiter::new(4096).unwrap();
        let shared = Arc::new(Shared {
            settings: Settings::defaults(),
            live: crate::settings::Live::new(Path::new("/nonexistent"), &Settings::defaults()),
            book: Mutex::new(Book {
                jobs: BTreeMap::new(),
                inputs: BTreeMap::new(),
                ring: VecDeque::new(),
                seq: 0,
                wakeups: 0,
                runs: 0,
                clock_tid: None,
                started: Instant::now(),
                rested_at: Instant::now(),
                rest_cpu_from: None,
                error: None,
                running: BTreeSet::new(),
            }),
            idle: Condvar::new(),
            bodies: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            waker: waiter.waker(),
            pass_records: Mutex::new(VecDeque::new()),
            release: String::new(),
            release_windows: Mutex::new(BTreeMap::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
        });
        assert!(shared.body_when_idle("job:missing", Duration::MAX).is_some());

        let mut clock = Clock {
            shared: Arc::clone(&shared),
            waiter,
            files: HashMap::new(),
            dirs: HashMap::new(),
            keys: HashMap::new(),
            paths: HashMap::new(),
            tails: HashMap::new(),
            by_input: HashMap::new(),
            tokens: HashMap::new(),
            next_token: 0,
            wheel: BTreeSet::new(),
            due: HashMap::new(),
            inputs_of: HashMap::new(),
            again: Vec::new(),
            inbox: HashMap::new(),
            looked: HashSet::new(),
            look: None,
            static_offload: HashSet::new(),
            in_flight: HashMap::new(),
            pending_worker: HashMap::new(),
            waiting: HashMap::new(),
            held: None,
            start_pass_workers: None,
            deferred_workers: VecDeque::new(),
        };
        clock.arm_wake("job:huge", Wake::In(Duration::MAX));
        assert!(clock.due.contains_key("job:huge"));

        let (_tx, rx) = mpsc::channel();
        let mut look = LookClock {
            shared,
            rx,
            wheel: BTreeSet::new(),
            due: HashMap::new(),
            again: Vec::new(),
        };
        look.arm_wake("job:look-huge", Wake::In(Duration::MAX));
        assert!(look.due.contains_key("job:look-huge"));
    }

    #[test]
    fn jsonl_cursor_skips_unrelated_appends_and_fails_open_on_non_appends_and_sentinels() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("g5-jcursor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        std::fs::write(&path, "{\"id\":\"task/1\",\"refs\":[]}\n").unwrap();

        let mut cur = JsonlCursor::default();
        // Unsynced cursor always fails open.
        assert!(cur.any_relevant(&path, |_| false));

        cur.sync(&path);
        // Appending unrelated valid task rows returns false and advances offset.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"id\":\"task/2\",\"refs\":[]}\n{\"id\":\"task/3\",\"refs\":[\"other\"]}\n").unwrap();
        }
        assert!(!cur.any_relevant(&path, |m| {
            m.get("refs").and_then(Value::as_array).is_some_and(|a| a.iter().any(|r| r == "match"))
        }));
        // Coalesced repeat check with identical StatKey still returns false.
        assert!(!cur.any_relevant(&path, |_| true));

        // Appending a matching row returns true.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"id\":\"task/4\",\"refs\":[\"match\"]}\n").unwrap();
        }
        assert!(cur.any_relevant(&path, |m| {
            m.get("refs").and_then(Value::as_array).is_some_and(|a| a.iter().any(|r| r == "match"))
        }));
        cur.sync(&path);

        // Sentinel line without "id" (e.g. "{}\n" in bnw tests) fails open.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{}\n").unwrap();
        }
        assert!(cur.any_relevant(&path, |_| false));
        cur.sync(&path);

        // Partial line without trailing newline fails open.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"id\":\"task/5\"}").unwrap();
        }
        assert!(cur.any_relevant(&path, |_| false));

        // Truncation / rewrite fails open.
        std::fs::write(&path, "start\n").unwrap();
        assert!(cur.any_relevant(&path, |_| false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jsonl_cursor_defers_inflight_locked_page_split_and_wakes_on_relevant_completion() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("g5-jcursor-split-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        let lock_path = dir.join("follow.jsonl.lock");
        std::fs::write(&path, "{\"id\":\"task/1\",\"refs\":[]}\n").unwrap();

        let is_match = |m: &serde_json::Map<String, Value>| {
            m.get("refs")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|r| r == "match"))
        };

        let mut cur = JsonlCursor::default();
        cur.sync(&path);

        // 1. Writer holds <path>.lock and exposes a complete unrelated line plus an in-flight
        //    partial line (simulating Linux generic_perform_write between 4096 B pages).
        let guard = fleetd_infra::fs::LockGuard::try_exclusive(&lock_path).unwrap();
        let prefix = b"{\"id\":\"task/2\",\"refs\":[]}\n";
        let partial = b"{\"id\":\"task/3\",\"refs\":[\"mat";
        let rest = b"ch\"]}\n";
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(prefix).unwrap();
            f.write_all(partial).unwrap();
        }
        let expected_offset = cur.offset + prefix.len() as u64;
        assert!(
            !cur.any_relevant(&path, is_match),
            "in-flight locked page-split tail must defer instead of waking spuriously"
        );
        assert_eq!(
            cur.offset, expected_offset,
            "cursor must advance only past the verified complete prefix, not the partial tail"
        );

        // 2. While the writer still holds the lock, a same-size re-check with no cached last_key
        //    (e.g. file_update_time ahead of i_size_write) also defers.
        cur.sync(&path);
        assert!(!cur.any_relevant(&path, is_match));

        // 3. Rewind cursor to before the partial tail, finish the write, release the lock:
        //    the completed relevant row MUST wake immediately.
        cur.offset = expected_offset;
        cur.last_key = None;
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(rest).unwrap();
        }
        drop(guard);
        assert!(
            cur.any_relevant(&path, is_match),
            "completed relevant row after deferred page split must wake"
        );
        cur.sync(&path);

        // 4. A relevant complete row followed by an in-flight locked partial tail MUST wake immediately.
        let guard = fleetd_infra::fs::LockGuard::try_exclusive(&lock_path).unwrap();
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"id\":\"task/4\",\"refs\":[\"match\"]}\n{\"id\":\"task/5\",\"re").unwrap();
        }
        assert!(
            cur.any_relevant(&path, is_match),
            "relevant complete row before locked partial tail must wake immediately"
        );
        drop(guard);

        // 5. Same-size unlocked check with no cached last_key still fails open.
        cur.sync(&path);
        assert!(
            cur.any_relevant(&path, |_| false),
            "unlocked same-size stat mismatch must fail open"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
