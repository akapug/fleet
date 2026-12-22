
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use fleetd_bones::bnw::{Rows, Tell};

/// One setting's value as the fleet catalog resolves it (the settings file over the shipped default); Null when unknown.
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;
pub type Relaunch = Arc<dyn Fn(&str, &[String]) -> (Option<i32>, String) + Send + Sync>;

/// What the front binds for these bodies. `None` is a seam this server does not bind; each body says so.
#[derive(Clone)]
pub struct Seams {
    pub setting: Setting,
    pub relaunch: Option<Relaunch>,
    pub tell: Option<Tell>,
    pub rows: Option<Rows>,
}

impl Seams {
    pub(crate) fn relaunch(&self, seat: &str, words: &[String]) -> (Option<i32>, String) {
        match &self.relaunch {
            Some(f) => f(seat, words),
            None => (None, "no relaunch is bound here".into()),
        }
    }
}

pub(crate) fn num(s: &Setting, key: &str, default: f64) -> f64 {
    s(key).as_f64().filter(|v| v.is_finite()).unwrap_or(default)
}

/// A switch: true only when the catalog says true (an unreadable switch is not consent).
pub(crate) fn on(s: &Setting, key: &str) -> bool {
    s(key).as_bool().unwrap_or(false)
}

pub(crate) fn words(s: &Setting, key: &str) -> Vec<String> {
    match s(key) {
        Value::Array(items) => items.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn text(s: &Setting, key: &str) -> String {
    s(key).as_str().unwrap_or("").trim().to_owned()
}

pub(crate) fn epoch(at: SystemTime) -> f64 {
    at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub(crate) fn now_epoch() -> f64 {
    fleetd_bones::clock::now_utc().as_unix_f64()
}

/// A consumer's own record under `<global>/.state/<name>`: absent is None, a file that does not read is Err.
pub(crate) fn read_record(path: &std::path::Path) -> Result<Option<Value>, String> {
    match crate::wake::read::read_regular(path)? {
        None => Ok(None),
        Some(bytes) => fleetd_infra::json::decode::<Value>(&bytes).map(Some).map_err(|e| format!("unreadable ({e})")),
    }
}

pub(crate) fn write_record(path: &std::path::Path, doc: &Value) -> Result<(), String> {
    crate::wake::write_atomic_json(path, doc)
}

/// Write a consumer's record only when it moved: a pass that changed nothing writes nothing, and an empty record is not
/// created (the clock at rest leaves the tree as it found it).
pub(crate) fn keep_record(path: &std::path::Path, doc: &Value) -> Result<(), String> {
    let empty = doc.as_object().is_some_and(|m| m.iter().all(|(k, v)| k == "v" || v.as_object().is_some_and(serde_json::Map::is_empty)));
    match read_record(path) {
        Ok(Some(current)) if current == *doc => Ok(()),
        Ok(None) if empty => Ok(()),
        _ => write_record(path, doc),
    }
}

pub type Emitted = (String, String, Value);

pub trait Pass: Send {
    /// One pass at `now`: the events it emits.
    fn tick(&mut self, now: f64) -> Vec<Emitted>;
    fn why(&self) -> Option<String>;
}

/// Where a pass's events are folded besides the kernel's ring: its projection's state.
pub(crate) type Fold = Box<dyn Fn(&str, f64, &Value) + Send>;

/// The clock body of a `Pass`: it runs at start and then every `look_key` seconds, read at each run.
pub(crate) struct Tick<P: Pass> {
    pub pass: P,
    pub setting: Setting,
    pub look_key: &'static str,
    pub look_default: f64,
    pub fold: Fold,
}

impl<P: Pass> Body for Tick<P> {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(num(&self.setting, self.look_key, self.look_default).max(1.0)));
        let now = epoch(ctx.now);
        let out = self.pass.tick(now);
        for (etype, key, data) in &out {
            (self.fold)(etype, now, data);
            ctx.emit(etype, key, data.clone());
        }
        match (self.pass.why(), out.is_empty()) {
            (Some(why), _) => Outcome::Failed(why),
            (None, true) => Outcome::Unchanged,
            (None, false) => Outcome::Changed,
        }
    }
}

/// One finished pass on a [`Worker`]: its events, and why it read or acted short.
type Answer = (Vec<Emitted>, Option<String>);

pub(crate) struct Worker<P: Pass + 'static> {
    pass: Arc<Mutex<P>>,
    name: &'static str,
    setting: Setting,
    look_key: &'static str,
    look_default: f64,
    fold: Fold,
    busy: Arc<std::sync::atomic::AtomicBool>,
    last: Arc<Mutex<Option<Answer>>>,
}

