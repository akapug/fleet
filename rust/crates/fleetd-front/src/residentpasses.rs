//! Duty 2's resident passes on duty 5's clock: the bodies gen3's compose mounts on a live resident (fleetd/compose.py),
//! each a registration of ledger/duty5.jsonl whose body is duty 2's. The logic is duty 2's own (fleetd-seats); this file
//! only adapts it to the clock (`fleetd_bones::clock::Body`) and reads its settings, at each run, through duty 11's
//! catalog (gen3 reads `setting(key)` at each pass, so a settings write needs no restart).

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_seats::cvsource::CvSessions;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, UNIX_EPOCH};

/// One setting's value as duty 11's fleet catalog resolves it (the file over the shipped default); Null when unknown.
#[derive(Clone)]
pub struct Setting(Arc<fleetd_store::SettingsDuty>);

impl Setting {
    pub fn from_duty(duty: Arc<fleetd_store::SettingsDuty>) -> Setting {
        Setting(duty)
    }

    /// The value, or None for a key the fold does not know (gen3's `lookup(key)` answering None).
    pub fn found(&self, key: &str) -> Option<Value> {
        self.0
            .fold()
            .get("fleet")
            .and_then(|p| p.lookup(key, None))
            .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
    }

    pub fn value(&self, key: &str) -> Value {
        self.found(key).unwrap_or(Value::Null)
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        self.value(key).as_f64()
    }

    pub fn text(&self, key: &str) -> Option<String> {
        self.value(key).as_str().map(str::to_owned)
    }
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `timer:kernel:source:cv` (gen3 fleetd/bones/sessions.py `CvSessions`): one unfrozen `cv ls --json --limit
/// bones.cv.rows` every `bones.cv.every_s`, bounded by `bones.read_timeout_s`, its TMPDIR `sessions.cv_tmpdir`, the cv
/// program `sessions.cv_exe`. Each session whose update moved is one `session.seen` event at its own instant. The read waits
/// at most `bones.cv.lock_wait_s` for another cv read's hub lock, since it waits on the clock's one thread; a refused read
/// (`sessions::CV_BUSY`) is tried again `bones.cv.busy_retry_s` later, not a whole `bones.cv.every_s` (12-07: a 30.8 s run
/// was the wrapper's 30 s lock wait behind cv-index).
pub struct CvSource {
    sessions: Arc<Mutex<CvSessions>>,
    setting: Setting,
}

impl Body for CvSource {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = self.setting.num("bones.cv.every_s").unwrap_or(0.0);
        let rows = self.setting.num("bones.cv.rows").unwrap_or(1.0).max(1.0) as u64;
        let timeout = fleetd_infra::time::safe_duration_secs(self.setting.num("bones.read_timeout_s").unwrap_or(60.0).max(1.0));
        let exe = self.setting.text("sessions.cv_exe").filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "cv".into());
        let tmpdir = self.setting.text("sessions.cv_tmpdir");
        let argv = ["ls", "--json", "--limit"].iter().map(|s| (*s).to_owned()).chain([rows.to_string()]).collect::<Vec<_>>();
        let lock_wait = self.setting.num("bones.cv.lock_wait_s").unwrap_or(2.0).max(0.0);
        let read = fleetd_seats::sessions::cv_run(&exe, &argv, tmpdir.as_deref(), Some(timeout), Some(lock_wait));
        let busy = matches!(&read, Err(why) if why == fleetd_seats::sessions::CV_BUSY);
        let (seen, why) = {
            let mut held = hold(&self.sessions);
            let seen = held.pass(read);
            (seen, held.why.clone())
        };
        for s in &seen {
            ctx.emit_at("session.seen", &s.key(), s.data(), fleetd_infra::time::safe_system_time(s.updated.max(0.0)));
        }
        if every > 0.0 {
            let retry = self.setting.num("bones.cv.busy_retry_s").unwrap_or(60.0).max(1.0);
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(if busy { retry.min(every) } else { every }));
        }
        match why {
            Some(why) => Outcome::Failed(why),
            None if seen.is_empty() => Outcome::Unchanged,
            None => Outcome::Changed,
        }
    }
}

/// `fleet q sessions` over the cv source's fold (gen3 `kernel.project("sessions", ...)`).
pub struct SessionsProjection(Arc<Mutex<CvSessions>>);

impl Body for SessionsProjection {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(hold(&self.0).query(args, fleetd_bones::clock::now_utc().as_unix_f64()))
    }
}

/// One owner push `(body, title, reference)`; true when a transport (or the digest) took it.
pub type PushFn = Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>;

/// The roots a seat pass reads: duty 2 over this front's roots, the chat store it posts into, the owner's channel.
#[derive(Clone)]
pub struct Roots {
    pub global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: PathBuf,
    pub seats: Arc<fleetd_seats::SeatsDuty>,
    pub push: PushFn,
}

/// seat-events' owner push (gen3 compose.py `mount_seat_events` `push`): duty 14's one notifier, kind `seat-stall`
/// from `seat-events`, the incident key as its reference.
pub fn owner_push_door(global: &Path) -> PushFn {
    let global = global.to_path_buf();
    Arc::new(move |body: &str, title: &str, reference: &str| {
        use fleetd_seats::seatevents::{PUSH_KIND, SENDER};
        fleetd_actuators::notify_cli::owner_push(&global, body, title, PUSH_KIND, SENDER, Some(reference))
    })
}

fn read_json(path: &Path) -> Option<Value> {
    fleetd_infra::fs::read_regular(path).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// One keyed machine row into `room` (a room name, or a DM lane `dm_room(to)` resolves) from `sender`, signed by the
/// front's machine key (gen3 chatread/post.py `machine_row`); a retry with the same key writes nothing new.
fn machine_post(roots: &Roots, sender: &str, room: &str, text: &str, key: &str) -> Result<bool, String> {
    let store = fleetd_chat::store::ChatStore::new(&roots.chat_dir, &roots.state_root).with_settings_root(&roots.global);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
    fleetd_chat::post::machine_row(&store, room, sender, text, seed.as_ref(), Some(key)).map(|_| true).map_err(|e| e.to_string())
}

/// The seat-events seams over one pass's snapshot: the register, verdicts and records read in one census walk, the
/// pane-progress document read once, settings read at the pass.
struct SeatEventsSeams {
    roots: Roots,
    setting: Setting,
    /// Per pass, never resident: dropped when the pass ends.
    reads: Vec<(String, Map<String, Value>, fleetd_seats::seatevents::SeatRead)>,
    progress: Value,
}

impl SeatEventsSeams {
    fn snapshot(roots: &Roots, setting: &Setting) -> Result<SeatEventsSeams, String> {
        use fleetd_seats::Fact;
        let mut reads = Vec::new();
        for r in roots.seats.seat_reads()? {
            let Ok((record, verdict, facts)) = r.read else { continue };
            let read = fleetd_seats::seatevents::SeatRead {
                state: verdict.state.to_owned(),
                reason: verdict.reason,
                saved_false: facts.saved == Fact::Bool(false),
                no_listener: facts.listener.as_word() == Some(fleetd_seats::state::LISTENER_NONE),
                hookless: facts.hookless == Fact::Bool(true),
                at_once: roots.seats.relaunch_at_once(&r.seat, Some(&record)),
            };
            reads.push((r.seat, record, read));
        }
        Ok(SeatEventsSeams {
            progress: read_json(&roots.global.join(".state").join("pane-progress.json")).unwrap_or(Value::Null),
            roots: roots.clone(),
            setting: setting.clone(),
            reads,
        })
    }
}

impl fleetd_seats::seatevents::Seams for SeatEventsSeams {
    fn names(&self) -> Vec<String> {
        self.reads.iter().map(|r| r.0.clone()).collect()
    }
    fn record(&self, seat: &str) -> Option<Map<String, Value>> {
        self.reads.iter().find(|r| r.0 == seat).map(|r| r.1.clone())
    }
    fn verdict(&self, seat: &str, _now: f64) -> Result<fleetd_seats::seatevents::SeatRead, String> {
        self.reads.iter().find(|r| r.0 == seat).map(|r| r.2.clone()).ok_or_else(|| "no verdict".into())
    }
    fn stalled_since(&self, seat: &str) -> Option<f64> {
        self.progress.get(seat)?.get("since").filter(|v| !v.is_boolean())?.as_f64()
    }
    fn archived(&self, seat: &str) -> bool {
        matches!(fleetd_seats::record::archive_read(&self.roots.global, seat), Ok(Some(rec)) if rec.get("ended").is_none_or(Value::is_null))
    }
    /// Duty 2's one paging order (fleetd-seats lead.rs `candidates`, gen3 ops.py `lead_candidates`): the room project's
    /// lead, the outbox project's lead, `seats.integrator_seat`, each resolved through its rest or rename stand-in, so a
    /// rested lead is never addressed and a project with no authored team still reaches a live name.
    fn leads(&self, _seat: &str, record: &Map<String, Value>) -> Vec<String> {
        self.roots.seats.lead_candidates(record, &|key| self.setting.found(key))
    }
    fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String> {
        machine_post(&self.roots, fleetd_seats::seatevents::SENDER, room, text, key)
    }
    /// The owner's channel the front binds (`Roots::push`, duty 14's notifier), as gen3 compose.py wires ownernotify.
    fn push(&self, body: &str, title: &str, reference: &str) -> Option<Result<bool, String>> {
        Some(Ok((self.roots.push)(body, title, reference)))
    }
}

/// `timer:pass:seat-events` (gen3 fleetd/seatevents.py `Owner`, compose.py `mount_seat_events`): one pass every
/// `seatevents.pass_every_s` while `seatevents.enabled` and `alive.teammates` are on.
pub struct SeatEventsPass {
    roots: Roots,
    setting: Setting,
}

impl Body for SeatEventsPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = self.setting.num("seatevents.pass_every_s").unwrap_or(300.0).max(1.0);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        let teammates = self.setting.value("alive.teammates").as_bool();
        if self.setting.value("seatevents.enabled").as_bool() != Some(true) || teammates != Some(true) {
            return Outcome::Unchanged;
        }
        let cfg = fleetd_seats::seatevents::Config {
            room: self.setting.text("seatevents.room").unwrap_or_else(|| "seats".into()),
            deaf_turn_s: self.setting.num("seatevents.deaf_turn_s").unwrap_or(0.0),
            teammates,
        };
        let seams = match SeatEventsSeams::snapshot(&self.roots, &self.setting) {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(why),
        };
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        seat_events_outcome(fleetd_seats::seatevents::Owner::new(&self.roots.global, seams).pass_once(now, &cfg))
    }
}

/// What one seat-events pass answers the clock.
fn seat_events_outcome(got: Result<fleetd_seats::seatevents::Report, String>) -> Outcome {
    match got {
        // An owed incident is a dead seat nobody was told of: the clock says so (`fleet q clock`), never "unchanged".
        Ok(r) if !r.owed.is_empty() => Outcome::Failed(format!(
            "{} seat incident(s) owed, no live name in the paging order: {}",
            r.owed.len(),
            r.owed.join(", ")
        )),
        Ok(r) if r.posted.is_empty() && r.paged.is_empty() => Outcome::Unchanged,
        Ok(_) => Outcome::Changed,
        Err(why) => Outcome::Failed(why),
    }
}

