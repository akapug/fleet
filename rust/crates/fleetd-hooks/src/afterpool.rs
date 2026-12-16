//! Short and slow bounded worker pools for hook after-work (`gen3-hotfix-dfecc48fea5b` / `4926692171`).
//!
//! Short work (cursor commits, SessionStart boundary records, `hook.after` settlements) runs on
//! `fleetd.hook_after_workers`, isolated from slow work (SessionStart skill-restore trim, scorer
//! tickets) on `fleetd.hook_after_slow_workers`. Both queues bound depth (`fleetd.hook_after_queue`)
//! and oldest-item wait (`fleetd.hook_after_queue_age_s`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const AFTER_WORKERS_KEY: &str = "fleetd.hook_after_workers";
pub const AFTER_SLOW_WORKERS_KEY: &str = "fleetd.hook_after_slow_workers";
pub const AFTER_QUEUE_KEY: &str = "fleetd.hook_after_queue";
pub const AFTER_QUEUE_AGE_KEY: &str = "fleetd.hook_after_queue_age_s";

pub const DEFAULT_SHORT_WORKERS: usize = 4;
pub const DEFAULT_SLOW_WORKERS: usize = 2;
pub const DEFAULT_QUEUE_BOUND: usize = 256;
pub const DEFAULT_QUEUE_AGE_SECS: u64 = 60;

/// Which after-work lane a piece runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterLane { Short, Slow }

/// Queue admission refused because the lane is at its depth or oldest-wait bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saturated;

/// Explicit settings-driven bounds for both after-work lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AfterPoolConfig {
    pub short_workers: usize,
    pub slow_workers: usize,
    pub queue_bound: usize,
    pub queue_age: Duration,
}

impl Default for AfterPoolConfig {
    fn default() -> Self {
        Self {
            short_workers: DEFAULT_SHORT_WORKERS,
            slow_workers: DEFAULT_SLOW_WORKERS,
            queue_bound: DEFAULT_QUEUE_BOUND,
            queue_age: Duration::from_secs(DEFAULT_QUEUE_AGE_SECS),
        }
    }
}

impl AfterPoolConfig {
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let u = |k: &str, d: usize, lo: usize, hi: usize| {
            settings.get(k).and_then(Value::as_u64).and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v >= lo && v <= hi).unwrap_or(d)
        };
        let age_s = settings.get(AFTER_QUEUE_AGE_KEY).and_then(Value::as_u64)
            .filter(|&v| (1..=3600).contains(&v)).unwrap_or(DEFAULT_QUEUE_AGE_SECS);
        Self {
            short_workers: u(AFTER_WORKERS_KEY, DEFAULT_SHORT_WORKERS, 1, 64),
            slow_workers: u(AFTER_SLOW_WORKERS_KEY, DEFAULT_SLOW_WORKERS, 1, 64),
            queue_bound: u(AFTER_QUEUE_KEY, DEFAULT_QUEUE_BOUND, 1, 65_536),
            queue_age: Duration::from_secs(age_s),
        }
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct LaneState {
    queue: VecDeque<(Instant, Job)>,
    closed: bool,
    workers_spawned: usize,
    submitted: u64,
    refused: u64,
    ran: u64,
}

struct LanePool {
    name: &'static str,
    max_workers: usize,
    queue_bound: usize,
    queue_age: Duration,
    inner: Arc<(Mutex<LaneState>, Condvar)>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl LanePool {
    fn new(name: &'static str, max_workers: usize, queue_bound: usize, queue_age: Duration) -> Self {
        Self {
            name,
            max_workers: max_workers.max(1),
            queue_bound: queue_bound.max(1),
            queue_age,
            inner: Arc::new((Mutex::new(LaneState::default()), Condvar::new())),
            handles: Mutex::new(Vec::new()),
        }
    }

    fn try_submit(&self, job: Job) -> Result<(), Saturated> {
        let (lock, cv) = &*self.inner;
        let need_worker = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let age_full = st.queue.front().is_some_and(|(at, _)| at.elapsed() >= self.queue_age);
            if st.closed || st.queue.len() >= self.queue_bound || age_full {
                st.refused += 1;
                return Err(Saturated);
            }
            st.queue.push_back((Instant::now(), job));
            st.submitted += 1;
            let spawn = st.workers_spawned < self.max_workers;
            if spawn { st.workers_spawned += 1; }
            cv.notify_one();
            spawn
        };
        if need_worker {
            let shared = Arc::clone(&self.inner);
            match thread::Builder::new().name(self.name.to_string()).spawn(move || worker_loop(&shared)) {
                Ok(handle) => self.handles.lock().unwrap_or_else(|e| e.into_inner()).push(handle),
                Err(_) => {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.workers_spawned = st.workers_spawned.saturating_sub(1);
                }
            }
        }
        Ok(())
    }

    fn snapshot(&self) -> Value {
        let st = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        let oldest_s = st.queue.front().map(|(at, _)| (at.elapsed().as_secs_f64() * 10.0).round() / 10.0).unwrap_or(0.0);
        json!({"jobs": st.queue.len(), "oldest_s": oldest_s, "bound": self.queue_bound, "workers": self.max_workers, "submitted": st.submitted, "refused": st.refused, "ran": st.ran})
    }

    fn shutdown(&self) {
        {
            let mut st = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.queue.clear();
            self.inner.1.notify_all();
        }
        for handle in std::mem::take(&mut *self.handles.lock().unwrap_or_else(|e| e.into_inner())) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shared: &Arc<(Mutex<LaneState>, Condvar)>) {
    let (lock, cv) = &**shared;
    loop {
        let job = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some((_, job)) = st.queue.pop_front() { break Some(job); }
                if st.closed { break None; }
                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(job) = job else { return };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        lock.lock().unwrap_or_else(|e| e.into_inner()).ran += 1;
    }
}

/// Dual-lane (short + slow) bounded after-work executor owned by [`crate::duty::HooksDuty`].
pub struct AfterPool { short: LanePool, slow: LanePool }

impl AfterPool {
    pub fn new(cfg: AfterPoolConfig) -> Self {
        Self {
            short: LanePool::new("hook-after", cfg.short_workers, cfg.queue_bound, cfg.queue_age),
            slow: LanePool::new("hook-after-slow", cfg.slow_workers, cfg.queue_bound, cfg.queue_age),
        }
    }

    pub fn try_submit(&self, lane: AfterLane, job: impl FnOnce() + Send + 'static) -> Result<(), Saturated> {
        match lane { AfterLane::Short => self.short.try_submit(Box::new(job)), AfterLane::Slow => self.slow.try_submit(Box::new(job)) }
    }

    pub fn short_snapshot(&self) -> Value { self.short.snapshot() }
    pub fn slow_snapshot(&self) -> Value { self.slow.snapshot() }
    pub fn shutdown(&self) { self.short.shutdown(); self.slow.shutdown(); }
}

impl Drop for AfterPool {
    fn drop(&mut self) { self.shutdown(); }
}
