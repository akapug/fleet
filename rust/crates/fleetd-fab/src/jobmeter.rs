//! Bounded worker pool with race-free thread-start failure cleanup (`fleetd/jobmeter.py`).
//! Gen3 410fb1d9949b + 39ac9267c022: failed worker start leaves no job queued, drops its
//! captured arguments immediately, and states the bound is not lossless.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

pub const BOUND_NOTE: &str = "not lossless: the bound trades counted work loss under sustained overload for memory; caller owns retry or loss";

type WorkItem = Box<dyn FnOnce() + Send + 'static>;
pub type ThreadSpawner = Arc<dyn Fn(&str, WorkItem) -> std::io::Result<JoinHandle<()>> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub max_workers: usize, pub thread_name_prefix: String,
    pub queue: Option<usize>, pub queue_age_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaitingSnapshot {
    pub depth: usize, pub oldest_age_s: f64, pub refused: u64,
    pub lossless: bool, pub bound_note: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubmitError {
    PoolBusy { waiting: usize, oldest_age_s: f64, note: &'static str },
    ThreadStartFailed { message: String, note: &'static str },
    Shutdown,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolBusy { waiting, oldest_age_s, note } => write!(f, "work_saturated: pool queue full (waiting={waiting}, oldest_age_s={oldest_age_s:.1}); {note}"),
            Self::ThreadStartFailed { message, note } => write!(f, "worker thread failed to start ({message}); nothing queued to run later; {note}"),
            Self::Shutdown => write!(f, "pool is shut down"),
        }
    }
}

impl std::error::Error for SubmitError {}

struct PoolInner {
    queue: VecDeque<(u64, Instant, WorkItem)>, next_ticket: u64, workers: usize,
    idle_workers: usize, pending_spawns: usize, refused: u64, shutdown: bool, handles: Vec<JoinHandle<()>>,
}

impl PoolInner {
    fn oldest_age_s(&self) -> f64 { self.queue.front().map_or(0.0, |(_, at, _)| at.elapsed().as_secs_f64()) }
    fn enqueue(&mut self, cv: &Condvar, work: WorkItem) -> u64 {
        let t = self.next_ticket; self.next_ticket = t.saturating_add(1);
        self.queue.push_back((t, Instant::now(), work)); cv.notify_one(); t
    }
}

pub struct Pool { config: PoolConfig, spawner: ThreadSpawner, inner: Arc<(Mutex<PoolInner>, Condvar)> }

fn default_spawner() -> ThreadSpawner { Arc::new(|name, f| std::thread::Builder::new().name(name.to_owned()).spawn(f)) }

fn worker_loop(shared: Arc<(Mutex<PoolInner>, Condvar)>) {
    let (lock, cv) = &*shared;
    loop {
        let task = {
            let Ok(mut g) = lock.lock() else { return };
            loop {
                if let Some((_, _, job)) = g.queue.pop_front() { break Some(job); }
                if g.shutdown { g.workers = g.workers.saturating_sub(1); break None; }
                g.idle_workers = g.idle_workers.saturating_add(1);
                g = match cv.wait(g) { Ok(g) => g, Err(_) => return };
                g.idle_workers = g.idle_workers.saturating_sub(1);
            }
        };
        let Some(job) = task else { return };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

impl Pool {
    pub fn new(config: PoolConfig) -> Self { Self::with_spawner(config, default_spawner()) }

    pub fn with_spawner(config: PoolConfig, spawner: ThreadSpawner) -> Self {
        let inner = PoolInner { queue: VecDeque::new(), next_ticket: 1, workers: 0, idle_workers: 0, pending_spawns: 0, refused: 0, shutdown: false, handles: Vec::new() };
        Self { config, spawner, inner: Arc::new((Mutex::new(inner), Condvar::new())) }
    }

    /// Spawn a worker before admitting work onto the shared queue so a failed start never leaves a job queued.
    pub fn submit<F>(&self, work: F) -> Result<u64, SubmitError> where F: FnOnce() + Send + 'static {
        let (lock, cv) = &*self.inner;
        let spawn_idx = {
            let mut g = lock.lock().map_err(|_| SubmitError::Shutdown)?;
            if g.shutdown { return Err(SubmitError::Shutdown); }
            let waiting = g.queue.len().saturating_add(g.pending_spawns);
            let oldest_age_s = g.oldest_age_s();
            if self.config.queue.is_some_and(|cap| waiting >= cap) || self.config.queue_age_s.is_some_and(|cap| !g.queue.is_empty() && oldest_age_s >= cap) {
                g.refused = g.refused.saturating_add(1);
                return Err(SubmitError::PoolBusy { waiting, oldest_age_s, note: BOUND_NOTE });
            }
            // An idle worker already woken for a queued item still counts idle until it takes this lock: only the idle
            // workers past the queued items are free for this one (12-11: an attempt queued behind a running one).
            if g.idle_workers <= g.queue.len() && g.workers < self.config.max_workers.max(1) {
                let idx = g.workers;
                g.workers += 1;
                g.pending_spawns += 1;
                idx
            } else {
                return Ok(g.enqueue(cv, Box::new(work)));
            }
        };
        let shared = Arc::clone(&self.inner);
        let name = format!("{}-{spawn_idx}", self.config.thread_name_prefix);
        match (self.spawner)(&name, Box::new(move || worker_loop(shared))) {
            Ok(handle) => {
                let mut g = lock.lock().map_err(|_| SubmitError::Shutdown)?;
                g.pending_spawns = g.pending_spawns.saturating_sub(1);
                g.handles.push(handle);
                if g.shutdown { drop(work); cv.notify_all(); return Err(SubmitError::Shutdown); }
                Ok(g.enqueue(cv, Box::new(work)))
            }
            Err(err) => {
                if let Ok(mut g) = lock.lock() { g.workers = g.workers.saturating_sub(1); g.pending_spawns = g.pending_spawns.saturating_sub(1); }
                drop(work);
                Err(SubmitError::ThreadStartFailed { message: err.to_string(), note: BOUND_NOTE })
            }
        }
    }

    pub fn waiting(&self) -> WaitingSnapshot {
        let (depth, oldest_age_s, refused) = self.inner.0.lock()
            .map_or((0, 0.0, 0), |g| (g.queue.len(), g.oldest_age_s(), g.refused));
        WaitingSnapshot { depth, oldest_age_s, refused, lossless: false, bound_note: BOUND_NOTE }
    }

    pub fn shutdown(&self, wait: bool) {
        let (lock, cv) = &*self.inner;
        let handles = {
            let Ok(mut g) = lock.lock() else { return };
            g.shutdown = true;
            cv.notify_all();
            if wait { std::mem::take(&mut g.handles) } else { Vec::new() }
        };
        for h in handles { let _ = h.join(); }
    }
}

impl Drop for Pool { fn drop(&mut self) { self.shutdown(false); } }