/// The DEAF wake's seams over this front's roots: the `fleet seat type` door (duty 2's one typer), the seat's lead
/// (duty 2's paging order, each name through its stand-in, never the seat itself), and a keyed machine row into
/// `seatevents.room` under the beacons label.
struct DeafWakeSeams<'a> {
    roots: &'a Roots,
    setting: &'a Setting,
}

impl fleetd_chat::deafwake::Seams for DeafWakeSeams<'_> {
    fn type_wake(&self, seat: &str, text: &str) -> fleetd_seats::duty::TypeAs {
        fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_chat::deafwake::SENDER, text)
    }
    fn arm(&self, seat: &str) -> String {
        let record = self.roots.seats.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
        fleetd_chat::beaconcensus::own_arm(&fleetd_chat::settings::Settings::new(&self.roots.global), &record, seat).said()
    }
    /// The first name in duty 2's paging order (the seat's register record through lead.rs `candidates`) that is not the
    /// seat itself: the same walk seat-events takes, so a rested lead is reached through its stand-in here too.
    fn lead(&self, seat: &str) -> Option<String> {
        let record = self.roots.seats.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
        self.roots.seats.lead_candidates(&record, &|key| self.setting.found(key)).into_iter().find(|l| !l.eq_ignore_ascii_case(seat))
    }
    fn post(&self, text: &str, key: &str) -> Result<bool, String> {
        let room = self.setting.text("seatevents.room").unwrap_or_else(|| "seats".into());
        machine_post(self.roots, fleetd_chat::deafwake::SENDER, &room, text, key)
    }
    /// The rerouter's candidate evidence (fleetd-chat reach.rs, 12-12 row 57716352): each named seat's
    /// `fleet seat state` word over duty 2's ONE census walk (`SeatsDuty::verdicts_now`, read only when a reroute is due), so a pass pays one walk
    /// however many seats the roster holds; a seat whose verdict does not read is simply absent.
    fn seat_states(&self, names: &[String]) -> std::collections::BTreeMap<String, String> {
        self.roots.seats.verdicts_now(names).into_iter().filter_map(|(seat, word)| word.ok().map(|w| (seat, w))).collect()
    }
}

/// The attended pass's pane side over this front's roots (gen3 `Beacons(verbs, panewake=waker_for(...))`): the seat's
/// record from duty 2's register, its turn from the state rule's own reader (so the waker and `fleet seat state` never
/// disagree), and the `fleet seat type` door, duty 2's one typer, under the beacons label.
struct BeaconPaneSeams<'a> {
    roots: &'a Roots,
    setting: &'a Setting,
    chat: Option<&'a fleetd_chat::ChatDuty>,
}

impl fleetd_chat::beaconpass::PaneSide for BeaconPaneSeams<'_> {
    fn record(&self, seat: &str) -> Option<Map<String, Value>> {
        let register = fleetd_seats::record::Register::new(self.roots.state_root.join("seats"), self.roots.global.join("seats"))
            .with_global_dir(self.roots.global.clone());
        register.get_map(seat).ok().flatten().filter(|r| r.get("error").is_none_or(Value::is_null))
    }
    fn mid_turn(&self, seat: &str, _record: &Map<String, Value>) -> Option<String> {
        if let Some(census) = self.chat.and_then(|c| c.cached_seat_census(seat)) {
            return self.roots.seats.mid_turn_with(seat, &census);
        }
        match self.roots.seats.verdict(seat) {
            Err(e) => Some(format!("its turn did not read ({e})")),
            Ok((_, facts)) if facts.program.as_word() != Some(fleetd_seats::state::RUNNING) => {
                Some(facts.details.get("program").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| "no live agent of this seat".to_owned()))
            }
            Ok((_, facts)) if facts.turn.as_word() == Some(fleetd_seats::state::TURN_BETWEEN) => None,
            Ok((_, facts)) => Some(facts.details.get("turn").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| "its turn is not between turns".to_owned())),
        }
    }
    fn type_line(&self, seat: &str, line: &str) -> fleetd_seats::duty::TypeAs {
        fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_chat::beaconcensus::SENDER, line)
    }
    fn setting(&self, key: &str) -> Value {
        self.setting.value(key)
    }
}

/// The post door's pane side (gen3 compose.py `posttime.bind_pane_wake(waker)`): the beacon pass's own pane seams, owned,
/// so duty 9's post door types a pane seat's read through the same `fleet seat type` door and the same census waker.
pub struct PostPaneSeams {
    roots: Roots,
    setting: Setting,
}

impl PostPaneSeams {
    pub fn new(roots: Roots, setting: Setting) -> Self {
        PostPaneSeams { roots, setting }
    }

    fn seams(&self) -> BeaconPaneSeams<'_> {
        BeaconPaneSeams { roots: &self.roots, setting: &self.setting, chat: None }
    }
}

impl fleetd_chat::beaconpass::PaneSide for PostPaneSeams {
    fn record(&self, seat: &str) -> Option<Map<String, Value>> {
        self.seams().record(seat)
    }
    fn mid_turn(&self, seat: &str, record: &Map<String, Value>) -> Option<String> {
        self.seams().mid_turn(seat, record)
    }
    fn type_line(&self, seat: &str, line: &str) -> fleetd_seats::duty::TypeAs {
        self.seams().type_line(seat, line)
    }
    fn setting(&self, key: &str) -> Value {
        self.setting.value(key)
    }
}

/// Bounded 1-in-flight off-clock worker state for [`BeaconPass`] (no collection fields).
#[derive(Default)]
struct BeaconWorkerState {
    stop: bool,
    pending: bool,
    running: bool,
    last_failure: Option<String>,
}

/// Dedicated single worker thread for [`BeaconPass`] (gen3 `fleetd/seats/beacons.py` `Pass`, `compose.py:1289`,
/// `fleetd/bones/seatwake.py:57`): keeps blocking pane typing (`seat_type_as`, ~3 s per Orca seat) and census I/O
/// off the single bones clock thread so sibling timers never stall behind it.
struct BeaconWorker {
    shared: Arc<(Mutex<BeaconWorkerState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Default for BeaconWorker {
    fn default() -> Self {
        Self { shared: Arc::new((Mutex::new(BeaconWorkerState::default()), Condvar::new())), handle: None }
    }
}

impl Drop for BeaconWorker {
    fn drop(&mut self) {
        {
            let mut st = hold(&self.shared.0);
            st.stop = true;
        }
        self.shared.1.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_beacon_pass_once(
    roots: &Roots,
    setting: &Setting,
    chat: &fleetd_chat::ChatDuty,
    poster: &fleetd_bones::Poster,
    reach_seams: &dyn fleetd_chat::deafwake::Seams,
) -> Result<bool, String> {
    let side = BeaconPaneSeams { roots, setting, chat: Some(chat) };
    let Some(posted) = chat.beacon_post(&side) else {
        return Err("duty 9 serves no beacon census on this front".into());
    };
    let mut failed = posted.failure();
    let mut moved = posted.moved();
    let mut parts = posted.parts.clone();
    let after_s = setting.num("beacons.deaf_wake_after_min").unwrap_or(0.0) * 60.0;
    // A held seat's waiting rows reach its lead unless seats.rest_rows_to says hold (fleetd-seats duty.rs ROWS_TO_KEY).
    let rows_to = setting.text(fleetd_seats::duty::ROWS_TO_KEY).unwrap_or_else(|| fleetd_seats::duty::ROWS_TO_DEFAULT.into());
    let held_to_lead = rows_to.trim() == "lead";
    if after_s > 0.0 || held_to_lead {
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let rows = posted.rep.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
        let seams = DeafWakeSeams { roots, setting };
        match parts.time("deafwake", || fleetd_chat::deafwake::sweep(&roots.global, &rows, now, after_s, held_to_lead, &seams)) {
            Ok(s) => moved |= !s.woke.is_empty() || !s.paged.is_empty() || !s.held_paged.is_empty(),
            Err(why) => failed = failed.or(Some(why)),
        }
    }
    // Duty 9's reach and review-wait clocks act on the same pass, through the same seams (fleetd-chat reach.rs).
    match parts.time("reach", || chat.sweep_reach(fleetd_bones::clock::now_utc().as_unix_f64(), reach_seams)) {
        Ok(s) => moved |= s.acted(),
        Err(why) => failed = failed.or(Some(why)),
    }
    // The pass's cost by part (fleetd-chat beaconpass.rs Parts): measured on this worker thread's CPU clock, written
    // to .state/beacon-pass-parts.json and emitted to the bones event ring as `beacon.pass.parts`.
    let _ = parts.publish(&roots.global, fleetd_bones::clock::now_utc().as_unix_f64());
    let _ = poster.post("beacon.pass.parts", "beacon-pass", parts.headline());
    match failed {
        Some(why) => Err(why),
        None => Ok(moved),
    }
}

/// `timer:pass:beacon-pass` (gen3 fleetd/seats/beacons.py `Pass`, compose.py:1289 BeaconPass): one attended `fleet beacons
/// --post` every `beacons.pass_every_s` while `beacons.pass_enabled` (fleetd-chat beaconpass.rs): each verdict onto its
/// roster row, each reachability edge to #seats once, the cardinality latch, the stopped records, and THE BEACON KEEPER,
/// every live seat with no live beacon typed its way back through `fleet seat type`. Then the DEAF wake (deafwake.rs: one
/// wake line and one lead row per DEAF episode past `beacons.deaf_wake_after_min`) over the same census rows, and duty 9's
/// reach and review-wait clocks (fleetd-chat reach.rs: `chat.reach_s`, `chat.review_reroute_s`).
///
/// The clock tick dispatches to one dedicated worker thread (`fleetd-beacon-pass`, 1-in-flight, coalesced) so blocking
/// pane typing (`seat_type_as`, ~3 s per Orca seat) never stalls sibling jobs on the bones clock thread.
pub struct BeaconPass {
    roots: Roots,
    setting: Setting,
    /// Duty 9 itself: its `fleet beacons` census, with its own wait plane as a wake path, so a seat whose wait is parked
    /// on this front is never read DEAF here.
    chat: Arc<fleetd_chat::ChatDuty>,
    poster: fleetd_bones::Poster,
    worker: BeaconWorker,
    /// Optional reach seams override (always `None` in production; tests inject a slow `type_wake` seam).
    reach_seams: Option<Arc<dyn fleetd_chat::deafwake::Seams + Send + Sync>>,
}

impl Body for BeaconPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = self.setting.num("beacons.pass_every_s").unwrap_or(300.0).max(60.0);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        if self.setting.value("beacons.pass_enabled").as_bool() != Some(true) {
            return Outcome::Unchanged;
        }
        let prior_failure = {
            let mut st = hold(&self.worker.shared.0);
            let err = st.last_failure.take();
            if st.running || st.pending {
                return err.map_or(Outcome::Unchanged, Outcome::Failed);
            }
            st.pending = true;
            err
        };
        if self.worker.handle.is_none() {
            let shared = Arc::clone(&self.worker.shared);
            let roots = self.roots.clone();
            let setting = self.setting.clone();
            let chat = Arc::clone(&self.chat);
            let poster = self.poster.clone();
            let override_seams = self.reach_seams.clone();
            match std::thread::Builder::new().name("fleetd-beacon-pass".into()).spawn(move || loop {
                {
                    let mut st = hold(&shared.0);
                    while !st.pending && !st.stop {
                        st = shared.1.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    if st.stop {
                        return;
                    }
                    st.pending = false;
                    st.running = true;
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let default_seams = DeafWakeSeams { roots: &roots, setting: &setting };
                    let seams: &dyn fleetd_chat::deafwake::Seams = override_seams.as_deref().map_or(&default_seams, |s| s);
                    run_beacon_pass_once(&roots, &setting, &chat, &poster, seams)
                }));
                let mut st = hold(&shared.0);
                st.running = false;
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(why)) => st.last_failure = Some(why),
                    Err(payload) => {
                        let detail = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic payload");
                        st.last_failure = Some(format!("beacon-pass worker panicked: {detail}"));
                    }
                }
            }) {
                Ok(handle) => self.worker.handle = Some(handle),
                Err(e) => {
                    hold(&self.worker.shared.0).pending = false;
                    return Outcome::Failed(format!("beacon-pass worker spawn: {e}"));
                }
            }
        }
        self.worker.shared.1.notify_one();
        prior_failure.map_or(Outcome::Changed, Outcome::Failed)
    }
}