impl<P: Pass + 'static> Worker<P> {
    pub(crate) fn new(pass: P, name: &'static str, setting: Setting, look_key: &'static str, look_default: f64, fold: Fold) -> Self {
        Worker { pass: Arc::new(Mutex::new(pass)), name, setting, look_key, look_default, fold, busy: Arc::default(), last: Arc::default() }
    }

    /// The last finished pass's answer, taken once.
    fn take(&self) -> Option<Answer> {
        hold(&self.last).take()
    }

    /// Ok(false) while a pass runs or its answer has not yet been booked.
    fn start(&self, now: f64) -> Result<bool, String> {
        use std::sync::atomic::Ordering;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Ok(false);
        }
        // The previous worker may have published between run's take and our claim of busy.
        if hold(&self.last).is_some() {
            self.busy.store(false, Ordering::SeqCst);
            return Ok(false);
        }
        let (pass, busy, last, name) = (Arc::clone(&self.pass), Arc::clone(&self.busy), Arc::clone(&self.last), self.name);
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut pass = hold(&pass);
                let out = pass.tick(now);
                (out, pass.why())
            })).unwrap_or_else(|_| (Vec::new(), Some(format!("the {name} worker panicked"))));
            *hold(&last) = Some(answer);
            busy.store(false, Ordering::SeqCst);
        });
        spawned.map(|_| true).map_err(|e| {
            self.busy.store(false, Ordering::SeqCst);
            format!("the {name} worker did not start: {e}")
        })
    }
}

impl<P: Pass + 'static> Body for Worker<P> {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(num(&self.setting, self.look_key, self.look_default).max(1.0)));
        let now = epoch(ctx.now);
        let outcome = match self.take() {
            Some((out, why)) => {
                for (etype, key, data) in &out {
                    (self.fold)(etype, now, data);
                    ctx.emit(etype, key, data.clone());
                }
                match (why, out.is_empty()) {
                    (Some(why), _) => Outcome::Failed(why),
                    (None, true) => Outcome::Unchanged,
                    (None, false) => Outcome::Changed,
                }
            }
            None => Outcome::Unchanged,
        };
        match self.start(now) {
            Ok(_) => outcome,
            Err(e) => Outcome::Failed(e),
        }
    }
}

/// A projection `fleet q <name>` reads: a state its job folds, queried with the reader's args and now.
pub(crate) struct Projection<S: Send> {
    pub state: Arc<Mutex<S>>,
    pub query: fn(&S, &[String], f64) -> Vec<String>,
}

impl<S: Send> Body for Projection<S> {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some((self.query)(&hold(&self.state), args, now_epoch()))
    }
}

/// Mount a projection read on demand (no input, no deadline: it never wakes the clock).
pub(crate) fn project<S: Send + 'static>(bones: &Bones, name: &str, doc: &str, state: Arc<Mutex<S>>,
                                         query: fn(&S, &[String], f64) -> Vec<String>) -> Result<(), String> {
    bones.project(name, 2, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(),
                                   body: Box::new(Projection { state, query }) })
}

/// Per-pass process census snapshot shared by seat-clock passes (`seat-harness`, `seat-memory`):
/// `None` outside a tick, `Some(None)` inside a tick before the first seat asks, `Some(Some(census))`
/// once walked for this tick, and cleared when the [`PassGuard`] drops.
#[derive(Default)]
pub(crate) struct PassCensus(Mutex<Option<Option<crate::census::Census>>>);

/// RAII guard returned by a clock pass's reader while one tick walks all registered seats.
pub struct PassGuard<'a>(&'a Mutex<Option<Option<crate::census::Census>>>);

