
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome, Spent};
use fleetd_bones::Bones;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use fleetd_bones::bnw::{Rows, Tell};

/// One setting's value as the fleet catalog resolves it (the settings file over the shipped default); Null when unknown.
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;
pub type Relaunch = Arc<dyn Fn(&str, &[String]) -> (Option<i32>, String) + Send + Sync>;

/// One change that came to main: the seat that brought it, the commit it handed in (the one on main when it went past the
/// landing) and when.
#[derive(Debug, Clone)]
pub struct Land {
    pub seat: String,
    pub tip: String,
    pub at_ms: u64,
}

/// "What landed", as the landing's logs say it: every change, a project's oldest first, and why some or all of it is UNKNOWN.
/// The reader is the landing engine's and is handed in (fleetd-console `seat_lands`), so this crate does not build against it.
pub type Lands = Arc<dyn Fn() -> (Vec<Land>, Option<String>) + Send + Sync>;

/// What the front binds for these bodies. `None` is a seam this server does not bind; each body says so.
#[derive(Clone)]
pub struct Seams {
    pub setting: Setting,
    pub relaunch: Option<Relaunch>,
    pub tell: Option<Tell>,
    pub rows: Option<Rows>,
    pub lands: Option<Lands>,
    pub stood_down: Option<crate::healthtick::StoodDownFn>,
}

impl Seams {
    pub(crate) fn relaunch(&self, seat: &str, words: &[String]) -> (Option<i32>, String) {
        match &self.relaunch {
            Some(f) => f(seat, words),
            None => (None, "no relaunch is bound here".into()),
        }
    }

    /// A seat whose rest this pass has ended ([`SeatsDuty::after_rest`]), started through this relaunch if it is gone; one that
    /// may be down is said on `whys`.
    pub(crate) fn let_go(&self, duty: &SeatsDuty, seat: &str, now: f64, whys: &mut Vec<String>) -> crate::duty::AfterRest {
        let done = duty.after_rest(seat, now, &mut || match self.relaunch(seat, &[]) {
            (Some(rc), line) if rc != 0 => Err(line),
            _ => Ok(()),
        });
        whys.extend(done.left_down().map(|why| format!("{seat} {why}")));
        done
    }

    /// THE SECOND LOOK at the seats of a pass's record that did not read when their rest ended (`wake`): taken out of the
    /// record before the pass plans, so no step of its plan starts one, and asked again after its steps ([`Seams::look_again`]).
    pub(crate) fn unread(record: &mut serde_json::Map<String, Value>) -> Vec<(String, Value)> {
        let waiting: Vec<(String, Value)> = record.iter().filter(|(_, e)| e.get("wake").is_some()).map(|(seat, e)| (seat.clone(), e.clone())).collect();
        for (seat, _) in &waiting { record.remove(seat); }
        waiting
    }

    /// Ask again for each of `waiting` that no step of this pass took up. One that still does not read goes back into the
    /// record. -> the seats that were settled.
    pub(crate) fn look_again(&self, duty: &SeatsDuty, waiting: Vec<(String, Value)>, record: &mut serde_json::Map<String, Value>, now: f64, whys: &mut Vec<String>) -> Vec<String> {
        let mut settled = Vec::new();
        for (seat, entry) in waiting {
            if !record.contains_key(&seat) && self.let_go(duty, &seat, now, whys).unread() {
                record.insert(seat, entry);
            } else {
                settled.push(seat);
            }
        }
        settled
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

/// One finished pass on a [`Worker`]: its events, why it read or acted short, and what it spent.
struct Answer {
    out: Vec<Emitted>,
    why: Option<String>,
    spent: Spent,
}

pub(crate) struct Worker<P: Pass + 'static> {
    pass: Arc<Mutex<P>>,
    name: &'static str,
    setting: Setting,
    look_key: &'static str,
    look_default: f64,
    fold: Fold,
    /// When the pass now running began; None while none runs.
    since: Arc<Mutex<Option<Instant>>>,
    last: Arc<Mutex<Option<Answer>>>,
}

impl<P: Pass + 'static> Worker<P> {
    pub(crate) fn new(pass: P, name: &'static str, setting: Setting, look_key: &'static str, look_default: f64, fold: Fold) -> Self {
        Worker { pass: Arc::new(Mutex::new(pass)), name, setting, look_key, look_default, fold, since: Arc::default(), last: Arc::default() }
    }