/// The setting as the address watcher reads it: duty 11's fleet catalog at each read.
fn watcher_setting(setting: &Setting) -> fleetd_housekeeping::proxyaddr::Setting {
    let s = setting.clone();
    Arc::new(move |key: &str| s.value(key))
}

/// `timer:pass:proxyaddr` (gen3 compose.py `mount_loops` "proxyaddr", fleetd/proxyaddr.py Watcher): the address watcher's
/// thread owns the event source (the kernel's address groups) and its sweep; this pass is its clock row, one run per
/// `proxyaddr.sweep_s`, failed while the watcher is not running, has not completed a turn in two sweeps, or reads
/// UNKNOWN. Off (`proxyaddr.enabled`, read at start), or on a throwaway root (gen3: a compose with no task fold mounts no
/// loop; here, no task ledger under the root), nothing is watched and the row never runs.
pub struct ProxyAddrPass {
    watcher: Option<fleetd_housekeeping::proxyaddr::Watcher>,
    refused: Option<String>,
    setting: Setting,
    seen: (u64, Value, Value),
}

impl ProxyAddrPass {
    fn new(watcher: Option<fleetd_housekeeping::proxyaddr::Watcher>, refused: Option<String>, setting: Setting) -> Self {
        Self { watcher, refused, setting, seen: (0, Value::Array(Vec::new()), Value::Array(Vec::new())) }
    }
}

impl Body for ProxyAddrPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let Some(watcher) = self.watcher.as_ref() else {
            return self.refused.clone().map_or(Outcome::Unchanged, Outcome::Failed);
        };
        let every = self.setting.num("proxyaddr.sweep_s").unwrap_or(300.0).max(0.5);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        let status = watcher.status();
        if !watcher.watching() {
            let why = status["error"].as_str().unwrap_or("its thread ended").to_owned();
            return Outcome::Failed(format!("the address watcher is not running: {why}"));
        }
        let clock = watcher.pass_clock();
        let last = clock["last"].as_f64().or_else(|| clock["since"].as_f64());
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        if last.is_none_or(|t| now - t > 2.0 * every) {
            return Outcome::Failed(format!("the address watcher has not completed a turn in {}s", (2.0 * every) as i64));
        }
        if let Some(why) = status["error"].as_str() {
            return Outcome::Failed(why.to_owned());
        }
        let activity = (
            status["removals"].as_u64().unwrap_or(0),
            status["last"].clone(),
            status["alerts"].clone(),
        );
        if activity != self.seen {
            self.seen = activity;
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// The seat's project lead (its record's project, duty 2's lead read), else the seat itself: never silence.
fn proxy_lead(roots: &Roots, seat: &str) -> String {
    let project = roots.seats.seat_record(seat).ok().flatten()
        .and_then(|record| record.get("project").and_then(Value::as_str).map(str::to_owned));
    project.and_then(|p| fleetd_seats::duty::project_lead(&roots.global, &p).ok().flatten()).unwrap_or_else(|| seat.to_owned())
}

/// Build and start the address watcher over this front's roots (gen3 compose.py `mount_loops`): a CRASHED alert after its
/// retries goes to `chat.alerts_room` as the signed seat-events carrier; the answers follower (`proxyanswers.enabled`)
/// rides its thread and tells the seat's lead, as `proxywatch`.
fn proxyaddr_watcher(roots: &Roots, setting: &Setting) -> Result<fleetd_housekeeping::proxyaddr::Watcher, String> {
    use fleetd_housekeeping::{proxyaddr, proxyanswers};
    let room = setting.text("chat.alerts_room").unwrap_or_else(|| "alerts".into());
    let mut parts = proxyaddr::Parts::new(watcher_setting(setting), &roots.global);
    let (alert_roots, alert_room) = (roots.clone(), room.clone());
    parts.notify = Some(Box::new(move |row: &Value| {
        let seat = row["seat"].as_str().unwrap_or("unknown");
        let text = format!(
            "@{seat} CRASHED proxy recovery: {} failed after {} attempts ({}). No more automatic restarts for this stale proxy incarnation.",
            row["unit"].as_str().unwrap_or("bare proxy"),
            row["attempts"].as_i64().unwrap_or(0),
            row["err"].as_str().unwrap_or("unknown"),
        );
        let key = format!("proxyaddr-crashed:{seat}:{}:{}", row["address"].as_str().unwrap_or(""), fleetd_bones::clock::now_utc().as_unix_f64() as i64);
        machine_post(&alert_roots, fleetd_seats::seatevents::SENDER, &alert_room, &text, &key).map(|_| ())
    }));
    if setting.value("proxyanswers.enabled").as_bool() == Some(true) {
        let lead_roots = roots.clone();
        let notify: proxyanswers::NotifyLead = Box::new(move |seat: &str, text: &str| {
            let lead = proxy_lead(&lead_roots, seat);
            let key = format!("proxyanswers:{seat}:{}", fleetd_bones::clock::now_utc().as_unix_f64() as i64);
            machine_post(&lead_roots, "proxywatch", &room, &format!("@{lead} {text}"), &key).map(|_| ())
        });
        parts.answers = Some(proxyanswers::Answers::new(
            watcher_setting(setting),
            &roots.global.join("seats"),
            Some(notify),
            Box::new(proxyaddr::unit_active),
            Box::new(proxyaddr::wall),
        ));
    }
    let watcher = proxyaddr::Watcher::new(parts);
    if watcher.start() {
        Ok(watcher)
    } else {
        Err("no netlink socket in this process; no address is watched".into())
    }
}

fn mount_proxyaddr(bones: &fleetd_bones::Bones, roots: &Roots, setting: &Setting) -> Result<(), String> {
    let every = setting.num("proxyaddr.sweep_s").unwrap_or(300.0).max(0.5);
    // gen3 compose.py mounts its loops only over a live task fold (`<fab home>/_global/tasks.jsonl` a file); gen5's task
    // record is duty 8's ledger under the root.
    let live = fleetd_tasks::settings::Settings::load(&roots.global).is_ok_and(|st| roots.global.join(&st.ledger_file).is_file());
    let enabled = live && setting.value("proxyaddr.enabled").as_bool() == Some(true);
    let (watcher, refused) = if enabled {
        match proxyaddr_watcher(roots, setting) {
            Ok(w) => (Some(w), None),
            Err(why) => (None, Some(why)),
        }
    } else {
        (None, None)
    };
    let due_in = watcher.is_some().then(|| fleetd_infra::time::safe_duration_secs(every));
    let at_start = refused.is_some();
    bones
        .mount("timer:pass:proxyaddr", Mount {
            inputs: Vec::new(),
            due_in,
            at_start,
            doc: "the address watcher's clock row: a seat proxy whose upstream socket sat on an address that left is restarted".into(),
            body: Box::new(ProxyAddrPass::new(watcher, refused, setting.clone())),
        })
        .map_err(|e| format!("duty 2 proxyaddr: {e}"))
}

/// `timer:pass:gc` (ledger/duty5.jsonl, gen3 fleetd/gcloop.py): Duty 13's resident GC loop on duty 5's clock.
struct GcPass { hk: Arc<fleetd_housekeeping::HousekeepingDuty>, started: f64, push: fleetd_housekeeping::gc_loop::AlarmPush }

impl Body for GcPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        use fleetd_housekeeping::gc_loop::TickAction;
        let tick = self.hk.gc_tick(fleetd_bones::clock::now_utc().as_unix_f64(), self.started, Some(&self.push));
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(tick.next_wake_s.max(1.0)));
        match tick.action {
            TickAction::Started => Outcome::Changed,
            TickAction::Stale(why) => Outcome::Failed(why),
            TickAction::Disabled | TickAction::Idle | TickAction::Running => Outcome::Unchanged,
        }
    }
}

/// Mount Duty 13's resident GC loop (`timer:pass:gc`) on `bones`, bound to Duty 14's owner-push notifier.
pub fn mount_gc_pass(bones: &fleetd_bones::Bones, hk: Arc<fleetd_housekeeping::HousekeepingDuty>) -> Result<(), String> {
    let started = fleetd_bones::clock::now_utc().as_unix_f64();
    let due_in = Some(hk.gc_first_delay(started));
    let push_global = hk.global_dir().to_path_buf();
    let push: fleetd_housekeeping::gc_loop::AlarmPush = Arc::new(move |body, title, kind, source, reference| {
        fleetd_actuators::notify_cli::owner_push(&push_global, body, title, kind, source, Some(reference))
    });
    let doc = "the resident gc loop: scheduled housekeeping steps and stale-loop liveness alarm".into();
    bones.mount("timer:pass:gc", Mount { inputs: Vec::new(), due_in, at_start: false, doc, body: Box::new(GcPass { hk, started, push }) })
        .map_err(|e| format!("duty 13 gc: {e}"))
}

/// `timer:pass:chat-flush` (ledger/duty5.jsonl, gen3 compose.py's flushwatch.Ticker): duty 9's journal pass, each run one
/// watched `flushwatch::Pass::run` (the boot restore while the live bus owes it, the flush into the estate journal, the RAM
/// room window, the durability health and its page), then the clock re-arms at `chat.log_flush_interval_s` (the 60 s floor
/// while it is off, as gen3's Ticker re-checks). A boot restore that did not finish counts an attempt toward
/// `chat.auto_restore_max_attempts` (gen3 `Flusher.restore_attempts`).
struct ChatFlushPass {
    chat: Arc<fleetd_chat::ChatDuty>,
    global: PathBuf,
    live_bus: bool,
    restore_attempts: i64,
}

