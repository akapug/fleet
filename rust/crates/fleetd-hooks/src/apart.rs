//! A worker whose script world runs on a thread of its own, so the host can stop waiting for it.
//!
//! The engine polls its budget on loop back-edges and calls, but a built-in (e.g. a large string search)
//! does not poll. Here the caller waits for each rule's answer only until the rule's thread has run its
//! budget plus a grace (`wall_us + grace_us`), read on that thread's CPU clock. Past that, the rule
//! answers `CannotDecide(Fault::Wall)` (`OVERRAN`), the thread is abandoned to finish on its own and
//! never handed another call, and the rest of the chain runs on a new thread. A thread frozen by a CPU throttle
//! is waited for up to `frozen_max` (`FROZEN_MAX`) past the budget before being abandoned (`FROZEN`).
//!
//! Each abandoned thread holds its `Arc<()>` liveness token until it exits; the tracker retains `Weak<()>`
//! tokens and refuses new threads once `abandoned_running() + settling >= max_abandoned`, recovering the slot
//! automatically when an abandoned thread exits.
//!
//! LAZY RECLAIM AT THE CALL'S CAP. QuickJS's interrupt stops a polling rule `js_interrupt_lead_ms` (5 ms) ahead of
//! [`call_cap`], but a worker the scheduler holds off its CPU after the interrupt hands its answer up a few ms past
//! the cap. The caller answers LATE at the cap as before (the hook's latency is unchanged), but the lane keeps that
//! thread SETTLING ([`Settling`]) instead of abandoning it: the lane's next use, any lane acquire, and
//! [`ApartEngine::stats`] look whether it handed itself back, and reuse it if so; only a thread still out at its
//! settle deadline (`cap + hooks.rulehost.cap_settle_ms`) is abandoned. While it settles it counts toward
//! `max_abandoned`, so the bound on threads never loosens.
//!
//! [`CpuClock`] defaults to [`ProcClock`] for each reading. Tests can override CPU time or wall time independently
//! and hold the caller between handing a job over and its next read.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::host::{Compiled, Engine, FactHost, Fault, Hold, Json, RuleVerdict, ScriptOutcome};
use crate::quickjs::{FactProvider, QuickJsLimits};
use crate::Call;

/// Default number of concurrent `Apart` rule-execution lanes in [`ApartEngine`].
pub const DEFAULT_POOL_SIZE: usize = 8;
/// Idle TTL for pooled rule worker threads (10 min): burst lanes untouched for 10 minutes exit and
/// drop their thread-local QuickJS runtimes while the hot LIFO lane stays warm.
const WORKER_IDLE_TTL: Duration = fleetd_infra::filecache::DEFAULT_IDLE_TTL;
/// Settings key configuring [`ApartEngine`] concurrency (`hooks.rulehost.pool_size`).
pub const POOL_SIZE_KEY: &str = "hooks.rulehost.pool_size";

/// How long past its budget's own length the caller waits for a rule whose thread has not run the
/// budget out (frozen, not running) before abandoning that thread anyway. Every live call carries
/// a `call_cap` deadline that still bounds the wait (`until` clamps to `cap`), and CPU overruns
/// still abandon at `wall_us + grace_us`; 5 s gives a cold worker thread waiting on OS CPU
/// contention under heavy load headroom instead of abandoning it at 1 s mid-setup.
pub const FROZEN_MAX: Duration = Duration::from_secs(5);

/// The answer for a rule whose thread ran its budget and the grace without answering.
pub const OVERRAN: &str =
    "stopped: past its wall budget and the grace after it, inside the engine; its thread was abandoned";

/// The answer for a rule whose thread was frozen past `FROZEN_MAX`, its budget not yet run.
pub const FROZEN: &str =
    "stopped: its thread did not run for too long, its budget not yet spent; its thread was abandoned";

/// The byte figure is the serialized size of the fact answers the engine handed the script where it counts them
/// ([`Engine::fact_answer_bytes`], quickjs sums each answer's JSON length), else the storage bytes the reads pulled
/// (rchar — a rule total the caller keeps past each wake's drain of `read_bytes`). `spent` is None where the CPU
/// clock cannot be read; the reads are the rule's own, reset when it began.
fn wall_parts(spent: Option<Duration>, read_wall: Duration, read_cpu: Duration, answers: Option<u64>, pulled: u64) -> String {
    fn ms(d: Duration) -> String {
        let text = format!("{:.1}", d.as_secs_f64() * 1000.0);
        text.strip_suffix(".0").unwrap_or(&text).to_string()
    }
    fn bytes(n: u64) -> String {
        if n >= 1024 { format!("{}KB", n / 1024) } else { format!("{n}B") }
    }
    let spent = spent.map(|s| format!("spent {}ms cpu; ", ms(s))).unwrap_or_default();
    let bytes = match answers {
        Some(n) => format!("fact answers {}", bytes(n)),
        None => format!("pulled {}", bytes(pulled)),
    };
    format!(" ({spent}fact reads {}ms cpu / {}ms wall; {bytes})", ms(read_cpu), ms(read_wall))
}

/// The answer for a call whose deadline came before any of the pool's lanes was free.
pub const NO_LANE: &str = "stopped: the call's deadline came before a rule lane was free";

/// The head of every answer the call's own deadline gives ([`call_cap`]): a rule the deadline stopped, a rule it left
/// unrun, a call that found no lane free before it. The duty names the first such answer in its `hook_deadline` refusal.
pub const LATE: &str = "stopped: the call's deadline came";

/// What the call's deadline leaves for rendering the answer and writing it back: a chain stops this far ahead of it.
const ANSWER_HEADROOM: Duration = Duration::from_millis(15);

thread_local! {
    /// The CPU the rule worker threads ran for the rules this thread waited on, since [`take_worker_cpu`] last read it.
    static WORKER_CPU: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    static WORKER_READ_BYTES: Cell<u64> = const { Cell::new(0) };
}

pub fn take_worker_cpu() -> Duration {
    WORKER_CPU.with(|spent| spent.replace(Duration::ZERO))
}

fn note_worker_cpu(ran: Duration) {
    WORKER_CPU.with(|spent| spent.set(spent.get().saturating_add(ran)));
}

pub fn take_worker_read_bytes() -> u64 {
    WORKER_READ_BYTES.with(|bytes| bytes.replace(0))
}

fn note_worker_read_bytes(bytes: u64) {
    WORKER_READ_BYTES.with(|b| b.set(b.get().saturating_add(bytes)));
}

