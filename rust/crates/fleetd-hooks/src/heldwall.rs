//! When `wall_ms == 0` (the documented rollback) or no hook deadline is attached, the step runs inline
//! synchronously with zero thread spawn. Otherwise the prompt waits at most `min(wall_ms, remaining_deadline)`;
//! a step past its wall is left behind within a bounded inflight cap (`STEP_INFLIGHT = 4`) and its late answer
//! is carried in a bounded per-session map (`STEP_HELD = 64`) for the session's next prompt.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

type Settings = BTreeMap<String, Value>;

const STEP_INFLIGHT: usize = 4;
const STEP_HELD: usize = 64;

pub(crate) const STORE_WALL_KEY: &str = "inject.store_wall_ms";
pub(crate) const STATE_WALL_KEY: &str = "inject.state_wall_ms";

/// Read the wall-time bound in milliseconds for `key`, returning `None` when the step should run inline
/// (`wall_ms == 0` or no active hook deadline).
pub(crate) fn step_wall(
    settings: &Settings,
    key: &str,
    default_ms: u64,
    deadline: Option<Instant>,
) -> Option<Duration> {
    let deadline = deadline?;
    let raw_ms = settings
        .get(key)
        .or_else(|| crate::facts::catalog_default(key))
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)))
        .unwrap_or(default_ms);
    if raw_ms == 0 {
        return None;
    }
    let left = deadline.saturating_duration_since(Instant::now());
    Some(Duration::from_millis(raw_ms).min(left))
}

struct CarryBox<T> {
    inflight: AtomicUsize,
    carried: Mutex<VecDeque<(String, T)>>,
}

impl<T> CarryBox<T> {
    fn new() -> Self {
        Self {
            inflight: AtomicUsize::new(0),
            carried: Mutex::new(VecDeque::new()),
        }
    }

    fn store_carry(&self, session: &str, value: T) {
        if session.is_empty() {
            return;
        }
        let mut q = self.carried.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|(s, _)| s != session);
        while q.len() >= STEP_HELD {
            q.pop_front();
        }
        q.push_back((session.to_string(), value));
    }

    fn take_carry(&self, session: &str) -> Option<T> {
        if session.is_empty() {
            return None;
        }
        let mut q = self.carried.lock().unwrap_or_else(|e| e.into_inner());
        let pos = q.iter().position(|(s, _)| s == session)?;
        q.remove(pos).map(|(_, v)| v)
    }

    fn try_acquire(&self) -> bool {
        let mut cur = self.inflight.load(Ordering::Acquire);
        loop {
            if cur >= STEP_INFLIGHT {
                return false;
            }
            match self.inflight.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
    }

    fn release(&self) {
        self.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Bounded wall-held runner for one named gather step (`"store"` or `"state"`).
pub(crate) struct HeldStep<T: Send + 'static> {
    name: &'static str,
    inner: Arc<CarryBox<T>>,
}

impl<T: Send + 'static> HeldStep<T> {
    pub(crate) fn new(name: &'static str) -> Self {
        Self {
            name,
            inner: Arc::new(CarryBox::new()),
        }
    }

    /// Take any carried late result for `session` (delivered once).
    pub(crate) fn take_carried(&self, session: &str) -> Option<T> {
        self.inner.take_carry(session)
    }

    /// Run `work` bounded by `wall`.
    /// - `wall == None`: runs inline synchronously, returns `(true, Some(result))`.
    /// - `wall == Some(d)`: runs on a bounded worker slot and waits up to `d`.
    ///   If it finishes in time, returns `(true, Some(result))`.
    ///   If it exceeds `d`, leaves it behind and saves its late completion for `session`'s next prompt,
    ///   returning `(false, None)`.
    ///   If all `STEP_INFLIGHT` slots are busy, returns `(false, None)` immediately without blocking.
    pub(crate) fn run<F>(&self, session: &str, wall: Option<Duration>, work: F) -> (bool, Option<T>)
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let Some(limit) = wall else {
            return (true, Some(work()));
        };
        if !self.inner.try_acquire() {
            return (false, None);
        }
        let (tx, rx) = mpsc::channel();
        let inner = Arc::clone(&self.inner);
        let sess = session.to_string();
        let duty = format!("whisper-{}", self.name);
        let spawned = std::thread::Builder::new()
            .name(duty.clone())
            .spawn(move || {
                struct DropGuard<'a, U>(&'a CarryBox<U>);
                impl<U> Drop for DropGuard<'_, U> {
                    fn drop(&mut self) {
                        self.0.release();
                    }
                }
                let _guard = DropGuard(&inner);
                let out = fleetd_infra::dutyio::fold(&duty, work);
                if let Err(mpsc::SendError(late)) = tx.send(out) {
                    inner.store_carry(&sess, late);
                }
            });
        if spawned.is_err() {
            self.inner.release();
            return (false, None);
        }
        match rx.recv_timeout(limit) {
            Ok(out) => (true, Some(out)),
            Err(_) => (false, None),
        }
    }
}

/// Process-wide held runner for the prompt state lane (`inject.state_wall_ms`).
pub(crate) fn state_step() -> &'static HeldStep<Option<crate::prompt_lanes::StateLane>> {
    static STEP: OnceLock<HeldStep<Option<crate::prompt_lanes::StateLane>>> = OnceLock::new();
    STEP.get_or_init(|| HeldStep::new("state"))
}

/// Process-wide held runner for the refusal tell's count (crate::refusaltell), under the state lane's wall.
pub(crate) fn refusal_step() -> &'static HeldStep<Option<crate::refusaltell::Tell>> {
    static STEP: OnceLock<HeldStep<Option<crate::refusaltell::Tell>>> = OnceLock::new();
    STEP.get_or_init(|| HeldStep::new("refusals"))
}

/// Process-wide held runner for the prompt JIT store resolve (`inject.store_wall_ms`).
pub(crate) fn store_step() -> &'static HeldStep<Vec<(fleetd_store::store_model::StoreEntry, f64)>> {
    static STEP: OnceLock<HeldStep<Vec<(fleetd_store::store_model::StoreEntry, f64)>>> = OnceLock::new();
    STEP.get_or_init(|| HeldStep::new("store"))
}