impl ChatFlushPass {
    fn pass(&self) -> fleetd_chat::flushwatch::Pass<'_> {
        fleetd_chat::flushwatch::Pass::new(self.chat.store(), self.chat.settings(), self.chat.wake(), &self.global)
            .with_restore(self.live_bus, self.restore_attempts)
    }
}

impl Body for ChatFlushPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let (enabled, every) = {
            let pass = self.pass();
            (pass.enabled(), pass.interval_s())
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        if !enabled {
            return Outcome::Unchanged;
        }
        let out = self.pass().run(now);
        self.restore_attempts = if out.restore_pending { self.restore_attempts + 1 } else { 0 };
        if out.rc != 0 {
            Outcome::Failed(out.notes.join("; "))
        } else if out.rows_flushed > 0 || out.rows_restored > 0 || out.rooms_cut > 0 {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// Mount duty 9's journal pass over the front's chat duty, first due at `chat.boot_restore_first_s` when this boot owes
/// the live bus its restore, else at `chat.log_flush_first_s`. Only the live bus binds the restore (gen3 compose.py).
pub fn mount_chat_flush(bones: &fleetd_bones::Bones, global: &Path, chat: Arc<fleetd_chat::ChatDuty>) -> Result<(), String> {
    let live_bus = fleetd_chat::rotate_flush::is_live_bus(&chat.store().chat_dir);
    let body = ChatFlushPass { chat, global: global.to_path_buf(), live_bus, restore_attempts: 0 };
    let due_in = Some(fleetd_infra::time::safe_duration_secs(body.pass().first_delay_s()));
    bones
        .mount("timer:pass:chat-flush", Mount {
            inputs: Vec::new(),
            due_in,
            at_start: false,
            doc: "the journal flush pass: the boot restore of a wiped live bus, log_flush into <global>/journal, the room window, the durability health and its alert".into(),
            body: Box::new(body),
        })
        .map_err(|e| format!("duty 9 chat-flush: {e}"))
}

/// Mount the attended beacon pass over duty 9's own census (`chat`, built after the duty 2 passes).
pub fn mount_beacon_pass(bones: &fleetd_bones::Bones, roots: &Roots, chat: Arc<fleetd_chat::ChatDuty>, setting: &Setting) -> Result<(), String> {
    let every = setting.num("beacons.pass_every_s").unwrap_or(300.0).max(60.0);
    bones
        .mount("timer:pass:beacon-pass", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(every)),
            at_start: false,
            doc: "fleet beacons --post on the clock: each seat's reachability onto its roster row, its edge to #seats, its way back typed, and the DEAF wake".into(),
            body: Box::new(BeaconPass {
                roots: roots.clone(),
                setting: setting.clone(),
                chat,
                poster: bones.poster(),
                worker: BeaconWorker::default(),
                reach_seams: None,
            }),
        })
        .map_err(|e| format!("duty 9 beacon-pass: {e}"))
}

/// `timer:pass:meeting-stall` (gen3 fleetd/chatread/stallwake.py `Watch`, mounted by compose on a thread; here on
/// duty 5's clock like every resident pass): one pass looks at each meeting room the chat plane saw written and each
/// whose stall, converge reveal or rapid-meld bound is due, then re-arms at what `pass_once` answers, capped by
/// `meeting.stall_look_max_s`. The wake rows it posts are the record, so a restart neither repeats nor forgets one.
pub struct StallWatchPass {
    chat: Arc<fleetd_chat::ChatDuty>,
    watch: fleetd_chat::meld::Watch,
}

impl Body for StallWatchPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let seats = self.chat.seat_side();
        let wait = self.watch.pass_once(self.chat.store(), self.chat.settings(), self.chat.wake().as_ref(), seats.as_deref(), now);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(wait.max(0.0)));
        Outcome::Unchanged
    }
}

/// Mount the meeting-stall watch over duty 9's chat store, wake plane and settings (the same reads the ask door's
/// reach check makes, through the census's seat side). First pass at mount: the plane's first `since` finds nothing,
/// so it reads the rooms inside the abandon window, as gen3's `Watch` does on start.
pub fn mount_stall_watch(bones: &fleetd_bones::Bones, chat: Arc<fleetd_chat::ChatDuty>) -> Result<(), String> {
    bones
        .mount("timer:pass:meeting-stall", Mount {
            inputs: Vec::new(),
            due_in: Some(Duration::ZERO),
            at_start: false,
            doc: "the meeting-stall timer: a stalled meld wakes the seat whose move it is once, then invites a live seat with room; a converge meld's blind round reveals when its window passes; a rapid meld past its bound ends".into(),
            body: Box::new(StallWatchPass { chat, watch: fleetd_chat::meld::Watch::new() }),
        })
        .map_err(|e| format!("duty 9 meeting-stall: {e}"))
}

/// `timer:pass:goal-rearm` (gen3 fleetd/seats/goalrearm.py `Pass`, compose.py:1267): re-types a `/goal` cleared by
/// an API auth error once the seat is idle past `seats.goal_rearm_idle_s`, latched in `.state/goal-rearm.json`.
pub struct GoalRearmPass {
    roots: Roots,
    setting: Setting,
    watch: fleetd_seats::goalrearm::Watch,
}

struct GoalRearmSeams<'a> {
    roots: &'a Roots,
    setting: &'a Setting,
    census: fleetd_seats::census::Census,
    records: &'a [(String, serde_json::Map<String, Value>)],
}

fn goal_session_ok(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn same_config_home(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    real(a) == real(b)
}

/// gen3 `Transcripts.binding` over the live census and seat record, paired with a transcript path resolver.
fn goal_binding_with(
    seat: &str,
    record: &Value,
    census: &fleetd_seats::census::Census,
    resolve_transcript: impl FnOnce(&str, &str) -> Option<PathBuf>,
) -> Result<fleetd_seats::goalrearm::Binding, String> {
    let Some(record) = record.as_object().filter(|r| r.get("error").is_none_or(Value::is_null)) else {
        return Err("seat record UNKNOWN".to_owned());
    };
    let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let Some(home) = text("config_home").filter(|h| Path::new(h).is_absolute()) else {
        return Err("seat config home UNKNOWN".to_owned());
    };
    let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
    let mut mains: Vec<&fleetd_seats::census::Row> = census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child).collect();
    if !census.complete() {
        return Err("live session binding UNKNOWN: process census incomplete".to_owned());
    }
    let node = fleetd_seats::census::remote_node(&Value::Object(record.clone()));
    if node.is_some() && mains.len() > 1 {
        return Err("live session binding UNKNOWN: ambiguous node processes".to_owned());
    }
    let harness = text("harness").unwrap_or("");
    if node.is_none() && (harness == fleetd_seats::recipe::CLAUDE_NATIVE || harness == fleetd_seats::recipe::CLAUDE_PROXY) {
        let foreign = |r: &fleetd_seats::census::Row| r.cli == "vendor" || r.cli == "codex";
        if mains.iter().any(|r| foreign(r)) {
            let pid = record.get("session_pid").and_then(Value::as_i64);
            if pid.is_some_and(|p| mains.iter().any(|r| foreign(r) && i64::from(r.pid) == p)) || !mains.iter().any(|r| r.cli == "claude") {
                return Err("live process/config-home binding UNKNOWN".to_owned());
            }
            mains.retain(|r| !foreign(r));
        }
    }
    if mains.iter().any(|r| r.home.as_deref().is_none_or(|h| h.is_empty() || !same_config_home(h, home))) {
        return Err("live process/config-home binding UNKNOWN".to_owned());
    }
    let sessions: std::collections::BTreeSet<Option<&str>> = mains.iter().map(|r| r.session.as_deref()).collect();
    let session = if sessions.is_empty() {
        text("session").map(str::to_owned)
    } else if sessions.len() != 1 || sessions.contains(&None) {
        return Err("live session UNKNOWN or ambiguous".to_owned());
    } else {
        sessions.into_iter().next().flatten().map(str::to_owned)
    };
    let Some(session) = session.filter(|s| goal_session_ok(s)) else {
        return Err("seat session UNKNOWN".to_owned());
    };
    let transcript = resolve_transcript(home, &session);
    Ok(fleetd_seats::goalrearm::Binding { session, transcript })
}

/// gen3 `Transcripts.binding` over the live census and seat record, paired with `facts::newest_transcript`.
fn goal_binding(seat: &str, record: &Value, census: &fleetd_seats::census::Census) -> Result<fleetd_seats::goalrearm::Binding, String> {
    goal_binding_with(seat, record, census, fleetd_seats::facts::newest_transcript)
}

impl fleetd_seats::goalrearm::Seams for GoalRearmSeams<'_> {
    fn seats(&self) -> Vec<(String, Value)> {
        self.records.iter().map(|(seat, rec)| (seat.clone(), Value::Object(rec.clone()))).collect()
    }
    fn resting(&self, seat: &str, _record: &Value) -> bool {
        matches!(fleetd_seats::record::archive_read(&self.roots.global, seat), Ok(Some(rec)) if rec.get("ended").is_none_or(Value::is_null))
    }
    fn binding(&self, seat: &str, record: &Value) -> Result<fleetd_seats::goalrearm::Binding, String> {
        goal_binding(seat, record, &self.census)
    }
    fn binding_cached(
        &self,
        seat: &str,
        record: &Value,
        cache: &mut fleetd_seats::goalrearm::TranscriptCache,
    ) -> Result<fleetd_seats::goalrearm::Binding, String> {
        goal_binding_with(seat, record, &self.census, |home, session| cache.resolve(home, session))
    }
    fn idle(&self, seat: &str, session: &str, now: f64) -> (Option<String>, Option<f64>) {
        let global = self.roots.global.as_path();
        let recent = self.setting.num("seats.hook_recent_s").unwrap_or(300.0);
        let owing = self.setting.num("seats.idle_owing_s").unwrap_or(600.0);
        let tail = self.setting.num("seats.transcript_tail_bytes").unwrap_or(262_144.0).max(1024.0) as u64;
        let record = if self.records.is_empty() {
            self.roots.seats.records().ok().and_then(|mut m| m.remove(seat)).unwrap_or_default()
        } else {
            self.records
                .binary_search_by(|(s, _)| s.as_str().cmp(seat))
                .ok()
                .map(|idx| self.records[idx].1.clone())
                .unwrap_or_default()
        };
        let working = self.setting.num(fleetd_seats::working::WORKING_WRITE_S).unwrap_or(fleetd_seats::working::WORKING_WRITE_DEFAULT_S);
        let (state, _) = fleetd_seats::gather::session_hook_turn(global, session, now, &record, owing, recent, tail, working);
        let ended = fleetd_seats::gather::hook_edges(global, session, now)
            .and_then(|(_, _, ended)| ended)
            .or_else(|| read_json(&fleetd_seats::gather::counters_path(global, session)).and_then(|doc| doc.get("turn-ended-at").and_then(Value::as_f64)));
        (state.map(str::to_owned), ended)
    }
    fn type_goal(&self, seat: &str, _record: &Value, line: &str) -> Result<(), String> {
        match fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_seats::goalrearm::SENDER, line) {
            fleetd_seats::duty::TypeAs::Sent(_) => Ok(()),
            fleetd_seats::duty::TypeAs::Held(why) | fleetd_seats::duty::TypeAs::Refused(why) => Err(why),
            fleetd_seats::duty::TypeAs::Usage => Err("empty goal line".into()),
        }
    }
    fn lead(&self, seat: &str, record: &Value) -> String {
        let setting = |k: &str| self.setting.found(k);
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        record
            .as_object()
            .and_then(|rec| fleetd_seats::lead::lead_for(&self.roots.global, Some(&self.roots.chat_dir), rec, &setting, now))
            .unwrap_or_else(|| seat.to_owned())
    }
    fn post(&self, text: &str, dm: &str, key: &str) -> Result<(), String> {
        let room = format!("dm-{dm}");
        machine_post(self.roots, fleetd_seats::goalrearm::SENDER, &room, text, key).map(|_| ())
    }
}