/// The CPU clocks [`Apart`] charges a call by: a thread's own, and a worker's as its caller reads it.
pub trait CpuClock: Send + Sync {
    /// The calling thread's id, by which its caller reads it ([`Self::of`]).
    fn thread_id(&self) -> Option<u32> {
        ProcClock.thread_id()
    }
    /// CPU the calling thread has run (a worker reads it around every rule and fact read).
    fn own(&self) -> Option<Duration> {
        ProcClock.own()
    }
    /// CPU thread `tid` of this process has run.
    fn of(&self, tid: u32) -> Option<Duration> {
        ProcClock.of(tid)
    }
    /// Monotonic wall clock for `call_cap` and `cap_settle` bounds.
    fn wall_now(&self) -> Instant {
        ProcClock.wall_now()
    }
    /// On the caller's thread, once a job is handed to its worker and before the caller reads anything again. The
    /// kernel's clock does nothing here; a test holds the caller here until the worker has run.
    fn handed_over(&self) {}
}

/// The worker reads its own CPU without opening a file; its caller reads schedstat by thread id.
/// Both use the same monotonic wall clock for deadlines.
pub struct ProcClock;

impl CpuClock for ProcClock {
    fn thread_id(&self) -> Option<u32> {
        fleetd_infra::proc::thread_id()
    }

    fn own(&self) -> Option<Duration> {
        fleetd_infra::time::thread_cpu()
    }

    fn of(&self, tid: u32) -> Option<Duration> {
        fleetd_infra::proc::task_cpu(tid)
    }

    fn wall_now(&self) -> Instant {
        Instant::now()
    }
}

/// Bounds governing [`Apart`] worker thread abandonment and saturation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApartLimits {
    /// CPU time one rule may run, in microseconds (`hooks.rulehost.wall_budget_us`).
    pub wall_us: u64,
    /// A settle pack's CPU wall ([`QuickJsLimits::settle_wall_us`]).
    pub settle_wall_us: u64,
    /// Grace past `wall_us` before abandoning the worker thread, in microseconds (default 20,000 us).
    pub grace_us: u64,
    /// Maximum still-running abandoned threads before refusing new threads (default 4).
    pub max_abandoned: u64,
    /// Script stack limit used to size the worker's native thread stack (default 256 KiB).
    pub stack_bytes: usize,
    /// Maximum wall wait past budget when the worker thread is frozen (not spending CPU).
    pub frozen_max: Duration,
    /// How long past [`call_cap`] a lane keeps a thread it stopped waiting for SETTLING before abandoning it
    /// ([`QuickJsLimits::cap_settle_ms`], `hooks.rulehost.cap_settle_ms`). Zero abandons at the cap (the rollback).
    pub cap_settle: Duration,
}

impl Default for ApartLimits {
    fn default() -> Self {
        Self::from(QuickJsLimits::default())
    }
}

impl From<QuickJsLimits> for ApartLimits {
    fn from(limits: QuickJsLimits) -> Self {
        Self {
            wall_us: limits.wall_us,
            settle_wall_us: limits.settle_wall_us,
            grace_us: limits.grace_us,
            max_abandoned: limits.max_abandoned,
            stack_bytes: limits.stack_bytes,
            frozen_max: FROZEN_MAX,
            cap_settle: Duration::from_millis(limits.cap_settle_ms),
        }
    }
}

impl ApartLimits {
    pub fn from_settings(lookup: &dyn Fn(&str) -> Option<Value>) -> Self {
        Self::from(QuickJsLimits::from_settings(lookup))
    }

    /// Total CPU time (`wall_us + grace_us`) before a running worker thread is abandoned.
    pub fn budget(&self) -> Duration {
        Duration::from_micros(self.wall_us.saturating_add(self.grace_us))
    }

    /// [`Self::budget`] for one rule: a settle pack's runs past its own wall.
    pub fn budget_for(&self, descriptor: &crate::host::Descriptor) -> Duration {
        let wall = if descriptor.phase == "settle" { self.settle_wall_us.max(self.wall_us) } else { self.wall_us };
        Duration::from_micros(wall.saturating_add(self.grace_us))
    }
}

/// Snapshot of [`ApartTracker`] counters exposed to `hook.stats` and callers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApartStats {
    pub abandoned_total: u64,
    pub abandoned_running: usize,
    pub rejected_total: u64,
    pub threads_made: u64,
    /// Threads a lane stopped waiting for at a call's cap and keeps until they hand themselves back or their settle
    /// deadline passes ([`Settling`]); they count toward `max_abandoned`.
    pub settling: usize,
    /// Settling threads that handed themselves back in time and were reused, never counted abandoned.
    pub reclaimed_total: u64,
    /// Chains that asked the pool for a lane, those that found none idle and waited, and the wait: summed and its
    /// largest, in microseconds. A call's wait for a lane is in its event's wall and in no rung's.
    pub lane_asks: u64,
    pub lane_waited: u64,
    pub lane_wait_us: u64,
    pub lane_wait_max_us: u64,
}

/// Shared tracker of abandoned worker threads and lifetime counters.
///
/// Each worker thread holds one `Arc<()>` token until it exits; the tracker stores `Weak<()>`
/// references so exited threads are pruned automatically without manual decrements.
#[derive(Default)]
pub struct ApartTracker {
    running: Mutex<Vec<Weak<()>>>,
    abandoned_total: AtomicU64,
    rejected_total: AtomicU64,
    threads_made: AtomicU64,
    settling: AtomicUsize,
    reclaimed_total: AtomicU64,
    lane_asks: AtomicU64,
    lane_waited: AtomicU64,
    lane_wait_us: AtomicU64,
    lane_wait_max_us: AtomicU64,
}