    /// The last finished pass's answer, taken once.
    fn take(&self) -> Option<Answer> {
        hold(&self.last).take()
    }

    /// How long the pass now running has run.
    fn running(&self) -> Option<Duration> {
        hold(&self.since).map(|at| at.elapsed())
    }

    /// Ok(false) while a pass runs or its answer has not yet been booked.
    fn start(&self, now: f64) -> Result<bool, String> {
        let mut since = hold(&self.since);
        // A finished pass publishes its answer before it clears `since`, so no unbooked answer is missed here.
        if since.is_some() || hold(&self.last).is_some() {
            return Ok(false);
        }
        let (pass, running, last, name) = (Arc::clone(&self.pass), Arc::clone(&self.since), Arc::clone(&self.last), self.name);
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let (answer, spent) = fleetd_infra::dutyio::fold(name, || Spent::of(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut pass = hold(&pass);
                let out = pass.tick(now);
                (out, pass.why())
            }))));
            let (out, why) = answer.unwrap_or_else(|_| (Vec::new(), Some(format!("the {name} worker panicked"))));
            *hold(&last) = Some(Answer { out, why, spent });
            *hold(&running) = None;
        }).map_err(|e| format!("the {name} worker did not start: {e}"))?;
        // Set under the lock taken above: the worker clears it only after this.
        *since = Some(Instant::now());
        Ok(true)
    }
}

