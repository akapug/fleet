use super::board::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Shape {
    pub verb: &'static str,
    pub project: Option<String>,
    pub all: bool,
    /// The two files a person writes and reads back at once, as this ask found them: the settings, and the colours of the press "Declare a budget".
    pub written: [Option<(std::time::SystemTime, u64)>; 2],
}

impl Shape {
    fn same_ask(&self, other: &Shape) -> bool {
        self.verb == other.verb && self.project == other.project && self.all == other.all
    }
}

struct FlightState {
    done: bool,
    got: Option<Result<Value, String>>,
    stage: String,
}

struct Flight {
    state: std::sync::Mutex<FlightState>,
    cv: std::sync::Condvar,
    started: f64,
}

struct LastBoard {
    completed_at: f64,
    got: Value,
}

#[derive(Default)]
struct BudgetInner {
    flights: std::sync::Mutex<std::collections::HashMap<Shape, Arc<Flight>>>,
    last: std::sync::Mutex<std::collections::HashMap<Shape, LastBoard>>,
    budget_s: std::sync::Mutex<Option<f64>>,
    fresh_s: std::sync::Mutex<Option<f64>>,
}

#[derive(Clone, Default)]
pub struct Budget {
    inner: Arc<BudgetInner>,
}

/// Default seconds a board call waits for its worker before answering the held board (or warming).
pub const BOARD_BUDGET_S: f64 = 8.0;
/// The longest wait a cold board call (no last board of this shape held, e.g. just after a restart) makes for its worker
/// before answering `board_warming`. `set_budget_s` clamps to it, and a cold call never waits past it either.
pub const BOARD_BUDGET_MAX_S: f64 = 25.0;
/// Default seconds a repeat board call of one shape is answered by the last completed board.
pub const BOARD_FRESH_S: f64 = 30.0;
const HELD_YOUNG_S: f64 = 120.0;
const HELD_WAIT_S: f64 = 1.0;

impl Budget {
    /// Test-only override for the board wait budget (clamped to 25 s).
    pub fn set_budget_s(&self, secs: f64) {
        let v = if secs.is_finite() && secs > 0.0 { secs.min(BOARD_BUDGET_MAX_S) } else { BOARD_BUDGET_S };
        *self.inner.budget_s.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
    }

    /// Test-only override for the board fresh-cache window (0 reads every call; clamped to 900 s).
    pub fn set_fresh_s(&self, secs: f64) {
        const BOARD_FRESH_MAX_S: f64 = 900.0;
        let v = if secs.is_finite() && secs >= 0.0 { secs.min(BOARD_FRESH_MAX_S) } else { BOARD_FRESH_S };
        *self.inner.fresh_s.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
    }

    pub(crate) fn budget_s(&self) -> f64 {
        self.inner.budget_s.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(BOARD_BUDGET_S)
    }

    pub(crate) fn fresh_s(&self) -> f64 {
        self.inner.fresh_s.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(BOARD_FRESH_S)
    }
}

/// What one bounded call answers.
pub enum Bounded {
    /// The worker answered within the budget: the board, or why it did not read.
    Done(Result<Value, String>),
    /// Past the budget and a board of this shape had completed: that board, and the stale note to set on it.
    Stale { got: Value, stale: Value },
    /// Past the budget and no board of this shape has completed yet: the worker is still running.
    Warming { stage: String, cause: String },
}

/// How a running compute names the stage it is in (for the stale and warming answers).
pub(crate) type Stage<'a> = &'a dyn Fn(&str);

use fleetd_infra::time::now_epoch as unix_now;

fn budget_text(budget_s: f64) -> String {
    if budget_s.fract() == 0.0 { format!("{}", budget_s as i64) } else { format!("{budget_s}") }
}