impl ApartTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of abandoned worker threads still alive.
    pub fn abandoned_running(&self) -> usize {
        let mut held = self.running.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|token| token.strong_count() > 0);
        held.len()
    }

    /// Record a newly abandoned thread's liveness token.
    pub fn abandon(&self, token: Weak<()>) {
        let mut held = self.running.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|t| t.strong_count() > 0);
        held.push(token);
        self.abandoned_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Threads held out of new work: abandoned ones still alive and settling ones ([`Settling`]), the count
    /// `max_abandoned` bounds.
    pub fn held_out(&self) -> usize {
        self.abandoned_running() + self.settling.load(Ordering::Acquire)
    }

    /// A lane parked a thread at a call's cap ([`Settling`]).
    fn settle(&self) {
        self.settling.fetch_add(1, Ordering::AcqRel);
    }

    /// A settling thread handed itself back and is reused.
    fn reclaim(&self) {
        self.settling.fetch_sub(1, Ordering::AcqRel);
        self.reclaimed_total.fetch_add(1, Ordering::Relaxed);
    }

    /// A settling thread ended by itself (its channel closed): neither reused nor running.
    fn unsettle(&self) {
        self.settling.fetch_sub(1, Ordering::AcqRel);
    }

    /// A settling thread did not hand itself back by its settle deadline: abandoned.
    fn abandon_settled(&self, token: Weak<()>) {
        self.abandon(token);
        self.settling.fetch_sub(1, Ordering::AcqRel);
    }

    pub fn note_rejected(&self) {
        self.rejected_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_thread_made(&self) {
        self.threads_made.fetch_add(1, Ordering::Relaxed);
    }

    /// One ask of the pool for a lane: whether no lane was idle, and how long the ask took to be answered.
    fn note_lane(&self, waited: bool, took: Duration) {
        let us = took.as_micros().min(u64::MAX as u128) as u64;
        self.lane_asks.fetch_add(1, Ordering::Relaxed);
        if waited {
            self.lane_waited.fetch_add(1, Ordering::Relaxed);
            self.lane_wait_us.fetch_add(us, Ordering::Relaxed);
            self.lane_wait_max_us.fetch_max(us, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> ApartStats {
        ApartStats {
            abandoned_total: self.abandoned_total.load(Ordering::Relaxed),
            abandoned_running: self.abandoned_running(),
            rejected_total: self.rejected_total.load(Ordering::Relaxed),
            threads_made: self.threads_made.load(Ordering::Relaxed),
            settling: self.settling.load(Ordering::Acquire),
            reclaimed_total: self.reclaimed_total.load(Ordering::Relaxed),
            lane_asks: self.lane_asks.load(Ordering::Relaxed),
            lane_waited: self.lane_waited.load(Ordering::Relaxed),
            lane_wait_us: self.lane_wait_us.load(Ordering::Relaxed),
            lane_wait_max_us: self.lane_wait_max_us.load(Ordering::Relaxed),
        }
    }
}

/// One hook call's selected chain, in order, with the call's fact host when it is lent ([`Facts::Owned`]).
struct Job {
    rules: Vec<Compiled>,
    call: Call,
    facts: Option<Box<dyn FactHost>>,
    hold: Hold,
}

enum Down {
    Run(Box<Job>),
    /// The caller's word after a held answer: go on to the next rule (true) or end the chain here (false).
    Resume(bool),
}

enum Up {
    Ask {
        name: String,
        args: Json,
        reply: SyncSender<Result<Json, String>>,
    },
    /// The worker holds after its last answer ([`Hold`]) and waits for the caller's word ([`Down::Resume`]).
    Held,
    /// The run ended (every rule answered, or the caller ended it), with the fact host it was lent.
    Done(Option<Box<dyn FactHost>>),
}

struct Answered {
    outcome: ScriptOutcome,
    spent: Option<Duration>,
    wall: Duration,
    read_bytes: u64,
}

pub enum Facts<'f> {
    /// On the caller's thread: the worker asks for each fact over a channel and waits for the answer.
    Caller(&'f mut dyn FactHost),
    /// On the worker: the call's fact host is lent to it for the run and handed back with its last answer. A host that
    /// goes with an abandoned thread is replaced by `refill` for the rules after it and the call's later runs.
    Owned {
        slot: &'f mut Box<dyn FactHost>,
        refill: &'f dyn Fn() -> Box<dyn FactHost>,
    },
}

/// The worker's run as the caller reads it: the answers not yet taken, which rule runs, when it began on the worker's
/// clocks, and the wall and CPU its fact reads have taken (the host's time, not the rule's). Written by the worker and
/// read by the caller when it wakes (a held answer, the run's end, a wait's timeout), so neither an answer nor a fact
/// read costs the caller a wake.
#[derive(Default)]
struct Progress {
    answers: Vec<Answered>,
    rule: usize,
    began_at: Option<Instant>,
    began_cpu: Option<Duration>,
    /// The fact the worker is reading now, if any: its time is not the rule's, and the call's deadline names it.
    reading: Option<String>,
    read_wall: Duration,
    read_cpu: Duration,
    /// Fact bytes since this job began or the caller last drained them. Unlike per-rule wall and CPU,
    /// these span every unheld rule between wakes. `run_part` starts each job with fresh progress.
    read_bytes: u64,
    /// The same rchar figure as a RULE TOTAL, never drained at a wake: a wall stop's `why` names it after several wakes
    /// have already folded `read_bytes` to the caller.
    read_bytes_total: u64,
}

fn lock(progress: &Mutex<Progress>) -> std::sync::MutexGuard<'_, Progress> {
    progress.lock().unwrap_or_else(|e| e.into_inner())
}

/// Worker-thread proxy for the caller's [`FactHost`] ([`Facts::Caller`]): forwards each fact read over the channel.
struct Asking {
    up: Sender<Up>,
}

impl FactHost for Asking {
    fn read(&mut self, name: &str, args: &Json) -> Result<Json, String> {
        let (reply, answer) = mpsc::sync_channel(1);
        let gone = || "the call this rule ran for has ended".to_string();
        self.up
            .send(Up::Ask {
                name: name.to_string(),
                args: args.clone(),
                reply,
            })
            .map_err(|_| gone())?;
        answer.recv().map_err(|_| gone())?
    }
}

fn is_pure_memory_fact(name: &str, args: &Json) -> bool {
    match name {
        "payload"
        | "setting"
        | "shell.parse"
        | "shell.read"
        | "shell.python"
        | "friction.bypass_prefix" => true,
        "env" => args.as_str().is_some_and(|key| {
            crate::peerenv::HANDED.contains(&key)
                || crate::peerenv::HELD_BACK.iter().any(|(held, _)| *held == key)
        }),
        _ => false,
    }
}

/// The lent fact host on the worker ([`Facts::Owned`]): each read noted on [`Progress`], so its time is not the rule's.
struct Metered<'a> {
    inner: &'a mut dyn FactHost,
    progress: &'a Mutex<Progress>,
    clock: &'a dyn CpuClock,
    cancel: &'a AtomicBool,
    cap: Option<Instant>,
    io_mark: &'a mut Option<(u64, u64)>,
    may_read_io: &'a mut bool,
}

impl FactHost for Metered<'_> {
    fn read(&mut self, name: &str, args: &Json) -> Result<Json, String> {
        if self.cancel.load(Ordering::Acquire) || self.cap.is_some_and(|cap| self.clock.wall_now() >= cap) {
            return Err(format!("{LATE} before reading fact {name}"));
        }
        let (began, cpu) = (self.clock.wall_now(), self.clock.own());
        if !is_pure_memory_fact(name, args) {
            if self.io_mark.is_none() {
                *self.io_mark = fleetd_infra::proc::thread_read_mark();
            }
            *self.may_read_io = true;
        }
        lock(self.progress).reading = Some(name.to_string());
        let answer = self.inner.read(name, args);
        let ran = cpu.zip(self.clock.own()).map(|(a, b)| b.saturating_sub(a)).unwrap_or_default();
        let mut progress = lock(self.progress);
        progress.reading = None;
        progress.read_wall += self.clock.wall_now().saturating_duration_since(began);
        progress.read_cpu += ran;
        answer
    }
}

/// The call's fact host while it is lent to a worker, and after it went with an abandoned one and none was refilled.
struct Lent;

impl FactHost for Lent {
    fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
        Err(format!("fact {name:?}: the call's fact host is with its rule thread"))
    }
}