impl Drop for PassGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl PassCensus {
    pub(crate) fn enter(&self) -> PassGuard<'_> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
        PassGuard(&self.0)
    }

    pub(crate) fn with<T>(&self, duty: &SeatsDuty, f: impl FnOnce(&crate::census::Census) -> T) -> T {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.as_mut() {
            return f(slot.get_or_insert_with(|| duty.census_now()));
        }
        drop(g);
        f(&duty.census_now())
    }

    pub(crate) fn seat_process_rows(&self, duty: &SeatsDuty, seat: &str) -> Vec<crate::lifecycle::ProcessRow> {
        self.with(duty, |c| {
            c.rows.iter().filter(|r| r.seat.as_deref() == Some(seat)).map(|r| crate::lifecycle::ProcessRow {
                pid: i64::from(r.pid), session: r.session.clone(), pane: r.pane.clone(), child: r.child, headless: r.headless,
                cli: r.cli, seat: r.seat.clone(), home: r.home.clone(), comm: Some(r.comm.clone()),
            }).collect()
        })
    }
}

/// Mount every body of group B on `bones` over `duty`'s tree, with the seams the front binds; `gates` is the planner's
/// api-credit fallback verdict the reserve park reads (reservepark.rs, THE FALLBACK), None where it is not bound.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams, gates: Option<crate::reservepark::CreditGates>) -> Result<(), String> {
    crate::reservepark::mount(bones, Arc::clone(&duty), seams.clone(), gates).map_err(|e| format!("duty 2 reserve-park: {e}"))?;
    crate::restlive::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-affects: {e}"))?;
    crate::seatmem::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-memory: {e}"))?;
    crate::harnessver::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-harness: {e}"))?;
    crate::orcaroll::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 orca-roll: {e}"))?;
    let land_runs = duty.fold_setting(crate::seatvalue::LAND_RUNS_KEY);
    let land_runs = crate::seatvalue::land_runs_path(land_runs.as_ref().and_then(serde_json::Value::as_str), duty.fleet_global());
    crate::seatvalue::mount(bones, duty.fleet_global(), &land_runs).map_err(|e| format!("duty 2 seat-value: {e}"))?;
    crate::moodsub::mount(bones, duty.fleet_global(), duty.state_root(), duty.chat_dir(), seams).map_err(|e| format!("duty 2 mood: {e}"))
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A pass that holds until released, as the Orca roll's report and asks did (26-46 s a look).
    struct Slow {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Pass for Slow {
        fn tick(&mut self, now: f64) -> Vec<Emitted> {
            let _ = self.entered.send(());
            let _ = self.release.recv_timeout(Duration::from_secs(60));
            vec![("seat.slow".to_owned(), "k".to_owned(), serde_json::json!({"now": now}))]
        }
        fn why(&self) -> Option<String> {
            None
        }
    }

    #[test]
    fn a_slow_pass_never_holds_the_clock_and_its_answer_is_booked_by_a_later_look() {
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        let setting: Setting = Arc::new(|_: &str| Value::Null);
        let w = Worker::new(Slow { entered: entered_tx, release }, "slow-pass", setting, "bones.slow.look_s", 60.0, Box::new(|_, _, _| {}));
        let first = w.start(100.0);
        let in_pass = entered.recv_timeout(Duration::from_secs(30)).is_ok();
        let second = w.start(130.0);
        let booked_while_running = w.take();
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while w.busy.load(std::sync::atomic::Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        // The worker finished after the look's empty take but before its start. Its answer still owns the slot.
        assert_eq!(w.start(140.0), Ok(false), "a second pass could overwrite the unbooked answer");
        let booked = w.take();
        assert_eq!(first, Ok(true), "the first look starts a worker");
        assert!(in_pass, "the look returned while its pass still runs on the worker");
        assert_eq!(second, Ok(false), "a look while the pass runs starts no second one");
        assert!(booked_while_running.is_none(), "nothing is booked before the pass answers");
        let (out, why) = booked.expect("the pass's answer is booked");
        assert_eq!((out.len(), out[0].0.as_str(), why), (1, "seat.slow", None));
        assert!(w.take().is_none(), "an answer is booked once");
    }
}