impl Body for GoalRearmPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = self.setting.num("seats.goal_rearm_every_s").unwrap_or(60.0).max(1.0);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        if self.setting.value("seats.goal_rearm_enabled").as_bool() != Some(true) {
            return Outcome::Unchanged;
        }
        let cfg = fleetd_seats::goalrearm::Config {
            max_age_h: self.setting.num("seats.goal_rearm_max_age_h").unwrap_or(24.0),
            idle_s: self.setting.num("seats.goal_rearm_idle_s").unwrap_or(30.0),
            tail_bytes: self.setting.num("seats.goal_rearm_tail_bytes").unwrap_or(262_144.0).max(1024.0) as usize,
        };
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let map = self.roots.seats.records().unwrap_or_default();
        let has_candidates = map.values().any(|rec| {
            rec.get("error").is_none()
                && rec.get("config_home").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        });
        let census = if has_candidates {
            self.roots.seats.walk_census_cached_with_records(&map)
        } else {
            fleetd_seats::census::Census::default()
        };
        let rows: Vec<(String, serde_json::Map<String, Value>)> = map.into_iter().collect();
        let rep = self.watch.run(&cfg, now, &GoalRearmSeams {
            roots: &self.roots,
            setting: &self.setting,
            census,
            records: &rows,
        });
        if !rep.rearmed.is_empty() {
            Outcome::Changed
        } else if !rep.failed.is_empty() {
            Outcome::Failed(rep.failed.join("; "))
        } else {
            Outcome::Unchanged
        }
    }
}