struct WorkerThread {
    down: Sender<Down>,
    up: Receiver<Up>,
    token: Weak<()>,
    tid: Option<u32>,
    progress: Arc<Mutex<Progress>>,
    /// Set by the caller when its sink ended the chain on an answer the worker did not hold for: run no further rule.
    cancel: Arc<AtomicBool>,
}

/// Native stack size for a rule worker thread: script stack limit plus headroom for engine C frames.
fn stack_for(limits: &ApartLimits) -> usize {
    (8usize << 20).max(limits.stack_bytes.saturating_mul(4).saturating_add(2 << 20))
}

/// One chain on the worker: rule after rule, each answer left on [`Progress`], waiting for the caller's word after a held one.
/// False when the caller is gone and the thread should end.
#[allow(clippy::too_many_arguments)]
fn run_on_worker(
    engine: &dyn Engine,
    clock: &dyn CpuClock,
    progress: &Mutex<Progress>,
    cancel: &AtomicBool,
    jobs: &Receiver<Down>,
    out: &Sender<Up>,
    job: Job,
) -> bool {
    let Job { rules, call, mut facts, hold } = job;
    let mut asking = Asking { up: out.clone() };
    let mut io_mark: Option<(u64, u64)> = None;
    for (at, rule) in rules.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let (began, began_at) = (clock.own(), clock.wall_now());
        {
            let mut progress = lock(progress);
            progress.rule = at;
            progress.began_at = Some(began_at);
            progress.began_cpu = began;
            progress.reading = None;
            progress.read_wall = Duration::ZERO;
            progress.read_cpu = Duration::ZERO;
            progress.read_bytes_total = 0;
        }
        let cap = call_cap(&call);
        let mut may_read_io = false;
        let mut outcome = if cap.is_some_and(|cap| clock.wall_now() >= cap) {
            cannot_decide(Fault::Wall, unrun())
        } else {
            match facts.as_mut() {
                Some(owned) => engine.run(
                    rule,
                    &call,
                    &mut Metered {
                        inner: owned.as_mut(),
                        progress,
                        clock,
                        cancel,
                        cap,
                        io_mark: &mut io_mark,
                        may_read_io: &mut may_read_io,
                    },
                ),
                None => engine.run(rule, &call, &mut asking),
            }
        };
        if may_read_io {
            if let (Some(before), Some(after)) = (io_mark, fleetd_infra::proc::thread_read_mark()) {
                let pulled = after.0.saturating_sub(before.0.saturating_add(before.1));
                io_mark = Some(after);
                let mut progress = lock(progress);
                progress.read_bytes += pulled;
                progress.read_bytes_total += pulled;
            }
        }
        // A rule the engine itself stopped on its CPU wall names the parts it spent, as the caller's own wall
        // stop does below: the answer a `hub-cost (wall)` row carries says whether the rule or its fact reads
        // spent the budget. Only the CPU wall — a call's deadline stop (`LATE`) and every other verdict stand.
        if let ScriptOutcome::Verdict {
            verdict: RuleVerdict::CannotDecide { why, fault: Fault::Wall },
            ..
        } = &mut outcome
        {
            if why.starts_with("stopped: past its wall budget") {
                let (read_wall, read_cpu, pulled) = {
                    let progress = lock(progress);
                    (progress.read_wall, progress.read_cpu, progress.read_bytes_total)
                };
                // The engine's own measure of what it handed the script — serialized answer bytes,
                // summed per fact read (quickjs); None where the engine does not count, and the
                // storage bytes the reads pulled stand in. Read on this worker thread, as `run` left it.
                let answers = engine.fact_answer_bytes();
                let spent = began
                    .zip(clock.own())
                    .map(|(a, b)| b.saturating_sub(a))
                    .map(|total| total.saturating_sub(read_cpu));
                *why = format!("{why}{}", wall_parts(spent, read_wall, read_cpu, answers, pulled));
            }
        }
        let spent = began.zip(clock.own()).map(|(a, b)| b.saturating_sub(a));
        let held = hold.holds(&outcome);
        {
            let mut progress = lock(progress);
            let read_bytes = progress.read_bytes_total;
            progress.answers.push(Answered {
                outcome,
                spent,
                wall: clock.wall_now().saturating_duration_since(began_at),
                read_bytes,
            });
        }
        if held {
            if out.send(Up::Held).is_err() {
                return false;
            }
            match jobs.recv() {
                Ok(Down::Resume(true)) => {}
                Ok(_) => break,
                Err(_) => return false,
            }
        }
    }
    out.send(Up::Done(facts)).is_ok()
}