impl Budget {
    /// Run (or join) the shape's one worker and wait at most `budget_s` seconds for it. A board this shape
    /// completed within `fresh_s` seconds answers the call as it stands, worker running or none: the held doc
    /// carries its own `at`, so its age is never hidden, and its inputs were already held to their own bounds
    /// (30 s census TTL and the rest) when it was computed.
    pub(crate) fn run(
        &self,
        shape: Shape,
        budget_s: f64,
        fresh_s: f64,
        now: f64,
        deadline_param: Option<std::time::Instant>,
        compute: impl FnOnce(Stage<'_>) -> Result<Value, String> + Send + 'static,
    ) -> Bounded {
        let held = self
            .inner
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&shape)
            .map(|l| (l.completed_at, l.got.clone()));
        let mut budget_s = budget_s;
        if let Some((at, got)) = held {
            if fresh_s > 0.0 && now - at <= fresh_s {
                return Bounded::Done(Ok(got));
            }
            if now - at <= HELD_YOUNG_S {
                budget_s = budget_s.min(HELD_WAIT_S);
            }
        } else if budget_s < BOARD_BUDGET_MAX_S {
            budget_s = BOARD_BUDGET_MAX_S;
        }
        let flight = {
            let mut flights = self.inner.flights.lock().unwrap_or_else(|e| e.into_inner());
            match flights.get(&shape) {
                Some(f) => Arc::clone(f),
                None => {
                    let f = Arc::new(Flight {
                        state: std::sync::Mutex::new(FlightState { done: false, got: None, stage: "starting".to_owned() }),
                        cv: std::sync::Condvar::new(),
                        started: now,
                    });
                    flights.insert(shape.clone(), Arc::clone(&f));
                    let (fw, sh, inner) = (Arc::clone(&f), shape.clone(), Arc::clone(&self.inner));
                    let spawned = std::thread::Builder::new().name("capacity-board".into()).spawn(move || {
                        let set_stage = |text: &str| {
                            if let Ok(mut st) = fw.state.lock() {
                                st.stage = text.to_owned();
                            }
                        };
                        let stage: Stage<'_> = &set_stage;
                        // A panic inside the board read must never leave this shape's flight unfinished (no
                        // later call could ever start a worker for it again): turn it into the board's refusal.
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("capacity-board", || compute(stage))))
                            .unwrap_or_else(|_| Err("the capacity board worker panicked".to_owned()));
                        if let Ok(ref got) = res {
                            let mut last = inner.last.lock().unwrap_or_else(|e| e.into_inner());
                            last.retain(|k, _| !k.same_ask(&sh));
                            last.insert(sh.clone(), LastBoard { completed_at: unix_now(), got: got.clone() });
                        }
                        // Leave the map before marking done: a caller arriving after this pass finds no flight
                        // and starts a new worker, while every caller already waiting on this flight gets the
                        // answer from its state (cloned, never taken, so a joiner after `done` sees it too).
                        {
                            let mut flights = inner.flights.lock().unwrap_or_else(|e| e.into_inner());
                            if flights.get(&sh).is_some_and(|cur| Arc::ptr_eq(cur, &fw)) {
                                flights.remove(&sh);
                            }
                        }
                        {
                            let mut st = fw.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.got = Some(res);
                            st.done = true;
                        }
                        fw.cv.notify_all();
                    });
                    if let Err(e) = spawned {
                        let mut flights = self.inner.flights.lock().unwrap_or_else(|e| e.into_inner());
                        if flights.get(&shape).is_some_and(|cur| Arc::ptr_eq(cur, &f)) {
                            flights.remove(&shape);
                        }
                        drop(flights);
                        return Bounded::Done(Err(format!("no capacity board worker thread: {e}")));
                    }
                    f
                }
            }
        };
        let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(budget_s.max(0.0));
        let deadline = deadline.min(deadline_param.unwrap_or(deadline));
        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.done {
                return Bounded::Done(st.got.clone().unwrap_or_else(|| Err("the board worker left no answer".into())));
            }
            let now_i = std::time::Instant::now();
            if now_i >= deadline {
                break;
            }
            let (g, r) = flight.cv.wait_timeout(st, deadline - now_i).unwrap_or_else(|e| e.into_inner());
            st = g;
            if r.timed_out() && !st.done {
                break;
            }
        }
        let stage = st.stage.clone();
        drop(st);
        let age = (unix_now() - flight.started).max(0.0).round() as i64;
        let cause = format!(
            "{stage} did not answer within {}s (board budget; started {}s ago); it keeps running and leaves its board for the next call",
            budget_text(budget_s),
            age
        );
        let last = self
            .inner
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k.same_ask(&shape))
            .map(|(_, l)| (l.completed_at, l.got.clone()));
        match last {
            Some((at, got)) => {
                let age_s = (unix_now() - at).max(0.0).floor() as i64;
                Bounded::Stale { got, stale: json!({"completed_at": at, "age_s": age_s, "why": cause}) }
            }
            None => Bounded::Warming { stage, cause },
        }
    }
}