/// Mount every duty 2 resident pass this file adapts on `bones`.
pub fn mount(bones: &fleetd_bones::Bones, roots: &Roots, setting: &Setting) -> Result<(), String> {
    let global = roots.global.as_path();
    let rearm_every = setting.num("seats.goal_rearm_every_s").unwrap_or(60.0).max(1.0);
    bones
        .mount("timer:pass:goal-rearm", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(rearm_every)),
            at_start: false,
            doc: "re-arms a harness /goal cleared by an API auth error once the seat is idle".into(),
            body: Box::new(GoalRearmPass {
                roots: roots.clone(),
                setting: setting.clone(),
                watch: fleetd_seats::goalrearm::Watch::new(global.join(".state")),
            }),
        })
        .map_err(|e| format!("duty 2 goal-rearm: {e}"))?;
    let every = setting.num("seatevents.pass_every_s").unwrap_or(300.0).max(1.0);
    bones
        .mount("timer:pass:seat-events", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(every)),
            at_start: false,
            doc: "one #seats row per seat incident, to the seat's project lead".into(),
            body: Box::new(SeatEventsPass { roots: roots.clone(), setting: setting.clone() }),
        })
        .map_err(|e| format!("duty 2 seat-events: {e}"))?;
    mount_proxyaddr(bones, roots, setting)?;
    // The first cv read comes one period after the start, not at it: a release restarts the front every few minutes, and
    // a read at each start (about 1 s wall and 1.5 CPU-s) would be paid at every one. `bones.cv.every_s` 0 reads never.
    let every = setting.num("bones.cv.every_s").unwrap_or(0.0);
    let sessions = Arc::new(Mutex::new(CvSessions::default()));
    bones
        .mount("timer:kernel:source:cv", Mount {
            inputs: Vec::new(),
            due_in: (every > 0.0).then(|| fleetd_infra::time::safe_duration_secs(every)),
            at_start: false,
            doc: "cv's session list, every bones.cv.every_s".into(),
            body: Box::new(CvSource { sessions: Arc::clone(&sessions), setting: setting.clone() }),
        })
        .map_err(|e| format!("duty 2 cv: {e}"))?;
    bones
        .project("sessions", 2, Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: "each lane's last activity in any harness, from cv [--quiet MIN] [--cwd TEXT] [--all]".into(),
            body: Box::new(SessionsProjection(sessions)),
        })
        .map_err(|e| format!("duty 2 sessions: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_seats::seatevents::{Config, Owner, SeatRead};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("residentpasses-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The owner-pushes record's rows from seat-events, one per push (gen3 ownernotify.py `deliver` writes one
    /// `suppressed` row for a kind notify.phone_kinds does not name, and opens no transport).
    fn pushes(global: &Path) -> Vec<Value> {
        std::fs::read_to_string(fleetd_actuators::notify_cli::ledger_path(global))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|r| r["source"] == fleetd_seats::seatevents::SENDER)
            .collect()
    }

    /// gen3 seatevents.py pushes a Stuck or deaf seat to the owner (OWNER_PAGED) and never a crash: one stuck seat is
    /// exactly one owner_push through duty 14's notifier, a crashed one none, and a second pass pushes nothing again.
    #[test]
    fn a_stuck_seat_is_one_owner_push_and_a_crash_is_none() {
        let global = scratch("push");
        // A kind his phone does not take is held for the digest: recorded, no transport opened, whatever the env holds.
        std::fs::write(global.join("settings.json"), r#"{"notify.phone_kinds": [], "alive.notifications": false}"#).unwrap();
        let state_root = global.join("state");
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: global.join("chat"),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None)),
            push: owner_push_door(&global),
        };
        let rec = |ts: &str| serde_json::json!({"project": "p", "ts": ts}).as_object().cloned().unwrap();
        let read = |state: &str| SeatRead { state: state.into(), ..SeatRead::default() };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let seams = || SeatEventsSeams {
            roots: roots.clone(),
            setting: setting.clone(),
            reads: vec![
                ("stuck-a".into(), rec("2026-12-05T10:00:00Z"), read(fleetd_seats::state::STUCK)),
                ("crashed-b".into(), rec("2026-12-05T10:00:00Z"), read(fleetd_seats::state::CRASHED)),
            ],
            progress: Value::Null,
        };
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let report = Owner::new(&global, seams()).pass_once(1000.0, &cfg).unwrap();
        let rows = pushes(&global);
        assert_eq!(rows.len(), 1, "one push for the stuck seat, none for the crash: {rows:?} {report:?}");
        assert_eq!(rows[0]["kind"], "seat-stall", "{rows:?}");
        assert_eq!(rows[0]["ref"], "stuck-a@1970-01-01T00:16:40Z#Stuck", "{rows:?}");
        assert_eq!(report.paged, vec!["stuck-a@1970-01-01T00:16:40Z#Stuck"]);
        Owner::new(&global, seams()).pass_once(1001.0, &cfg).unwrap();
        assert_eq!(pushes(&global).len(), 1, "an incident pages the owner once");
        let _ = std::fs::remove_dir_all(&global);
    }
    /// 12-09/12-10: three seats read Crashed on the live front (two whose projects author no team, one with no seat
    /// record) while `timer:pass:seat-events` answered
    /// "unchanged" eleven times an hour and wrote nothing: each incident was owed to a lead that does not exist. Through the
    /// front's own seams (duty 2's paging order, the settings fold, the signed machine row into the chat store): a dead
    /// seat whose project names no lead is exactly one Crashed row in #seats, to `seats.integrator_seat`; a second pass
    /// adds none; with no name left in the order the incident is owed and the clock reads it failed, never unchanged.
    #[test]
    fn a_dead_seat_with_no_project_lead_is_exactly_one_crashed_row_and_an_owed_one_fails_the_clock() {
        let global = scratch("seat-events-dead");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root);
        store.ensure_dirs().unwrap();
        let settings = |integrator: &str| {
            std::fs::write(global.join("settings.json"), serde_json::json!({"seats.integrator_seat": integrator, "alive.notifications": false}).to_string()).unwrap();
            Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)))
        };
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None)),
            push: owner_push_door(&global),
        };
        let dead = |seat: &str| (
            seat.to_owned(),
            serde_json::json!({"project": "noteam", "ts": "2026-10-13T01:45:16Z"}).as_object().cloned().unwrap(),
            SeatRead { state: fleetd_seats::state::CRASHED.into(), ..SeatRead::default() },
        );
        let pass = |setting: &Setting, reads: Vec<(String, Map<String, Value>, SeatRead)>, now: f64| {
            let seams = SeatEventsSeams { roots: roots.clone(), setting: setting.clone(), reads, progress: Value::Null };
            let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
            seat_events_outcome(Owner::new(&global, seams).pass_once(now, &cfg))
        };
        let crashed_rows = || {
            std::fs::read_to_string(store.room_path("seats")).unwrap_or_default().lines()
                .filter(|l| l.contains("SEAT CRASHED: ")).map(str::to_owned).collect::<Vec<_>>()
        };
        let setting = settings("lead-seat");
        assert_eq!(pass(&setting, vec![dead("dead-1")], 1000.0), Outcome::Changed);
        let rows = crashed_rows();
        assert_eq!(rows.len(), 1, "one Crashed row: {rows:?}");
        assert!(rows[0].contains("@lead-seat SEAT CRASHED: dead-1 is Crashed since 1970-01-01T00:16:40Z"), "{rows:?}");
        assert_eq!(pass(&setting, vec![dead("dead-1")], 1300.0), Outcome::Unchanged);
        assert_eq!(crashed_rows().len(), 1, "the same episode posts once");
        // The only name left in its order is the dead seat itself: owed, and the clock says so.
        let setting = settings("dead-2");
        let got = pass(&setting, vec![dead("dead-1"), dead("dead-2")], 1600.0);
        assert!(matches!(&got, Outcome::Failed(why) if why.contains("owed") && why.contains("dead-2@")), "{got:?}");
        assert_eq!(crashed_rows().len(), 1, "an owed incident is never addressed to the dead: {:?}", crashed_rows());
        let _ = std::fs::remove_dir_all(&global);
    }

    /// fleet-codex 592a3f28 (12-10 02:07Z) on f475b3f87: the authored lead was put first RAW, so a rested lead was
    /// addressed, the signed row spent the episode, and the live seat standing in for it was never told. Every name in
    /// the paging order is resolved through its rest or rename stand-in before it is chosen (gen3 ops.py
    /// `lead_candidates` 227-240): the authored lead `old-lead` rests and the roster names `new-lead` as its rename,
    /// so `new-lead` gets the one Crashed row and a second pass adds none.
    #[test]
    fn a_rested_authored_lead_is_never_addressed_its_rename_stand_in_gets_the_one_row() {
        let global = scratch("seat-events-stand-in");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root);
        store.ensure_dirs().unwrap();
        let home = global.to_string_lossy().into_owned();
        std::fs::write(global.join("settings.json"), serde_json::json!({"seats.integrator_seat": "", "alive.notifications": false}).to_string()).unwrap();
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"p": {"path": home}}}).to_string()).unwrap();
        std::fs::write(global.join("registry-authored.json"), serde_json::json!({"projects": {"p": {"path": home,
            "team": {"v": 1, "members": [{"seat": "old-lead", "family": "anthropic", "role": "lead"}]}}}}).to_string()).unwrap();
        let rest = fleetd_seats::lifecycle::rest_path(&global, "old-lead");
        std::fs::create_dir_all(rest.parent().unwrap()).unwrap();
        std::fs::write(&rest, serde_json::json!({"v": 1, "seat": "old-lead", "by": "owner", "because": "renamed to new-lead",
            "at": 1_796_000_000.0}).to_string()).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), serde_json::json!({"new-lead": {"renamed": {"old": "old-lead",
            "until": "2099-01-01T00:00:00Z"}}}).to_string()).unwrap();
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone()))),
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let reads = || vec![(
            "w".to_owned(),
            serde_json::json!({"project": "p", "room": "p"}).as_object().cloned().unwrap(),
            SeatRead { state: fleetd_seats::state::CRASHED.into(), ..SeatRead::default() },
        )];
        let pass = |now: f64| {
            let seams = SeatEventsSeams { roots: roots.clone(), setting: setting.clone(), reads: reads(), progress: Value::Null };
            let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
            seat_events_outcome(Owner::new(&global, seams).pass_once(now, &cfg))
        };
        let crashed_rows = || {
            std::fs::read_to_string(store.room_path("seats")).unwrap_or_default().lines()
                .filter(|l| l.contains("SEAT CRASHED: w ")).map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(pass(1000.0), Outcome::Changed);
        let rows = crashed_rows();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].contains("@new-lead SEAT CRASHED: w "), "the live stand-in, never the rested lead: {rows:?}");
        assert_eq!(pass(1300.0), Outcome::Unchanged);
        assert_eq!(crashed_rows().len(), 1, "one row per episode");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// A seat side for the census (fleetd-chat tests/beaconcensus.rs `Fake`): one live agent `me` in session s-me.
    struct OneSeat;
    impl fleetd_chat::beaconcensus::SeatSide for OneSeat {
        fn procs(&self) -> fleetd_chat::beaconcensus::Procs {
            let mut procs = fleetd_chat::beaconcensus::Procs { complete: true, ..Default::default() };
            procs.by_seat.insert("me".into(), vec![fleetd_chat::beaconcensus::Main { pid: 1000, starttime: 5, session: Some("s-me".into()), child: false, headless: false }]);
            procs
        }
        fn record(&self, _seat: &str) -> Map<String, Value> {
            Map::new()
        }
        fn facts(&self, _seat: &str) -> fleetd_chat::beaconcensus::SeatFacts {
            fleetd_chat::beaconcensus::SeatFacts { agent: Some(true), ..Default::default() }
        }
        fn prove(&self, pid: u64) -> Option<fleetd_chat::beaconcensus::Proof> {
            (pid == 4242).then(|| fleetd_chat::beaconcensus::Proof { seat: "me".into(), starttime: 77, sink: fleetd_seats::census::Sink::Wakes })
        }
        fn alive(&self, row: &Value) -> bool {
            row.get("pid").and_then(Value::as_u64) == Some(4242)
        }
        fn rest(&self, _seat: &str, _now: f64) -> (&'static str, String) {
            ("", String::new())
        }
        fn hookless(&self, _record: &Map<String, Value>) -> bool {
            false
        }
        fn last_turn(&self, _session: Option<&str>, _now: f64) -> Option<f64> {
            None
        }
        fn turn_opened(&self, _session: &str, _now: f64) -> Result<Option<f64>, String> {
            Err("unread".into())
        }
        fn process_start(&self, _seat: &str, _record: &Map<String, Value>) -> Result<f64, String> {
            Err("unread".into())
        }
    }

    /// Needs-test row pass:fleetd/compose.py:1289 (gen3's beacon pass, its DEAF wake): the pass as `mount_beacon_pass`
    /// mounts it on duty 5's clock, run through the clock over duty 9's own census. A seat the census reads DEAF (its only
    /// waiter is of another session) with an addressed row unread, DEAF past `beacons.deaf_wake_after_min`, gets one
    /// keyed lead row in #seats naming it (the wake line is tried through `fleet seat type` and refused here: no pane),
    /// and a second run in the same episode posts nothing more.
    #[test]
    fn the_mounted_beacon_pass_pages_a_deaf_seats_lead_once_per_episode() {
        let global = scratch("beacon-pass");
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "beacons.pass_enabled": true, "beacons.deaf_wake_after_min": 10, "seats.integrator_seat": "lead-seat",
            "alive.notifications": false}).to_string()).unwrap();
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root);
        store.ensure_dirs().unwrap();
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        std::fs::write(chat_dir.join(".roster.json"), serde_json::json!({"me": {"session": "s-me", "last_seen": now - 10.0}}).to_string()).unwrap();
        let row = serde_json::json!({"id": "r1", "ts": "2026-11-15T00:00:00Z", "from": "peer", "room": "main", "text": "@me please look at this"});
        let room = store.room_path("main");
        std::fs::create_dir_all(room.parent().unwrap()).unwrap();
        std::fs::write(&room, format!("{row}\n")).unwrap();
        let registry = fleetd_chat::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(registry.join("me.4242.json"), serde_json::json!({"pid": 4242, "session": "s-old", "armed": 1_794_700_800.0, "starttime": 77}).to_string()).unwrap();
        // The episode opened an hour ago (the latch a first pass writes), so this pass is past N.
        let latch = fleetd_chat::deafwake::latch_path(&global);
        std::fs::create_dir_all(latch.parent().unwrap()).unwrap();
        std::fs::write(&latch, serde_json::json!({"me": {"since": now - 3600.0, "woke": false, "paged": false}}).to_string()).unwrap();
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None)),
            push: owner_push_door(&global),
        };
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_census(Arc::new(OneSeat), &global.join("no-proc")));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount_beacon_pass(&bones, &roots, chat, &Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)))).unwrap();
        let id = "timer:pass:beacon-pass";
        let ran = |n: u64| {
            bones.ask(id).unwrap();
            let end = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let job = bones.job(id).unwrap();
                let events = bones
                    .cli(&["q".into(), "events".into(), "--type".into(), "beacon.pass.parts".into()])
                    .lines
                    .iter()
                    .filter(|l| l.contains("beacon.pass.parts"))
                    .count() as u64;
                if job.runs >= n && events >= n {
                    return job.last.map(|r| format!("{:?}", r.outcome)).unwrap_or_default();
                }
                assert!(std::time::Instant::now() < end, "the clock never completed {id} (runs={} events={events})", job.runs);
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let deaf_rows = || {
            std::fs::read_to_string(store.room_path("seats")).unwrap_or_default().lines()
                .filter(|l| l.contains("DEAF SEAT me for")).map(str::to_owned).collect::<Vec<_>>()
        };
        let edges = || {
            std::fs::read_to_string(store.room_path("seats")).unwrap_or_default().lines()
                .filter(|l| l.contains("seat reachability CHANGED")).map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(ran(1), "Changed");
        let rows = deaf_rows();
        assert_eq!(rows.len(), 1, "one lead row in #seats: {rows:?}");
        assert!(rows[0].contains("@lead-seat") && rows[0].contains("1 unread addressed row"), "{rows:?}");
        let held: Value = serde_json::from_slice(&std::fs::read(&latch).unwrap()).unwrap();
        assert_eq!((held["me"]["woke"].as_bool(), held["me"]["paged"].as_bool()), (Some(true), Some(true)), "{held}");
        // The attended pass (fleet beacons --post on the clock) wrote the seat's attendance and posted its edge once.
        assert_eq!(edges().len(), 1, "one reachability edge in #seats: {:?}", edges());
        assert!(edges()[0].contains("DEAF SEAT me"), "{:?}", edges());
        // The pass wrote its cost by part, the DEAF wake and reach clocks among them.
        let parts: Value = serde_json::from_slice(&std::fs::read(global.join(".state").join(fleetd_chat::beaconpass::PARTS_STATE)).unwrap()).unwrap();
        let named: Vec<&str> = parts["parts"].as_array().unwrap().iter().filter_map(|p| p["part"].as_str()).collect();
        for want in ["census", "census.backlog", "attend", "deafwake", "reach"] {
            assert!(named.contains(&want), "no {want} part: {parts}");
        }
        assert_eq!(ran(2), "Changed");
        assert_eq!(deaf_rows().len(), 1, "once per DEAF episode");
        assert_eq!(edges().len(), 1, "the same spell owes no second edge");
        bones.stop();
        let _ = std::fs::remove_dir_all(&global);
    }

    #[cfg(unix)]
    #[test]
    fn beacon_pane_seams_mid_turn_reads_real_turn_counters_and_refuses_mid_errored_and_dead() {
        use fleetd_chat::beaconpass::PaneSide;
        use std::os::unix::fs::symlink;

        let global = scratch("beacon-mid-turn");
        let state_root = global.clone();
        let chat_dir = global.join("chat");
        let fake_proc = global.join("fake-proc");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&fake_proc).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();

        let sid = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";
        std::fs::write(
            global.join("seats/w1.json"),
            serde_json::json!({"seat": "w1", "harness": "claude-native", "session": sid}).to_string(),
        )
        .unwrap();
        let p = fake_proc.join("22001");
        let fd = p.join("fd");
        std::fs::create_dir_all(&fd).unwrap();
        std::fs::write(p.join("comm"), "claude\n").unwrap();
        std::fs::write(p.join("stat"), "22001 (claude) S 1 22001 22001 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 9001 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n").unwrap();
        std::fs::write(p.join("cmdline"), format!("/usr/local/bin/claude\0--resume\0{sid}\0")).unwrap();
        std::fs::write(p.join("environ"), format!("HOME=/tmp/example\0FLEET_CHAT_NAME=w1\0CLAUDE_SESSION_ID={sid}\0")).unwrap();
        let exe = global.join("claude");
        std::fs::write(&exe, b"").unwrap();
        symlink(&exe, p.join("exe")).unwrap();
        symlink(&global, p.join("cwd")).unwrap();
        symlink("/dev/pts/39", fd.join("0")).unwrap();

        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let counters = global.join(".state/reflex-state").join(sid);
        std::fs::create_dir_all(&counters).unwrap();

        let proc_for_cb = fake_proc.clone();
        let seats = Arc::new(
            fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone())).with_runtime(
                fake_proc.clone(),
                Arc::new(move |st| {
                    fleetd_seats::census::walk(
                        &fleetd_seats::census::RealProc { root: proc_for_cb.clone() },
                        &fleetd_seats::census::WalkOptions { state_dir: Some(st.to_path_buf()), ..Default::default() },
                    )
                }),
                Arc::new(|| Ok(Vec::new())),
            ),
        );
        let roots = Roots {
            global: global.clone(),
            state_root,
            chat_dir,
            seats,
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let seams = BeaconPaneSeams { roots: &roots, setting: &setting, chat: None };
        let rec = seams.record("w1").unwrap();

        // 1. Mid-turn -> refused (never type into a running turn).
        std::fs::write(counters.join("counters.json"), serde_json::json!({"turn-opened-at": now - 10.0, "call-at": now - 4.0}).to_string()).unwrap();
        assert!(seams.mid_turn("w1", &rec).is_some(), "mid-turn must refuse");

        // 2. Cleanly between turns -> allowed (None).
        std::fs::write(counters.join("counters.json"), serde_json::json!({"turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0}).to_string()).unwrap();
        assert_eq!(seams.mid_turn("w1", &rec), None, "live seat cleanly between turns must be allowed");

        // 3. Errored turn -> refused (Seat Health owns retry).
        std::fs::write(counters.join("counters.json"), serde_json::json!({"turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0, "turn-ended-error": "API Error: 529"}).to_string()).unwrap();
        assert!(seams.mid_turn("w1", &rec).is_some(), "errored turn must refuse");

        // 4. Dead process even with clean turn-ended-at -> refused (never type into dead shell pane).
        std::fs::write(counters.join("counters.json"), serde_json::json!({"turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0}).to_string()).unwrap();
        std::fs::remove_dir_all(&p).unwrap();
        assert!(seams.mid_turn("w1", &rec).is_some(), "dead agent must refuse even with stale turn-ended-at");

        let _ = std::fs::remove_dir_all(&global);
    }

    fn wait_job(bones: &fleetd_bones::Bones, id: &str, want: u64) -> fleetd_bones::clock::JobBook {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let job = bones.job(id).unwrap();
            if job.runs >= want {
                return job;
            }
            assert!(std::time::Instant::now() < deadline, "live clock never reached {want} runs for {id}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn write_settings(global: &Path, tag: &str, doc: &Value) {
        let tmp = global.join(format!(".settings-{tag}.tmp"));
        std::fs::write(&tmp, doc.to_string()).unwrap();
        std::fs::rename(&tmp, global.join("settings.json")).unwrap();
    }

    #[test]
    fn chat_flush_pass_skips_flush_and_rearms_when_interval_is_zero() {
        let global = scratch("chat-flush-off");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        store.ensure_dirs().unwrap();
        write_settings(&global, "off", &serde_json::json!({
            "chat.log_flush_interval_s": 0,
            "chat.log_flush_first_s": 3600,
        }));
        let room = store.room_path("ops");
        std::fs::write(
            &room,
            format!(
                "{}\n",
                serde_json::json!({"id": "r1", "ts": "2026-12-09T00:00:00Z", "from": "peer", "room": "ops", "text": "do not flush while off"})
            ),
        )
        .unwrap();
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount_chat_flush(&bones, &global, chat).unwrap();
        let id = "timer:pass:chat-flush";
        bones.ask(id).unwrap();
        let job = wait_job(&bones, id, 1);
        assert_eq!(job.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged), "interval 0 must turn chat-flush off");
        assert!(job.due.is_some(), "off chat-flush must re-arm at FLOOR_S so re-enabling works");
        assert!(!store.journal_dir().join(".chat-flush.json").exists(), "off chat-flush must not flush to the journal");
        assert!(!global.join(".state/chat-flush-health.json").exists(), "off chat-flush must not record flush health");
        bones.stop();
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn chat_flush_pass_reports_changed_when_room_window_trims_flushed_room() {
        let global = scratch("chat-flush-window");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        store.ensure_dirs().unwrap();
        write_settings(&global, "flush", &serde_json::json!({
            "chat.log_flush_interval_s": 3600,
            "chat.log_flush_first_s": 3600,
            "chat.room_window_s": 0,
            "chat.room_size_cap_bytes": 4096,
            "chat.room_window_min_drop_bytes": 0,
        }));
        let room = store.room_path("ops");
        let old_row = serde_json::json!({
            "id": "old1",
            "ts": "2020-01-01T00:00:00Z",
            "from": "peer",
            "room": "ops",
            "text": "x".repeat(5000),
        });
        let fresh_row = serde_json::json!({
            "id": "new1",
            "ts": "2099-01-01T00:00:00Z",
            "from": "peer",
            "room": "ops",
            "text": "keep me",
        });
        std::fs::write(&room, format!("{old_row}\n{fresh_row}\n")).unwrap();
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount_chat_flush(&bones, &global, chat).unwrap();
        let id = "timer:pass:chat-flush";

        bones.ask(id).unwrap();
        let first = wait_job(&bones, id, 1);
        assert_eq!(first.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Changed), "first pass flushes both rows");
        assert_eq!(std::fs::read_to_string(&room).unwrap().lines().count(), 2);

        write_settings(&global, "window", &serde_json::json!({
            "chat.log_flush_interval_s": 3600,
            "chat.log_flush_first_s": 3600,
            "chat.room_window_s": 60,
            "chat.room_size_cap_bytes": 4096,
            "chat.room_window_min_drop_bytes": 0,
        }));
        bones.ask(id).unwrap();
        let second = wait_job(&bones, id, 2);
        let after = std::fs::read_to_string(&room).unwrap();
        assert_eq!(after.lines().count(), 1, "window sweep must trim the aged row: {after}");
        assert!(after.contains("new1") && !after.contains("old1"), "{after}");
        assert_eq!(
            second.last.as_ref().map(|r| &r.outcome),
            Some(&Outcome::Changed),
            "trimming an already-flushed room must report Outcome::Changed"
        );

        bones.ask(id).unwrap();
        let third = wait_job(&bones, id, 3);
        assert_eq!(third.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged), "quiet follow-up pass is Unchanged");

        bones.stop();
        let _ = std::fs::remove_dir_all(&global);
    }

    #[cfg(unix)]
    #[test]
    fn proxyaddr_pass_reports_changed_when_watcher_records_activity() {
        use std::collections::HashSet;
        use std::os::unix::net::UnixDatagram;
        use std::sync::atomic::Ordering;

        let global = scratch("proxyaddr-changed");
        let proc_root = global.join("proc");
        std::fs::create_dir_all(proc_root.join("net")).unwrap();
        let tcp_hdr = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        std::fs::write(proc_root.join("net/tcp"), tcp_hdr).unwrap();
        std::fs::write(proc_root.join("net/tcp6"), tcp_hdr).unwrap();

        let start_watcher = |tag: &str| {
            let root = global.join(tag);
            std::fs::create_dir_all(&root).unwrap();
            let mut parts = fleetd_housekeeping::proxyaddr::Parts::new(
                fleetd_housekeeping::proxyaddr::defaults(&[("proxyaddr.sweep_s", serde_json::json!(300.0))]),
                &root,
            );
            parts.proc_root = proc_root.clone();
            parts.addresses = Box::new(|| Some(HashSet::new()));
            let watcher = fleetd_housekeeping::proxyaddr::Watcher::new(parts);
            let (rx, tx) = UnixDatagram::pair().unwrap();
            assert!(watcher.start_with(|_| Some(Box::new(rx))));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while watcher.waits.load(Ordering::SeqCst) < 1 {
                assert!(std::time::Instant::now() < deadline, "watcher thread never completed initial turn");
                std::thread::sleep(Duration::from_millis(10));
            }
            (root, watcher, tx)
        };

        let id = "timer:pass:proxyaddr";
        let (quiet_root, quiet_watcher, _quiet_tx) = start_watcher("quiet");
        let quiet_setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&quiet_root)));
        let quiet_bones = fleetd_bones::Bones::start(&quiet_root).unwrap();
        quiet_bones
            .mount(id, Mount {
                inputs: Vec::new(),
                due_in: None,
                at_start: false,
                doc: "test proxyaddr quiet".into(),
                body: Box::new(ProxyAddrPass::new(Some(quiet_watcher), None, quiet_setting)),
            })
            .unwrap();
        quiet_bones.ask(id).unwrap();
        let first = wait_job(&quiet_bones, id, 1);
        assert_eq!(first.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged));
        quiet_bones.stop();

        let (acted_root, acted_watcher, _acted_tx) = start_watcher("acted");
        acted_watcher.core().record(serde_json::json!({
            "at": 1.0,
            "address": "192.0.2.1",
            "family": "inet",
            "seats": ["seat-a"],
            "rows": [{"seat": "seat-a", "action": "restarted", "rc": 0}],
        }));
        let acted_setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&acted_root)));
        let acted_bones = fleetd_bones::Bones::start(&acted_root).unwrap();
        acted_bones
            .mount(id, Mount {
                inputs: Vec::new(),
                due_in: None,
                at_start: false,
                doc: "test proxyaddr acted".into(),
                body: Box::new(ProxyAddrPass::new(Some(acted_watcher), None, acted_setting)),
            })
            .unwrap();
        acted_bones.ask(id).unwrap();
        let acted = wait_job(&acted_bones, id, 1);
        assert_eq!(
            acted.last.as_ref().map(|r| &r.outcome),
            Some(&Outcome::Changed),
            "watcher activity must report Outcome::Changed on the clock"
        );
        acted_bones.ask(id).unwrap();
        let settled = wait_job(&acted_bones, id, 2);
        assert_eq!(settled.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged), "next quiet pass settles to Unchanged");
        acted_bones.stop();
    }

    #[test]
    fn goal_rearm_seams_reads_counters_census_transcript_and_lead() {
        use fleetd_seats::census::{Census, Source, SourceState};
        use fleetd_seats::goalrearm::Seams;

        let global = scratch("goal-rearm-seams");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let home = global.join("home-a");
        let sid = "0e4a7c1e-0000-4000-8000-000000000001";
        let transcript = home.join("projects/p1").join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        std::fs::write(global.join("settings.json"), serde_json::json!({"seats.integrator_seat": "lead-a"}).to_string()).unwrap();

        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir,
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None)),
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let seams = GoalRearmSeams { roots: &roots, setting: &setting, census: Census::default(), records: &[] };

        // 1. binding reads record session + facts::newest_transcript, and fails closed on incomplete census.
        let rec = serde_json::json!({"config_home": home.to_string_lossy(), "session": sid});
        let bound = seams.binding("seat-a", &rec).unwrap();
        assert_eq!(bound.session, sid);
        assert_eq!(bound.transcript.as_deref(), Some(transcript.as_path()));
        let mut incomplete = Census::default();
        incomplete.sources.insert(Source::ProcListing, SourceState::Unreadable("denied".into()));
        let bad = GoalRearmSeams { roots: &roots, setting: &setting, census: incomplete, records: &[] };
        assert!(bad.binding("seat-a", &rec).is_err(), "incomplete census must fail closed");

        // 2. idle reads gather::counters_path + gather::session_hook_turn (distinguishes BUSY, IDLE, ERRORED).
        let now = 2_000_000.0;
        let cpath = fleetd_seats::gather::counters_path(&global, sid);
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(&cpath, serde_json::json!({"turn-opened-at": now - 10.0, "call-at": now - 2.0}).to_string()).unwrap();
        assert_eq!(seams.idle("seat-a", sid, now), (Some("BUSY".into()), None));

        std::fs::write(&cpath, serde_json::json!({"turn-opened-at": now - 50.0, "turn-ended-at": now - 5.0}).to_string()).unwrap();
        assert_eq!(seams.idle("seat-a", sid, now), (Some("IDLE".into()), Some(now - 5.0)));

        std::fs::write(&cpath, serde_json::json!({"turn-opened-at": now - 50.0, "turn-ended-at": now - 5.0, "turn-ended-error": "API Error: 401"}).to_string()).unwrap();
        assert_eq!(seams.idle("seat-a", sid, now).0.as_deref(), Some("ERRORED"));

        // 3. lead resolves through fleetd_seats::lead::lead_for (including seats.integrator_seat).
        assert_eq!(seams.lead("seat-a", &rec), "lead-a");

        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn goal_rearm_pass_walks_census_once_skips_panes_and_skips_empty_register() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let global = scratch("goal-rearm-pass-cost");
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let proc_root = global.join("proc");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.goal_rearm_enabled": true, "seats.goal_rearm_every_s": 60}).to_string(),
        )
        .unwrap();

        let census_calls = Arc::new(AtomicUsize::new(0));
        let panes_calls = Arc::new(AtomicUsize::new(0));
        let c_cnt = Arc::clone(&census_calls);
        let p_cnt = Arc::clone(&panes_calls);
        let seats = Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
            proc_root,
            Arc::new(move |_| {
                c_cnt.fetch_add(1, Ordering::SeqCst);
                fleetd_seats::census::Census::default()
            }),
            Arc::new(move || {
                p_cnt.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }),
        ));
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir,
            seats,
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let bones = fleetd_bones::Bones::start(&state_root).unwrap();
        let id = "timer:pass:goal-rearm";
        bones
            .mount(
                id,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test goal-rearm cost".into(),
                    body: Box::new(GoalRearmPass {
                        roots,
                        setting,
                        watch: fleetd_seats::goalrearm::Watch::new(global.join(".state")),
                    }),
                },
            )
            .unwrap();

        // 1. With no registered seats, goal-rearm must not walk /proc at all.
        bones.ask(id).unwrap();
        let _ = wait_job(&bones, id, 1);
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            0,
            "empty seat register must not run walk_census"
        );
        assert_eq!(panes_calls.load(Ordering::SeqCst), 0, "goal-rearm must never query panes");

        // 2. Register two seats with transcripts; each pass must walk /proc at most ONCE (never twice via seat_reads).
        let seats_dir = state_root.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        for (seat, sid) in [("seat-a", "sess-a"), ("seat-b", "sess-b")] {
            let home = global.join(format!("home-{seat}"));
            let tx = home.join("projects/p1").join(format!("{sid}.jsonl"));
            std::fs::create_dir_all(tx.parent().unwrap()).unwrap();
            std::fs::write(&tx, "{}\n").unwrap();
            std::fs::write(
                seats_dir.join(format!("{seat}.json")),
                serde_json::json!({"seat": seat, "config_home": home.to_string_lossy(), "session": sid}).to_string(),
            )
            .unwrap();
        }

        bones.ask(id).unwrap();
        let _ = wait_job(&bones, id, 2);
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            1,
            "one goal-rearm pass must walk census exactly once (never a second time via seat_reads)"
        );
        assert_eq!(
            panes_calls.load(Ordering::SeqCst),
            0,
            "goal-rearm must not compute full seat_reads facts or query panes"
        );

        bones.ask(id).unwrap();
        let _ = wait_job(&bones, id, 3);
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            2,
            "two active goal-rearm passes must walk census twice total"
        );
        assert_eq!(panes_calls.load(Ordering::SeqCst), 0);

        bones.stop();
        let _ = std::fs::remove_dir_all(&global);
    }

    /// RED-FIRST TOOTH (meta P0 21112ac03009): a slow `type_wake` (simulating ~3 s Orca `seat_type_as`, 450 ms here)
    /// inside `timer:pass:beacon-pass` must NEVER block the bones clock thread or delay sibling timers, while the wake
    /// still finishes and latches `reach.json` cleanly.
    #[test]
    fn a_slow_type_wake_in_beacon_pass_never_delays_sibling_bones_clock_ticks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        struct SlowWakeSeams {
            sleep: Duration,
            entered: Arc<AtomicBool>,
            typed: Arc<Mutex<Vec<(String, String)>>>,
        }
        impl fleetd_chat::deafwake::Seams for SlowWakeSeams {
            fn type_wake(&self, seat: &str, text: &str) -> fleetd_seats::duty::TypeAs {
                self.entered.store(true, Ordering::SeqCst);
                std::thread::sleep(self.sleep);
                self.typed.lock().unwrap().push((seat.to_owned(), text.to_owned()));
                fleetd_seats::duty::TypeAs::Sent("typed".into())
            }
            fn lead(&self, _seat: &str) -> Option<String> { None }
            fn post(&self, _text: &str, _key: &str) -> Result<bool, String> { Ok(true) }
        }

        struct TickProbe {
            every: Duration,
            ticks: Arc<Mutex<Vec<Instant>>>,
        }
        impl Body for TickProbe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                self.ticks.lock().unwrap().push(Instant::now());
                ctx.wake_in(self.every);
                Outcome::Unchanged
            }
        }

        let global = scratch("beacon-nonblocking");
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({
                "beacons.pass_enabled": true,
                "beacons.deaf_wake_after_min": 0,
                "chat.reach_s": 60,
                "chat.review_reroute_s": 0,
                "alive.notifications": false
            })
            .to_string(),
        )
        .unwrap();
        let state_root = global.join("state");
        let chat_dir = global.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root);
        store.ensure_dirs().unwrap();
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        std::fs::write(
            chat_dir.join(".roster.json"),
            serde_json::json!({"alice": {"home_room": "main", "last_seen": now - 10.0}}).to_string(),
        )
        .unwrap();
        // Pre-seed an empty reach.json latch so the pass acts (not baseline) on our overdue row.
        let latch_path = state_root.join(".state").join("reach.json");
        std::fs::create_dir_all(latch_path.parent().unwrap()).unwrap();
        std::fs::write(&latch_path, "{}").unwrap();

        let room = store.room_path("main");
        std::fs::create_dir_all(room.parent().unwrap()).unwrap();
        let old_ts = fleetd_infra::time::epoch_ts_f64(now - 600.0);
        let row = serde_json::json!({
            "id": "aa1100000001", "ts": old_ts, "from": "bob", "room": "main",
            "text": "@alice [ACT] wake me without stalling the clock"
        });
        std::fs::write(&room, format!("{row}\n")).unwrap();

        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, None)),
            push: owner_push_door(&global),
        };
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_census(Arc::new(OneSeat), &global.join("no-proc")));
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let bones = fleetd_bones::Bones::start(&global).unwrap();

        let entered = Arc::new(AtomicBool::new(false));
        let typed = Arc::new(Mutex::new(Vec::new()));
        let slow_seams = Arc::new(SlowWakeSeams {
            sleep: Duration::from_millis(450),
            entered: Arc::clone(&entered),
            typed: Arc::clone(&typed),
        });
        bones
            .mount(
                "timer:pass:beacon-pass",
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test slow type_wake".into(),
                    body: Box::new(BeaconPass {
                        roots,
                        setting,
                        chat,
                        poster: bones.poster(),
                        worker: BeaconWorker::default(),
                        reach_seams: Some(slow_seams),
                    }),
                },
            )
            .unwrap();

        let ticks = Arc::new(Mutex::new(Vec::new()));
        bones
            .mount(
                "timer:pass:goal-rearm",
                Mount {
                    inputs: Vec::new(),
                    due_in: Some(Duration::from_millis(30)),
                    at_start: true,
                    doc: "sibling clock tick probe".into(),
                    body: Box::new(TickProbe {
                        every: Duration::from_millis(30),
                        ticks: Arc::clone(&ticks),
                    }),
                },
            )
            .unwrap();

        // Wait until sibling probe has started ticking.
        let start = Instant::now();
        while ticks.lock().unwrap().len() < 2 {
            assert!(start.elapsed() < Duration::from_secs(5), "probe never ticked");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Trigger beacon-pass (which runs the 450 ms blocking type_wake) and measure sibling ticks during it.
        let ask_at = Instant::now();
        bones.ask("timer:pass:beacon-pass").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "slow type_wake was never called");
            std::thread::sleep(Duration::from_millis(5));
        }
        let entered_at = Instant::now();
        // Wait for the wake to finish (and reach.json to latch).
        loop {
            let latch_ok = std::fs::read(&latch_path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|v| v.get("aa1100000001:alice").is_some());
            if !typed.lock().unwrap().is_empty() && latch_ok {
                break;
            }
            assert!(Instant::now() < deadline, "slow type_wake never completed and latched reach.json");
            std::thread::sleep(Duration::from_millis(10));
        }
        let done_at = Instant::now();

        let recorded = ticks.lock().unwrap().clone();
        let during_sleep: Vec<Instant> = recorded.iter().copied().filter(|t| *t >= entered_at && *t <= done_at).collect();
        let mut max_gap_ms = 0.0f64;
        let window_ticks: Vec<Instant> = recorded.iter().copied().filter(|t| *t >= ask_at && *t <= done_at).collect();
        for pair in window_ticks.windows(2) {
            let gap = pair[1].duration_since(pair[0]).as_secs_f64() * 1000.0;
            if gap > max_gap_ms {
                max_gap_ms = gap;
            }
        }
        eprintln!(
            "MEASURE beacon_pass_clock_block: wake_ms={:.1} sibling_ticks_during_wake={} max_gap_ms={:.1}",
            done_at.duration_since(entered_at).as_secs_f64() * 1000.0,
            during_sleep.len(),
            max_gap_ms
        );

        bones.stop();
        let _ = std::fs::remove_dir_all(&global);

        assert!(
            during_sleep.len() >= 4,
            "slow 450 ms type_wake starved sibling bones clock ticks: only {} ticks during wake (max_gap={max_gap_ms:.1} ms)",
            during_sleep.len()
        );
        assert!(
            max_gap_ms < 200.0,
            "sibling bones clock tick gap too high during slow type_wake: {max_gap_ms:.1} ms (expected < 200 ms)"
        );
    }
}