fn spawn_worker(
    engine: Arc<dyn Engine>,
    limits: ApartLimits,
    clock: Arc<dyn CpuClock>,
) -> Result<WorkerThread, String> {
    let (down, jobs) = mpsc::channel::<Down>();
    let (out, up) = mpsc::channel::<Up>();
    let (tid_tx, tid_rx) = mpsc::sync_channel::<Option<u32>>(1);
    let token = Arc::new(());
    let weak = Arc::downgrade(&token);
    let progress = Arc::new(Mutex::new(Progress::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (progress_w, cancel_w) = (Arc::clone(&progress), Arc::clone(&cancel));
    std::thread::Builder::new()
        .name("rulehost-world".to_string())
        .stack_size(stack_for(&limits))
        .spawn(move || {
            let _alive = token;
            let _ = tid_tx.send(clock.thread_id());
            while let Ok(job) = jobs.recv() {
                if let Down::Run(job) = job {
                    if !fleetd_infra::dutyio::fold("rulehost-world", || run_on_worker(&*engine, &*clock, &progress_w, &cancel_w, &jobs, &out, *job)) {
                        return;
                    }
                    crate::quickjs::release_idle_scratch();
                }
            }
        })
        .map_err(|err| format!("no thread for a script world: {err}"))?;
    let tid = tid_rx.recv().ok().flatten();
    Ok(WorkerThread {
        down,
        up,
        token: weak,
        tid,
        progress,
        cancel,
    })
}

fn cannot_decide(fault: Fault, why: impl Into<String>) -> ScriptOutcome {
    ScriptOutcome::Verdict {
        verdict: RuleVerdict::CannotDecide {
            why: why.into(),
            fault,
        },
        effects: Vec::new(),
    }
}

/// A thread its lane stopped waiting for at a call's cap, kept until it hands itself back (its run's `Up::Done`) or
/// `until` (the cap plus [`ApartLimits::cap_settle`]) passes. Its cancel is set and a `Resume(false)` is queued for it,
/// so it runs no further rule and a held answer ends its run; a stray `Resume` is dropped by the worker's idle loop.
struct Settling {
    thread: WorkerThread,
    until: Instant,
}

/// How a lane lost its thread in the middle of a run.
enum Lost {
    /// It ended by itself (its channel closed).
    Gone,
    /// Abandoned now: it ran past its budget, froze, or did not end its run.
    Abandon,
    /// The call's cap came first: kept [`Settling`], abandoned only if it has not handed itself back by its settle deadline.
    Settle,
}

/// How one thread's part of a chain ended.
enum Part {
    /// The run ended on the thread: every rule answered or the caller ended it.
    Whole,
    /// The thread was abandoned (or ended) in the middle of a rule, which has its answer: the rest runs on a new thread.
    Broken,
}

/// Single-lane abandon-capable runner executing rules on a dedicated worker thread.
pub struct Apart {
    engine: Arc<dyn Engine>,
    limits: ApartLimits,
    tracker: Arc<ApartTracker>,
    clock: Arc<dyn CpuClock>,
    thread: Option<WorkerThread>,
    /// The thread this lane stopped waiting for at a call's cap, until it hands itself back or is abandoned.
    settling: Option<Settling>,
    /// The hook call ([`Call::seq`]) this lane last served.
    last_call: u64,
    /// When this lane was last returned idle to [`ApartPool`].
    idle_since: Option<Instant>,
}

impl Apart {
    pub fn new(
        engine: Arc<dyn Engine>,
        limits: ApartLimits,
        tracker: Arc<ApartTracker>,
    ) -> Self {
        Self::with_clock(engine, limits, tracker, Arc::new(ProcClock))
    }

    /// [`Self::new`], reading CPU through `clock`.
    pub fn with_clock(
        engine: Arc<dyn Engine>,
        limits: ApartLimits,
        tracker: Arc<ApartTracker>,
        clock: Arc<dyn CpuClock>,
    ) -> Self {
        Self {
            engine,
            limits,
            tracker,
            clock,
            thread: None,
            settling: None,
            last_call: 0,
            idle_since: None,
        }
    }

    /// Settle the thread this lane parked at a call's cap ([`Settling`]): reuse it if it has handed itself back, abandon
    /// it if its settle deadline has passed. Waits for it until `wait` at most (none: until its settle deadline), never
    /// past that deadline. True when the lane has no parked thread left.
    fn settle(&mut self, wait: Option<Instant>) -> bool {
        let Some(parked) = self.settling.take() else {
            return true;
        };
        let stop = wait.map_or(parked.until, |wait| wait.min(parked.until));
        loop {
            let left = stop.saturating_duration_since(self.clock.wall_now());
            let got = if left.is_zero() {
                parked.thread.up.try_recv().map_err(|err| match err {
                    TryRecvError::Empty => RecvTimeoutError::Timeout,
                    TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                })
            } else {
                parked.thread.up.recv_timeout(left)
            };
            match got {
                // A fact asked of a caller that has gone (`Facts::Caller`): answered so the rule can end.
                Ok(Up::Ask { reply, .. }) => {
                    let _ = reply.send(Err("the call this rule ran for has ended".to_string()));
                }
                // The queued `Resume(false)` answers it.
                Ok(Up::Held) => {}
                Ok(Up::Done(_)) => {
                    self.tracker.reclaim();
                    self.thread = Some(parked.thread);
                    return true;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.tracker.unsettle();
                    return true;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.clock.wall_now() >= parked.until {
                        parked.thread.cancel.store(true, Ordering::Release);
                        self.tracker.abandon_settled(parked.thread.token.clone());
                        return true;
                    }
                    self.settling = Some(parked);
                    return false;
                }
            }
        }
    }


    /// Run one call's chain on the worker thread, one job for the whole chain, each rule abandoned if it runs past `wall + grace` (the rest then run on a new thread).
    pub fn run_chain(
        &mut self,
        rules: &[&Compiled],
        call: &Call,
        mut facts: Facts<'_>,
        hold: Hold,
        sink: &mut dyn FnMut(ScriptOutcome, Duration, u64) -> bool,
    ) {
        let mut at = 0usize;
        let cap = call_cap(call);
        // A thread this lane parked at an earlier call's cap is waited for, no longer than this call's own cap.
        self.settle(cap);
        while at < rules.len() {
            if cap.is_some_and(|cap| self.clock.wall_now() >= cap) {
                // Past the call's deadline nobody waits for these answers: no thread is made for them.
                for _ in &rules[at..] {
                    if !sink(cannot_decide(Fault::Wall, unrun()), Duration::ZERO, 0) {
                        break;
                    }
                }
                return;
            }
            if self.thread.is_none() {
                let running = self.tracker.held_out();
                let why = if running as u64 >= self.limits.max_abandoned || self.settling.is_some() {
                    self.tracker.note_rejected();
                    Some(format!("{running} abandoned or settling script threads are still running: no new one until one ends"))
                } else {
                    match spawn_worker(Arc::clone(&self.engine), self.limits, Arc::clone(&self.clock)) {
                        Ok(thread) => {
                            self.tracker.note_thread_made();
                            self.thread = Some(thread);
                            None
                        }
                        Err(why) => Some(why),
                    }
                };
                if let Some(why) = why {
                    for _ in &rules[at..] {
                        if !sink(cannot_decide(Fault::Engine, why.clone()), Duration::ZERO, 0) {
                            break;
                        }
                    }
                    return;
                }
            }
            match self.run_part(rules, &mut at, call, &mut facts, hold, sink) {
                Part::Whole => return,
                Part::Broken => {
                    if let Facts::Owned { slot, refill } = &mut facts {
                        **slot = refill();
                    }
                }
            }
        }
    }

    /// The chain from rule `*at` on this lane's thread, until the run ends or the thread is lost.
    fn run_part(
        &mut self,
        rules: &[&Compiled],
        at: &mut usize,
        call: &Call,
        facts: &mut Facts<'_>,
        hold: Hold,
        sink: &mut dyn FnMut(ScriptOutcome, Duration, u64) -> bool,
    ) -> Part {
        let Some(thread) = self.thread.as_ref() else {
            return Part::Broken;
        };
        *lock(&thread.progress) = Progress::default();
        thread.cancel.store(false, Ordering::Release);
        let lent = match facts {
            Facts::Owned { slot, .. } => Some(std::mem::replace(*slot, Box::new(Lent))),
            Facts::Caller(_) => None,
        };
        let first = *at;
        let job = Down::Run(Box::new(Job {
            rules: rules[first..].iter().map(|rule| (*rule).clone()).collect(),
            call: call.clone(),
            facts: lent,
            hold,
        }));
        if let Err(mpsc::SendError(job)) = thread.down.send(job) {
            if let (Down::Run(job), Facts::Owned { slot, .. }) = (job, &mut *facts) {
                if let Some(lent) = job.facts {
                    **slot = lent;
                }
            }
            // The thread is gone (it panicked between calls): the rule it would have run gets no answer from it.
            self.thread = None;
            *at = if sink(cannot_decide(Fault::Engine, "the script thread ended"), Duration::ZERO, 0) { first + 1 } else { rules.len() };
            return Part::Broken;
        }
        self.clock.handed_over();

        let tid = thread.tid;
        let clock = Arc::clone(&self.clock);
        let ran = || tid.and_then(|tid| clock.of(tid));
        let mut stopped = false;
        // When the caller began waiting on the rule now running (the worker's own start when it has noted one), and what
        // its fact reads on the caller's thread took.
        let mut began = self.clock.wall_now();
        let mut asked = Duration::ZERO;
        let budget_of = |at: usize| rules.get(at).map_or(self.limits.frozen_max, |rule| self.limits.budget_for(&rule.descriptor));
        // The call's own deadline bounds every wait below, a fact read's included: past it nobody reads the answer.
        let cap = call_cap(call);
        let mut deadline = began + budget_of(*at);
        loop {
            let wake = cap.map_or(deadline, |cap| deadline.min(cap));
            let got = thread.up.recv_timeout(wake.saturating_duration_since(self.clock.wall_now()));
            if let Ok(Up::Ask { name, args, reply }) = got {
                let asked_at = self.clock.wall_now();
                let answer = match facts {
                    Facts::Caller(host) => host.read(&name, &args),
                    Facts::Owned { .. } => Err("this call's facts are read on its rule thread".to_string()),
                };
                let _ = reply.send(answer);
                let took_ask = self.clock.wall_now().saturating_duration_since(asked_at);
                asked += took_ask;
                deadline += took_ask;
                continue;
            }
            // Every wake takes the answers the worker has left, in order, before it reads anything else.
            let (answers, now_rule, began_at, began_cpu, reading, read_wall, read_cpu, read_bytes, read_bytes_total) = {
                let mut progress = lock(&thread.progress);
                (
                    std::mem::take(&mut progress.answers),
                    first + progress.rule,
                    progress.began_at,
                    progress.began_cpu,
                    progress.reading.clone(),
                    progress.read_wall,
                    progress.read_cpu,
                    // Taken and zeroed here, so each byte is folded to the caller once (as `answers` is taken once).
                    std::mem::take(&mut progress.read_bytes),
                    // The rule's own running total, never drained: a wall stop names it whole.
                    progress.read_bytes_total,
                )
            };
            let took = !answers.is_empty();
            // Fold the worker's read bytes to the calling thread, exactly where a worker's CPU is folded below.
            note_worker_read_bytes(read_bytes);
            for answered in answers {
                if let Some(spent) = answered.spent {
                    note_worker_cpu(spent);
                }
                let go = !stopped && sink(answered.outcome, answered.wall, answered.read_bytes);
                if !go && !stopped {
                    stopped = true;
                    thread.cancel.store(true, Ordering::Release);
                }
                *at += 1;
            }
            if took {
                began = self.clock.wall_now();
                asked = Duration::ZERO;
            }
            let now = self.clock.wall_now();
            let lost = match got {
                Ok(Up::Held) => {
                    let _ = thread.down.send(Down::Resume(!stopped));
                    deadline = now + budget_of(*at);
                    continue;
                }
                Ok(Up::Done(host)) => {
                    if let (Some(host), Facts::Owned { slot, .. }) = (host, &mut *facts) {
                        **slot = host;
                    }
                    if stopped {
                        *at = rules.len();
                    }
                    return Part::Whole;
                }
                Ok(Up::Ask { .. }) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    (cannot_decide(Fault::Engine, "the script thread ended in the middle of a rule"), Lost::Gone)
                }
                Err(RecvTimeoutError::Timeout) if *at >= rules.len() => {
                    let past_cap = cap.is_some_and(|cap| now >= cap);
                    if took && !past_cap {
                        deadline = now + self.limits.frozen_max;
                        continue;
                    }
                    // Every rule has answered and the thread has not handed the run back yet: past the call's cap,
                    // settle it (unless cap_settle is 0, the rollback) rather than abandoning a thread that already
                    // finished its last rule.
                    let settle = past_cap && !self.limits.cap_settle.is_zero();
                    (
                        cannot_decide(Fault::Engine, "the script thread did not end its run"),
                        if settle { Lost::Settle } else { Lost::Abandon },
                    )
                }
                Err(RecvTimeoutError::Timeout) => {
                    let past_cap = cap.is_some_and(|cap| now >= cap);
                    if now_rule != *at && !past_cap {
                        // The worker is between rules: the rule now due has not noted its start yet.
                        deadline = now + Duration::from_millis(1);
                        continue;
                    }
                    let budget = budget_of(*at);
                    let from = began_at.unwrap_or(began);
                    let until = |extra: Duration| {
                        let due = from + budget + extra;
                        cap.map_or(due, |cap| due.min(cap))
                    };
                    let extra = asked + read_wall;
                    if reading.is_some() && !past_cap {
                        // A fact is being read: its reader has its own bounds, and its time is not the rule's.
                        let step = budget.max(Duration::from_millis(1));
                        deadline = until(extra + budget).max(now + step);
                        continue;
                    }
                    if !past_cap && now < until(extra) {
                        deadline = until(extra);
                        continue;
                    }
                    // What the rule's thread has run since the rule began, its fact reads taken out. A clock that cannot
                    // be read leaves the wall as the measure; a rule not begun yet has run nothing.
                    let ran_to = ran();
                    let spent = match (ran_to, began_cpu) {
                        (Some(now), Some(from)) => Some(now.saturating_sub(from).saturating_sub(read_cpu)),
                        (Some(_), None) => Some(Duration::ZERO),
                        _ => None,
                    };
                    let frozen_cap = until(extra + self.limits.frozen_max);
                    let why = match spent {
                        // Progress defaults to rule zero even when the worker has not taken the job yet.
                        _ if past_cap && (now_rule != *at || began_at.is_none()) => unrun(),
                        _ if past_cap => late(reading.as_deref()),
                        Some(spent) if spent < budget => {
                            if now < frozen_cap {
                                let rest = (budget - spent).max(Duration::from_millis(1));
                                deadline = (now + rest).min(frozen_cap);
                                continue;
                            }
                            // Frozen: the budget is not yet spent, but the parts read so far are still named. The
                            // caller cannot read the worker's answer-byte count, so the pulled figure stands in.
                            format!("{FROZEN}{}", wall_parts(Some(spent), read_wall, read_cpu, None, read_bytes_total))
                        }
                        // Overran: the rule's own CPU and what its fact reads took, so the unanswered row says
                        // which half spent the budget (a `shell.parse` answer's parse is the reads', not the rule's).
                        _ => format!("{OVERRAN}{}", wall_parts(spent, read_wall, read_cpu, None, read_bytes_total)),
                    };
                    if let (Some(to), Some(from)) = (ran_to, began_cpu) {
                        note_worker_cpu(to.saturating_sub(from));
                    }
                    // Past the cap the thread is kept settling, unless the settle is off (0, the rollback: abandon at the cap).
                    let settle = past_cap && !self.limits.cap_settle.is_zero();
                    (cannot_decide(Fault::Wall, why), if settle { Lost::Settle } else { Lost::Abandon })
                }
            };
            // The thread and the fact host lent to it are lost to this call; the rest of the chain runs on a new thread.
            let (answer, loss) = lost;
            let due = *at < rules.len();
            if let Some(lost) = self.thread.take() {
                lost.cancel.store(true, Ordering::Release);
                match loss {
                    Lost::Gone => {}
                    Lost::Abandon => self.tracker.abandon(lost.token),
                    Lost::Settle => {
                        // Its rule was told to stop just ahead of the cap: it most likely hands itself back a few ms late.
                        let _ = lost.down.send(Down::Resume(false));
                        self.tracker.settle();
                        self.settling = Some(Settling { thread: lost, until: cap.unwrap_or(now) + self.limits.cap_settle });
                    }
                }
            }
            // The lost rule's read bytes so far ride its stop answer too, so a wall-stopped rung still names its reads —
            // only while the worker is still on it (`read_bytes_total` is the rule the worker is running, not `*at`'s
            // once it has moved on).
            let stopped_bytes = if now_rule == *at { read_bytes_total } else { 0 };
            *at = if stopped || (due && !sink(answer, self.clock.wall_now().saturating_duration_since(began), stopped_bytes)) { rules.len() } else { (*at + 1).min(rules.len()) };
            return Part::Broken;
        }
    }
}

impl Drop for Apart {
    /// A lane dropped with a thread still settling: reused by nobody, so counted as what it is now.
    fn drop(&mut self) {
        if !self.settle(Some(self.clock.wall_now())) {
            if let Some(parked) = self.settling.take() {
                parked.thread.cancel.store(true, Ordering::Release);
                self.tracker.abandon_settled(parked.thread.token.clone());
            }
        }
    }
}

/// Bounded LIFO pool of [`Apart`] lanes so sequential calls reuse one warm thread
/// while concurrent calls execute in parallel up to `pool_size`.
struct ApartPool {
    idle: Mutex<Vec<Apart>>,
    ready: Condvar,
    clock: Arc<dyn CpuClock>,
    idle_ttl: Duration,
}

impl ApartPool {
    fn new(
        engine: Arc<dyn Engine>,
        limits: ApartLimits,
        tracker: Arc<ApartTracker>,
        pool_size: usize,
        clock: Arc<dyn CpuClock>,
    ) -> Self {
        let size = pool_size.max(1);
        let mut idle = Vec::with_capacity(size);
        for _ in 0..size {
            idle.push(Apart::with_clock(
                Arc::clone(&engine),
                limits,
                Arc::clone(&tracker),
                Arc::clone(&clock),
            ));
        }
        Self {
            idle: Mutex::new(idle),
            ready: Condvar::new(),
            clock,
            idle_ttl: WORKER_IDLE_TTL,
        }
    }

    /// Every idle lane settles any parked thread and drops workers idle past `idle_ttl`.
    fn sweep(guard: &mut [Apart], idle_ttl: Duration) {
        for apart in guard.iter_mut() {
            let now = apart.clock.wall_now();
            if apart.settling.is_some() {
                apart.settle(Some(now));
            }
            if apart.settling.is_none()
                && apart.thread.is_some()
                && apart.idle_since.is_some_and(|at| now.saturating_duration_since(at) >= idle_ttl)
            {
                apart.thread = None;
                apart.idle_since = None;
            }
        }
    }

    /// [`Self::sweep`] over the idle lanes now.
    fn settle_idle(&self) {
        Self::sweep(&mut self.idle.lock().unwrap_or_else(|e| e.into_inner()), self.idle_ttl);
    }

    /// Non-blocking idle sweep for heap census passes.
    fn prune_idle_nonblocking(&self) {
        if let Ok(mut guard) = self.idle.try_lock() {
            Self::sweep(&mut guard, self.idle_ttl);
        }
    }

    /// An idle lane, the one that served this call's last rule when it is idle (its thread's world is begun for the
    /// call already), else the most recently used whose thread is not settling, else the most recently used. The ask,
    /// and any wait for a lane, is counted on `tracker`.
    fn acquire(&self, until: Option<Instant>, call: u64, tracker: &ApartTracker) -> Option<ApartLease<'_>> {
        let asked = self.clock.wall_now();
        let mut waited = false;
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            Self::sweep(&mut guard, self.idle_ttl);
            // A lane whose thread is still settling is taken last: its use would wait on that thread.
            let same = guard.iter().rposition(|apart| apart.last_call == call && apart.settling.is_none());
            let free = guard.iter().rposition(|apart| apart.settling.is_none());
            if let Some(mut apart) = same.or(free).map(|at| guard.remove(at)).or_else(|| guard.pop()) {
                drop(guard);
                tracker.note_lane(waited, self.clock.wall_now().saturating_duration_since(asked));
                apart.last_call = call;
                apart.idle_since = None;
                return Some(ApartLease { pool: self, apart: Some(apart) });
            }
            waited = true;
            guard = match until {
                Some(cap) => {
                    let left = cap.saturating_duration_since(self.clock.wall_now());
                    if left.is_zero() {
                        drop(guard);
                        tracker.note_lane(true, self.clock.wall_now().saturating_duration_since(asked));
                        return None;
                    }
                    self.ready.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0
                }
                None => self.ready.wait(guard).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

/// The last instant a chain may wait for the call: its deadline less [`ANSWER_HEADROOM`], or none for a call with no deadline.
pub(crate) fn call_cap(call: &Call) -> Option<Instant> {
    call.deadline().map(|d| d.checked_sub(ANSWER_HEADROOM).unwrap_or(d))
}

/// The answer for a rule the call's deadline left unrun.
fn unrun() -> String {
    format!("{LATE} before it ran")
}

/// The answer for a rule the call's deadline stopped, naming the fact it was reading when there was one.
fn late(reading: Option<&str>) -> String {
    match reading {
        Some(fact) => format!("{LATE} while it read fact {fact}; the call did not wait for its thread"),
        // The worker publishes its start before checking the cap. It may not have entered the engine.
        None => format!("{LATE} while awaiting its worker's answer; the call did not wait for its thread"),
    }
}

struct ApartLease<'a> {
    pool: &'a ApartPool,
    apart: Option<Apart>,
}

impl Drop for ApartLease<'_> {
    fn drop(&mut self) {
        if let Some(mut apart) = self.apart.take() {
            // A lane given back by a caller that panicked mid-chain may hold a worker waiting for its word: the next call
            // gets a new thread, and the old one ends with its jobs channel.
            if std::thread::panicking() {
                apart.thread = None;
            }
            apart.idle_since = apart.thread.is_some().then(|| self.pool.clock.wall_now());
            let mut guard = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(apart);
            self.pool.ready.notify_one();
        }
    }
}

/// [`Engine`] adapter that isolates rule execution through a bounded pool of [`Apart`] workers.
///
/// Preserves the inner engine's `name()` and `extension()` so pinned [`crate::host::SnapshotId`]
/// derivation remains identical.
pub struct ApartEngine {
    engine: Arc<dyn Engine>,
    pool: ApartPool,
    tracker: Arc<ApartTracker>,
    fact_provider: Option<FactProvider>,
    /// Fact hosts `fact_provider` built ([`crate::quickjs::EngineCounts::fact_hosts`]).
    fact_hosts: std::sync::atomic::AtomicU64,
}

impl ApartEngine {
    pub fn new(engine: Arc<dyn Engine>, limits: ApartLimits) -> Self {
        Self::with_pool(
            engine,
            limits,
            Arc::new(ApartTracker::new()),
            DEFAULT_POOL_SIZE,
        )
    }

    pub fn with_pool(
        engine: Arc<dyn Engine>,
        limits: ApartLimits,
        tracker: Arc<ApartTracker>,
        pool_size: usize,
    ) -> Self {
        Self::with_clock(engine, limits, tracker, pool_size, Arc::new(ProcClock))
    }

    /// [`Self::with_pool`], every lane reading CPU through `clock`.
    pub fn with_clock(
        engine: Arc<dyn Engine>,
        limits: ApartLimits,
        tracker: Arc<ApartTracker>,
        pool_size: usize,
        clock: Arc<dyn CpuClock>,
    ) -> Self {
        let pool = ApartPool::new(Arc::clone(&engine), limits, Arc::clone(&tracker), pool_size, clock);
        Self {
            engine,
            pool,
            tracker,
            fact_provider: None,
            fact_hosts: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Build each call's fact host with `provider` ([`Engine::call_facts`]); a chain lends it to its worker ([`Facts::Owned`]).
    pub fn with_fact_provider(mut self, provider: FactProvider) -> Self { self.fact_provider = Some(provider); self }


    pub fn tracker(&self) -> Arc<ApartTracker> {
        Arc::clone(&self.tracker)
    }

    /// The tracker's counts, once every idle lane has settled the thread it parked at a cap ([`Settling`]).
    pub fn stats(&self) -> ApartStats {
        self.pool.settle_idle();
        self.tracker.stats()
    }

    #[cfg(test)]
    pub(crate) fn prune_idle_at(&self, now: Instant) {
        let mut guard = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
        for apart in guard.iter_mut() {
            if apart.settling.is_none()
                && apart.thread.is_some()
                && apart.idle_since.is_some_and(|at| now.saturating_duration_since(at) >= self.pool.idle_ttl)
            {
                apart.thread = None;
                apart.idle_since = None;
            }
        }
    }
}

impl Engine for ApartEngine {
    fn name(&self) -> &'static str {
        self.engine.name()
    }

    fn extension(&self) -> &'static str {
        self.engine.extension()
    }

    fn compile(&self, file: &str, source: &str) -> Result<Compiled, String> {
        self.engine.compile(file, source)
    }

    fn compile_at_start(&self, file: &str, source: &str) -> Result<Compiled, String> {
        self.engine.compile_at_start(file, source)
    }

    /// One rule with the caller's facts: a chain of one, every fact asked of the caller's thread.
    fn run(&self, rule: &Compiled, call: &Call, facts: &mut dyn FactHost) -> ScriptOutcome {
        let Some(mut lease) = self.pool.acquire(call_cap(call), call.seq(), &self.tracker) else {
            return cannot_decide(Fault::Wall, NO_LANE);
        };
        let mut answer = None;
        lease.apart.as_mut().expect("ApartLease holds an Apart until Drop").run_chain(&[rule], call, Facts::Caller(facts), Hold::EVERY, &mut |outcome, _, _| {
            answer = Some(outcome);
            false
        });
        answer.unwrap_or_else(|| cannot_decide(Fault::Engine, "the script thread gave no answer"))
    }

    fn run_chain(&self, rules: &[&Compiled], call: &Call, facts: &mut Box<dyn FactHost>, hold: Hold, sink: &mut dyn FnMut(ScriptOutcome, Duration, u64) -> bool) {
        let Some(mut lease) = self.pool.acquire(call_cap(call), call.seq(), &self.tracker) else {
            for _ in rules {
                if !sink(cannot_decide(Fault::Wall, NO_LANE), Duration::ZERO, 0) {
                    break;
                }
            }
            return;
        };
        let refill = || self.call_facts(call).unwrap_or_else(|| Box::new(Lent));
        let facts = Facts::Owned { slot: facts, refill: &refill };
        lease.apart.as_mut().expect("ApartLease holds an Apart until Drop").run_chain(rules, call, facts, hold, sink);
    }

    fn call_facts(&self, call: &Call) -> Option<Box<dyn FactHost>> {
        match &self.fact_provider {
            Some(provider) => {
                self.fact_hosts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(provider(call))
            }
            None => self.engine.call_facts(call),
        }
    }

    fn counts(&self) -> crate::quickjs::EngineCounts {
        let mut made = self.engine.counts();
        made.fact_hosts += self.fact_hosts.load(std::sync::atomic::Ordering::Relaxed);
        made
    }

    fn heap_census(&self) -> crate::quickjs::QuickJsHeapCensus {
        self.pool.prune_idle_nonblocking();
        self.engine.heap_census()
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    use crate::call::Decode as _;
    use crate::quickjs::QuickJsEngine;

    #[test]
    fn idle_pooled_workers_evict_after_10m_and_release_quickjs_runtimes() {
        struct Empty;
        impl FactHost for Empty {
            fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
                Err(format!("unexpected {name}"))
            }
        }
        let cfg = crate::rulewall::answering();
        let limits = ApartLimits::from(cfg.limits);
        let inner = Arc::new(QuickJsEngine::new(cfg));
        let compiled = inner.compile("idle_evict.ts", r#"
export const descriptor = { id: "idle-evict", events: ["PreToolUse"], phase: "judge", cost: "cheap", facts: [], effects: [] };
export function judge() { return { kind: "abstain" }; }
"#).unwrap();
        let engine = ApartEngine::new(inner, limits);
        let call = Call::decode(crate::Event::PreToolUse, br#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#).unwrap();
        let mut facts: Box<dyn FactHost> = Box::new(Empty);
        engine.run_chain(&[&compiled], &call, &mut facts, Hold::EVERY, &mut |_, _, _| true);
        assert_eq!(engine.heap_census().runtimes, 1);
        engine.prune_idle_at(Instant::now() + WORKER_IDLE_TTL + Duration::from_secs(1));
        crate::testwait::until("idle worker exits and drops QuickJS runtime", || {
            (engine.heap_census().runtimes == 0).then_some(())
        });
        // Subsequent call cleanly spawns a fresh worker thread.
        engine.run_chain(&[&compiled], &call, &mut facts, Hold::EVERY, &mut |_, _, _| true);
        assert_eq!(engine.heap_census().runtimes, 1);
    }
}
