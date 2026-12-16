//! Duty 2's resident bodies, group B, on duty 5's clock: the registrations of ledger/duty5.jsonl whose body is duty 2's
//! and answered `not_implemented: duty 2 has not built this body` on main 2b99849f (the front's census, 157 of 196):
//!
//!   kernel:tick:reserve-park          gen3 fleetd/bones/reservepark.py   (`reservepark`)
//!   kernel:tick:seat-affects          gen3 fleetd/bones/restlive.py      (`restlive`)
//!   kernel:tick:seat-memory           gen3 fleetd/bones/seatmem.py       (`seatmem`)
//!   kernel:source:seat-value-prices   gen3 fleetd/bones/seatvalue.py     (`seatvalue`)
//!   kernel:tail:seat-value-attribution, kernel:tail:seat-value-mood
//!   kernel:sub:mood-obligations       gen3 fleetd/bones/mood.py          (`moodsub`)
//!
//! Each module holds its gen3 module's rule; this file holds what they share: the seams the front binds (the settings
//! catalog, the kernel's relaunch, its keyed delivery, the task union) and the clock adapters. A seam the front leaves
//! unbound is said in the body's own words, as gen3 says it ("no relaunch is bound here"), never a silent success.
//! Settings are read at each pass through `Setting` (gen3 reads `setting(key)` at each pass, so a settings
//! write needs no restart); every key and default is the shipped catalog's (fleetd-store shipped_fleet.json).

use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use fleetd_bones::bnw::{Rows, Tell};

/// One setting's value as the fleet catalog resolves it (the settings file over the shipped default); Null when unknown.
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;
/// The kernel's bound relaunch (gen3 fleetd/bones/live.py `relaunch`): (seat, extra words) -> (rc, line).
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
    /// The relaunch, or gen3's unbound answer (`(None, "no relaunch is bound here")`).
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

/// gen3 `tokensource.family_word` over `capacity.provider_families`: the family a provider's pool is named for.
pub(crate) fn family_word(word: &str, s: &Setting) -> String {
    words(s, "capacity.provider_families")
        .iter()
        .filter_map(|w| w.split_once('=').map(|(p, f)| (p.trim().to_owned(), f.trim().to_owned())))
        .rfind(|(p, f)| !p.is_empty() && !f.is_empty() && p == word)
        .map_or_else(|| word.to_owned(), |(_, f)| f)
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

/// One event a pass emits, at the run's instant: gen3's (type, key, data).
pub type Emitted = (String, String, Value);

/// A pass on a look cadence: gen3's `Tick(name, look_s, watch.tick)`.
pub trait Pass: Send {
    /// One pass at `now`: the events it emits.
    fn tick(&mut self, now: f64) -> Vec<Emitted>;
    /// Why the last pass read or acted short (gen3 `watch.why`), or None.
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

/// Mount every body of group B on `bones` over `duty`'s tree, with the seams the front binds.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    crate::reservepark::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 reserve-park: {e}"))?;
    crate::restlive::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-affects: {e}"))?;
    crate::seatmem::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-memory: {e}"))?;
    crate::harnessver::mount(bones, Arc::clone(&duty), seams.clone()).map_err(|e| format!("duty 2 seat-harness: {e}"))?;
    crate::seatvalue::mount(bones, duty.fleet_global()).map_err(|e| format!("duty 2 seat-value: {e}"))?;
    crate::moodsub::mount(bones, duty.fleet_global(), seams).map_err(|e| format!("duty 2 mood: {e}"))
}