impl<P: Pass + 'static> Body for Worker<P> {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let look = fleetd_infra::time::safe_duration_secs(num(&self.setting, self.look_key, self.look_default).max(1.0));
        ctx.wake_in(look);
        let now = epoch(ctx.now);
        let outcome = match self.take() {
            Some(Answer { out, why, spent }) => {
                ctx.worker_spent(spent);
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
            None => match self.running() {
                Some(ran) if ran >= look => {
                    let bound = if self.look_key.is_empty() {
                        format!("{:.0} s", look.as_secs_f64())
                    } else {
                        format!("{} {:.0} s", self.look_key, look.as_secs_f64())
                    };
                    Outcome::Failed(format!("the {} worker has run for {:.0} s, past its look ({bound}); no second pass starts while it runs",
                                            self.name, ran.as_secs_f64()))
                }
                _ => Outcome::Unchanged,
            },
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

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams, gates: Option<crate::reservepark::CreditGates>, left: Option<crate::nothingleft::Doors>, mood: crate::moodsub::MoodDoors) -> Result<(), String> {
    crate::reservepark::mount(bones, Arc::clone(&duty), seams.clone(), gates, left).map_err(|e| format!("duty 2 reserve-park: {e}"))?;
    crate::restlive::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-affects: {e}"))?;
    crate::restweekly::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 rest-weekly: {e}"))?;
    crate::seatmem::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-memory: {e}"))?;
    crate::harnessver::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-harness: {e}"))?;
    crate::orcaroll::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 orca-roll: {e}"))?;
    crate::relaunchwatch::mount_unified_projection(bones, duty.fleet_global().to_path_buf(), duty.seat_register().records_dir().to_path_buf())
        .map_err(|e| format!("duty 2 relaunch-watch: {e}"))?;
    crate::facemirror::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 face-mirror: {e}"))?;
    crate::moodsub::mount_with_doors(bones, duty.fleet_global(), duty.state_root(), duty.chat_dir(), seams, mood).map_err(|e| format!("duty 2 mood: {e}"))
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::sync::mpsc;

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
        crate::testwait::until("the slow pass's worker ends", || w.running().is_none().then_some(()));
        // The worker finished after the look's empty take but before its start. Its answer still owns the slot.
        assert_eq!(w.start(140.0), Ok(false), "a second pass could overwrite the unbooked answer");
        let booked = w.take();
        assert_eq!(first, Ok(true), "the first look starts a worker");
        assert!(in_pass, "the look returned while its pass still runs on the worker");
        assert_eq!(second, Ok(false), "a look while the pass runs starts no second one");
        assert!(booked_while_running.is_none(), "nothing is booked before the pass answers");
        let Answer { out, why, .. } = booked.expect("the pass's answer is booked");
        assert_eq!((out.len(), out[0].0.as_str(), why), (1, "seat.slow", None));
        assert!(w.take().is_none(), "an answer is booked once");
    }

    const JOB: &str = "q:worker-under-test";

    /// A clock that looks at `pass` every second.
    fn clock_over(tag: &str, pass: impl Pass + 'static) -> (Bones, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("fleet-worker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let bones = Bones::start(&root).expect("bones");
        let setting: Setting = Arc::new(|_: &str| Value::Null);
        let body = Box::new(Worker::new(pass, "worker-under-test", setting, "bones.under_test.look_s", 1.0, Box::new(|_, _, _| {})));
        bones.project("worker-under-test", 2, Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: "a pass on a worker".into(), body }).expect("mount");
        (bones, root)
    }

    /// The first look that answers as `want` says; None when none did before the wait's end.
    fn look_that(bones: &Bones, want: impl Fn(&Outcome) -> bool) -> Option<Outcome> {
        crate::testwait::seen(|| bones.job(JOB).and_then(|j| j.last).filter(|r| want(&r.outcome)).map(|run| run.outcome))
    }

    /// Its worker's CPU and bytes stand on the job's own row of `fleet q clock`, and never in the clock's cost, whose
    /// bars judge what the clock waited on.
    #[test]
    fn a_workers_cost_is_shown_on_its_job_and_not_as_the_clocks() {
        const BYTES: usize = 8 << 20;
        struct Reads(std::path::PathBuf);
        impl Pass for Reads {
            fn tick(&mut self, _: f64) -> Vec<Emitted> {
                let read = std::fs::read(&self.0).map_or(0, |b| b.len());
                vec![("seat.read".to_owned(), "k".to_owned(), serde_json::json!({"read": read}))]
            }
            fn why(&self) -> Option<String> {
                None
            }
        }
        let big = std::env::temp_dir().join(format!("fleet-worker-big-{}", std::process::id()));
        std::fs::write(&big, vec![b'x'; BYTES]).expect("big");
        let (bones, root) = clock_over("cost", Reads(big.clone()));
        let booked = look_that(&bones, |o| matches!(o, Outcome::Changed));
        let said = bones.cli(&["q", "clock", "--top", "500"].map(String::from)).lines;
        let clock_read = bones.job(JOB).and_then(|j| j.cost.read);
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&big);
        assert!(booked.is_some(), "no look booked the pass");
        let row = said.iter().find(|l| l.starts_with(JOB)).expect("the job's row");
        let worker = row.split_once("worker (off the clock) ").map(|(_, w)| w).unwrap_or_else(|| panic!("the worker's cost is not shown: {row}"));
        #[cfg(target_os = "linux")]
        {
            let mb: f64 = worker.split_once("rchar ").and_then(|(_, r)| r.split_once("MB")).and_then(|(n, _)| n.parse().ok()).unwrap_or_else(|| panic!("{row}"));
            assert!(mb >= 8.0, "the worker read {BYTES} bytes: {row}");
            assert!(clock_read.is_some_and(|r| r < BYTES as u64), "the worker's bytes were booked as the clock's: {clock_read:?}");
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (worker, clock_read);
    }

    /// Once it is past its look each look fails, naming the worker, and starts no second pass; when it ends its answer
    /// is booked and the job reads well again.
    #[test]
    fn a_pass_still_running_at_its_next_look_fails_until_it_ends() {
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        let (bones, root) = clock_over("late", Slow { entered: entered_tx, release });
        let began = entered.recv_timeout(Duration::from_secs(60)).is_ok();
        let late = look_that(&bones, |o| matches!(o, Outcome::Failed(_)));
        let second = entered.try_recv().is_ok();
        // Every pass answers from here on.
        drop(release_tx);
        let ended = look_that(&bones, |o| matches!(o, Outcome::Changed));
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(began, "the first look started a pass");
        let Some(Outcome::Failed(why)) = late else { panic!("no look failed while the pass ran on") };
        assert!(why.contains("worker-under-test") && why.contains("bones.under_test.look_s"), "{why}");
        assert!(!second, "a second pass started beside the late one");
        assert!(ended.is_some(), "the late pass's answer was never booked");
    }
}
