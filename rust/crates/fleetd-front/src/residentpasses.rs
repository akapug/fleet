
use crate::passworker::PassWorker;
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_infra::heap::locked as hold;
use fleetd_seats::cvsource::CvSessions;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

/// One setting's value as duty 11's fleet catalog resolves it (the file over the shipped default); Null when unknown.
#[derive(Clone)]
pub struct Setting(Arc<fleetd_store::SettingsDuty>);

impl Setting {
    pub fn from_duty(duty: Arc<fleetd_store::SettingsDuty>) -> Setting {
        Setting(duty)
    }

    pub fn duty(&self) -> &Arc<fleetd_store::SettingsDuty> {
        &self.0
    }

    /// Use the same live fold for the stack's census and its threshold lookups.
    pub(super) fn off_census(&self, now: f64, tree: Option<&str>) -> Result<fleetd_store::settings::off_census::CensusReading, String> {
        // The caller names the tree; an unnameable one is a tree that reads UNKNOWN, never a false name.
        let tree = tree.map(str::to_owned).unwrap_or_else(|| "this binary's shipped catalogs (unnamed release)".to_owned());
        let mut reading = fleetd_store::settings::off_census::evaluate_shipped(&self.0, now)?;
        reading.tree = tree;
        Ok(reading)
    }

    pub fn found(&self, key: &str) -> Option<Value> {
        self.0
            .fold()
            .get("fleet")
            .and_then(|p| p.lookup(key, None))
            .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
    }

    /// Strict lookup that returns None instead of falling back to shipped defaults on malformed overrides.
    pub fn found_strict(&self, key: &str) -> Option<Value> {
        self.0
            .fold()
            .get("fleet")
            .and_then(|p| p.lookup_strict(key, None).ok())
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

    pub fn num_or_shipped(&self, key: &str) -> f64 {
        self.num(key).unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64(key))
    }

    pub fn text_or_shipped(&self, key: &str) -> String {
        self.text(key).unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text(key))
    }

    pub fn bool_or_shipped(&self, key: &str) -> bool {
        self.value(key)
            .as_bool()
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool(key))
    }

    /// All resolved fleet settings as a map (shipped defaults, culture, and host overrides).
    pub fn fleet_map(&self) -> std::collections::BTreeMap<String, Value> {
        self.0
            .fold()
            .get("fleet")
            .map(|p| {
                p.entries(None)
                    .into_iter()
                    .map(|(k, v, _)| (k, fleetd_store::settings::val::to_serde(&v)))
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub struct CvSource {
    sessions: Arc<Mutex<CvSessions>>,
    setting: Setting,
}

/// What the listing says while cv is absent and no path was set: a part that is not installed is off, not broken.
const CV_ABSENT: &str = "cv is not installed, so the cv listing is off and `fleet q sessions` shows no lane's last activity; it starts by itself once cv is on PATH (https://github.com/emberian/cv)";
const CV_NONE: &str = "the cv listing is off (sessions.cv_exe = none)";
const CV_PAUSED: &str = "the cv listing is off (bones.cv.every_s = 0)";
/// How often a listing switched off by `bones.cv.every_s` 0 looks at the setting again.
const CV_PAUSED_LOOK_S: f64 = 300.0;

/// How often `timer:kernel:source:computer-use` looks: a changed word or program shows within this, at no program start.
const COMPUTER_USE_LOOK: Duration = Duration::from_secs(15);

/// `timer:kernel:source:computer-use`: asks the program `computer.use` names "can" (`fleetd_infra::computer_use`) and keeps
/// the answer for the Switches page, which never starts a program itself. `none` asks nothing.
pub struct ComputerUseSource {
    global: PathBuf,
    setting: Setting,
}

impl Body for ComputerUseSource {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        use fleetd_infra::computer_use::{look, CAN_LIMIT, KEY};
        let word = self.setting.text(KEY).unwrap_or_default();
        if let Some(say) = look(&self.global, &word, crate::phase::own_release_root().as_deref(), std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0)), CAN_LIMIT) {
            eprintln!("fleetd: {say}");
        }
        ctx.wake_in(COMPUTER_USE_LOOK);
        Outcome::Unchanged
    }
}

/// How often `timer:kernel:source:his-computers` looks at the network's own list.
const HIS_COMPUTERS_LOOK: Duration = Duration::from_secs(30);
/// The most the daemon's status may hold: a large network's is some hundred KB.
const TAILNET_STATUS_MAX: usize = 4 * 1024 * 1024;

/// `timer:kernel:source:his-computers`: when the computers the owner writes from leave his network and return
/// (`fleetd_chat::hiscomputers`), from the system daemon's own socket. No program is started and nothing leaves this computer.
pub struct HisComputersSource {
    global: PathBuf,
}

impl Body for HisComputersSource {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(HIS_COMPUTERS_LOOK);
        let Some(status) = crate::server::owner_peer::status(TAILNET_STATUS_MAX, Duration::from_secs(2)) else { return Outcome::Unchanged };
        let store = fleetd_chat::store::resolve_chat_store(&self.global, None);
        match fleetd_chat::hiscomputers::look(&store, &status, fleetd_infra::time::now_epoch() as i64) {
            Ok(0) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(format!("his computers: {why}")),
        }
    }
}

/// One tick's read, or why the listing is off. `run` starts the named program; whether there is a cv here is
/// [`fleetd_seats::sessions::with_cv`]'s to say.
fn cv_listing(every: f64, exe: &str, run: impl FnOnce(&str) -> Result<Vec<Value>, String>) -> Result<Result<Vec<Value>, String>, &'static str> {
    if every <= 0.0 {
        return Err(CV_PAUSED);
    }
    fleetd_seats::sessions::with_cv(exe, run).map_err(|off| match off {
        fleetd_seats::sessions::CvOff::Chosen => CV_NONE,
        fleetd_seats::sessions::CvOff::Absent => CV_ABSENT,
    })
}

/// Number of sessions listed per cv poll.
const CV_ROWS: u64 = 200;
/// Seconds the cv source waits for another cv read's hub lock before refusing HUB_CV_BUSY.
const CV_LOCK_WAIT_S: f64 = 2.0;
/// Seconds until the cv source retries after a busy lock refusal.
const CV_BUSY_RETRY_S: f64 = 60.0;
/// Minutes main may stay red before the landing probe reads red.
const MAIN_RED_AFTER_MIN: f64 = 20.0;

impl Body for CvSource {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = fleetd_infra::settings_read::off_if_unread(self.setting.num("bones.cv.every_s"));
        let rows = CV_ROWS;
        let timeout = std::time::Duration::from_secs(fleetd_bones::settings::READ_TIMEOUT_S);
        let exe = fleetd_infra::settings_read::off_if_unread(self.setting.text("sessions.cv_exe"));
        let tmpdir = self.setting.text("sessions.cv_tmpdir");
        let argv = ["ls", "--json", "--limit"].iter().map(|s| (*s).to_owned()).chain([rows.to_string()]).collect::<Vec<_>>();
        let read = match cv_listing(every, &exe, |exe| fleetd_seats::sessions::cv_run(exe, &argv, tmpdir.as_deref(), Some(timeout), Some(CV_LOCK_WAIT_S))) {
            Ok(read) => read,
            Err(off) => {
                let mut held = hold(&self.sessions);
                // Said once, and only for the absence nobody chose.
                if off == CV_ABSENT && held.off != Some(off) {
                    eprintln!("fleetd: {off}");
                }
                held.off = Some(off);
                held.why = None;
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(if every > 0.0 { every } else { CV_PAUSED_LOOK_S }));
                return Outcome::Unchanged;
            }
        };
        let busy = matches!(&read, Err(why) if why == fleetd_seats::sessions::CV_BUSY);
        let (seen, why) = {
            let mut held = hold(&self.sessions);
            let seen = held.pass(read);
            (seen, held.why.clone())
        };
        for s in &seen {
            ctx.emit_at("session.seen", &s.key(), s.data(), fleetd_infra::time::safe_system_time(s.updated.max(0.0)));
        }
        let retry = CV_BUSY_RETRY_S;
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(if busy { retry.min(every) } else { every }));
        match why {
            Some(why) => Outcome::Failed(why),
            None if seen.is_empty() => Outcome::Unchanged,
            None => Outcome::Changed,
        }
    }
}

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

/// The review reroute's dispatch door (fleetd-chat `Seams::supersede_review`): `(row, stalled, reviewer, why)` -> the
/// superseding row's id, bound over duty 8 by `landtasks::review_reroute`.
pub type RerouteFn = Arc<dyn Fn(&str, &str, &str, &str) -> Result<String, String> + Send + Sync>;

/// Duty 8's two doors the review reroute reads and writes through (fleetd-chat `Seams::review_authors` and
/// `Seams::supersede_review`), bound by `landtasks::review_reroute`.
/// A review dispatch row's authors, by row id.
pub type AuthorsFn = Arc<dyn Fn(&str) -> Result<Vec<String>, String> + Send + Sync>;

/// Where a review dispatch row stands, by row id, busy window and now (fleetd-tasks `Tasks::review_standing`).
pub type StandingFn = Arc<dyn Fn(&str, f64, f64) -> Result<fleetd_chat::deafwake::ReviewStanding, String> + Send + Sync>;

#[derive(Clone)]
pub struct ReviewDoor {
    /// A review dispatch row's authors (its sender, its tip's Fleet-Seat author); Err: its tip's author is unknown.
    pub authors: AuthorsFn,
    /// A review dispatch row's standing: a verdict on its chain or its lane and tip, its reader at work on the tip.
    pub standing: StandingFn,
    /// The superseding send.
    pub supersede: RerouteFn,
    /// The capacity mode that rations each named seat's family (fleetd-tasks `Tasks::seat_rations`).
    pub rations: fleetd_tasks::SeatRations,
}

/// The roots a seat pass reads: duty 2 over this front's roots, the chat store it posts into, the owner's channel.
#[derive(Clone)]
pub struct Roots {
    pub global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: PathBuf,
    pub seats: Arc<fleetd_seats::SeatsDuty>,
    pub push: PushFn,
}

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

fn machine_post(roots: &Roots, sender: &str, room: &str, text: &str, key: &str) -> Result<bool, String> {
    let store = fleetd_chat::store::ChatStore::new(&roots.chat_dir, &roots.state_root).with_settings_root(&roots.global);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
    let target = if room.starts_with(fleetd_chat::store::DM_PREFIX) {
        store.resolve_dm_target(room).unwrap_or_else(|_| room.to_owned())
    } else {
        room.to_owned()
    };
    fleetd_chat::post::machine_row(&store, &target, sender, text, seed.as_ref(), Some(key)).map(|_| true).map_err(|e| e.to_string())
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
        let reads = roots.seats.seat_event_reads()?;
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
    fn leads(&self, _seat: &str, record: &Map<String, Value>) -> Vec<String> {
        let mut order = self.roots.seats.lead_candidates(record, &|key| self.setting.found(key));
        if let Some(keeper) = fleetd_seats::realms::keeper_of(&self.roots.global, None, &[fleetd_seats::seatevents::SENDER, "rust/crates/fleetd-seats/src/seatevents.rs"]) {
            if !order.iter().any(|l| l.eq_ignore_ascii_case(&keeper)) {
                let own = self.roots.seats.lead_candidates(&Map::new(), &|key| (key == "seats.integrator_seat").then(|| self.setting.found(key)).flatten());
                let fleets = own.first().and_then(|own| order.iter().position(|l| l.eq_ignore_ascii_case(own)));
                order.insert(fleets.unwrap_or(order.len()), keeper);
            }
        }
        order
    }
    fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String> {
        machine_post(&self.roots, fleetd_seats::seatevents::SENDER, room, text, key)
    }
    /// The ask behind a seat's down reading, through the one reader of the relaunch queue: [`promised`] says whether a
    /// restart still stands for it, [`phrase`] renders the ask in the queue's own words (who asked, when, what it waits
    /// on). A take-back leaves it `None`, so the seat's own death is still told as a crash.
    fn restart_asked(&self, seat: &str) -> Option<String> {
        let records = self.roots.state_root.join("seats");
        fleetd_seats::relaunchqueue::promised(&records, seat).then(|| fleetd_seats::relaunchqueue::read(&records, seat))
            .flatten().map(|q| fleetd_seats::relaunchqueue::phrase(&q))
    }
    /// The ask behind a seat's down reading when a restart WAS ASKED FOR but never came back: its promise elapsed
    /// (`TAKEN_BACK` set) and the seat is still down, through the one reader of the relaunch queue ([`not_back`]).
    /// `None` when no restart stands, or when its promise still stands (then [`restart_asked`] answers it).
    fn restart_not_back(&self, seat: &str) -> Option<String> {
        let records = self.roots.state_root.join("seats");
        fleetd_seats::relaunchqueue::not_back(&records, seat)
    }
    fn push(&self, body: &str, title: &str, reference: &str) -> Option<Result<bool, String>> {
        Some(Ok((self.roots.push)(body, title, reference)))
    }
    fn helper_titles(&self, seat: &str) -> Option<Vec<String>> {
        let Some(lines) = self.roots.seats.helper_lines() else { return None };
        let record = self.roots.seats.records().ok()?.remove(seat)?;
        let pids = if fleetd_seats::duty::claude_harness(&record) { Vec::new() } else { self.roots.seats.live_seat_pids(&record, seat) };
        let rows = lines(&record, &pids, self.roots.seats.proc_dir()).ok()?;
        Some(rows.into_iter().filter_map(|row| row.get("label").and_then(Value::as_str).map(str::to_owned)).collect())
    }
    fn free(&self, seat: &str) -> Result<bool, String> {
        self.roots.seats.free_hung_turn(seat, fleetd_seats::duty::model::REST_QUIET_DEFAULT_S)
    }
    fn tell_go_on(&self, seat: &str) -> Result<bool, String> {
        self.roots.seats.tell_go_on(seat)
    }
    fn resume(&self, seat: &str) -> Result<bool, String> {
        self.roots.seats.resume_as_seat_events(seat)
    }
}

const SEATEVENTS_PASS_EVERY_S: f64 = 300.0;
const SEATEVENTS_ROOM: &str = "seats";
pub struct SeatEventsPass {
    roots: Roots,
    setting: Setting,
}

impl Body for SeatEventsPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(SEATEVENTS_PASS_EVERY_S));
        let teammates = self.setting.value("alive.teammates").as_bool();
        if self.setting.value("seatevents.enabled").as_bool() != Some(true) || teammates != Some(true) {
            return Outcome::Unchanged;
        }
        let cfg = fleetd_seats::seatevents::Config {
            room: SEATEVENTS_ROOM.to_owned(),
            deaf_turn_s: 1800.0,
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
/// `#seats` under the beacons label.
struct DeafWakeSeams<'a> {
    roots: &'a Roots,
    setting: &'a Setting,
    /// Duty 8's dispatch door for the review reroute; None leaves every reroute advisory.
    reroute: Option<&'a ReviewDoor>,
}

impl fleetd_chat::deafwake::Seams for DeafWakeSeams<'_> {
    fn type_wake(&self, seat: &str, text: &str) -> fleetd_seats::duty::TypeAs {
        // A seat that reads its messages itself on another computer has no pane here: the door's refusal says so.
        if self.roots.seats.guest_sessions(seat) == Some(0) {
            return self.roots.seats.guest_start(seat);
        }
        // A seat with no window takes no line: its waiting rows start its turns, once each, by the beacon pass's own waker.
        if self.roots.seats.records().is_ok_and(|all| all.get(seat).is_some_and(fleetd_seats::recipe::headless)) {
            return fleetd_seats::duty::TypeAs::Held("it has no window: a waiting message starts its next turn".into());
        }
        fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_chat::deafwake::SENDER, text)
    }
    fn arm(&self, seat: &str) -> String {
        let record = self.roots.seats.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
        fleetd_chat::beaconcensus::own_arm(&fleetd_chat::settings::Settings::new(&self.roots.global), &record, seat).typed()
    }
    /// The first name in duty 2's paging order (the seat's register record through lead.rs `candidates`) that is not the
    /// seat itself: the same walk seat-events takes, so a rested lead is reached through its stand-in here too.
    fn lead(&self, seat: &str) -> Option<String> {
        let record = self.roots.seats.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
        self.roots.seats.lead_candidates(&record, &|key| self.setting.found(key)).into_iter().find(|l| !l.eq_ignore_ascii_case(seat))
    }
    fn post(&self, text: &str, key: &str) -> Result<bool, String> {
        machine_post(self.roots, fleetd_chat::deafwake::SENDER, SEATEVENTS_ROOM, text, key)
    }
    /// Its record in duty 2's register, by the one reading of a role word (fleetd-seats keycheck.rs).
    fn recorded_role(&self, seat: &str) -> Option<String> {
        let records = self.roots.seats.records().ok()?;
        records.iter().find(|(name, _)| name.eq_ignore_ascii_case(seat)).and_then(|(_, rec)| fleetd_seats::keycheck::role_word(rec))
    }
    /// The rerouter's candidate evidence: each named seat's `fleet seat state` word over duty 2's ONE census walk (`SeatsDuty::verdicts_now`, read only when a reroute is due), so a pass pays one walk however many seats the roster holds; a seat whose verdict does not read is Unknown, which no review is rerouted to.
    fn seat_states(&self, names: &[String]) -> std::collections::BTreeMap<String, String> {
        self.roots.seats.verdicts_now(names).into_iter()
            .map(|(seat, word)| (seat, word.unwrap_or_else(|_| fleetd_seats::state::UNKNOWN.to_owned()))).collect()
    }
    /// The reach sweep's turn clock from the seats REGISTER, not the chat roster (whose `session` can lag it): the
    /// record's `session`, else its `session_prev`, through `fleetd_seats::gather::hook_times` (duty 2's reader).
    fn seat_turn(&self, seat: &str, _store: &fleetd_chat::store::ChatStore, now: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
        let record = self.roots.seats.records().ok().and_then(|mut all| all.remove(seat))?;
        let session = ["session", "session_prev"]
            .iter()
            .find_map(|k| record.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))?;
        fleetd_seats::gather::hook_times(&self.roots.global, session, now)
    }
    fn standing_pages(&self, now: f64, after_s: f64) -> Vec<(String, f64, String)> { self.roots.seats.standing_pages(now, after_s) }
    /// The review reroute's superseding send through duty 8 (`Tasks::reroute_review`), never a shelled `fab`.
    fn supersede_review(&self, row: &str, stalled: &str, reviewer: &str, why: &str) -> Result<String, String> {
        match self.reroute {
            Some(door) => (door.supersede)(row, stalled, reviewer, why),
            None => Err("no dispatch book is bound on this front".into()),
        }
    }
    /// A review dispatch row's authors through duty 8 (`Tasks::review_authors`).
    fn review_authors(&self, row: &str) -> Result<Vec<String>, String> {
        self.reroute.map_or(Ok(Vec::new()), |door| (door.authors)(row))
    }
    /// A review dispatch row's standing through duty 8 (`Tasks::review_standing`).
    fn review_standing(&self, row: &str, busy_s: f64, now: f64) -> Result<fleetd_chat::deafwake::ReviewStanding, String> {
        self.reroute.map_or(Ok(fleetd_chat::deafwake::ReviewStanding::default()), |door| (door.standing)(row, busy_s, now))
    }
    /// Each seat's repository: the git common directory of its register `worktree` (duty 2's register), the same reading the dispatch book gives the row's repo_root, so a seat in any worktree of the repository under review matches it.
    fn seat_records(&self) -> Option<std::collections::BTreeMap<String, Map<String, Value>>> {
        self.roots.seats.records().ok()
    }
    /// Each seat's free lanes off the fresh slots memos: duty 10's one free-lanes reader, as `fleet plan` and the idle-seat
    /// wake read it. No fresh memo proves no limit.
    fn seat_lanes(&self) -> Option<std::collections::BTreeMap<String, i64>> {
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
        let room = fleetd_planner::reading::headroom_at(&self.roots.global, now).unwrap_or_default();
        Some(room.into_iter().filter_map(|(seat, h)| Some((seat, h.free_lanes?))).collect())
    }
    /// The mode that rations each seat's family, duty 10's own reading, through the dispatch door's one binding.
    fn seat_rations(&self, names: &[String]) -> fleetd_chat::deafwake::Rations {
        self.reroute.map_or_else(Default::default, |door| (door.rations)(names))
    }
    fn seat_repos(&self) -> Option<std::collections::BTreeMap<String, String>> {
        let records = self.roots.seats.records().ok()?;
        Some(records.into_iter().filter_map(|(seat, record)| {
            let worktree = record.get("worktree").and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty())?;
            let (_, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(std::path::Path::new(worktree))?;
            Some((seat, common.display().to_string()))
        }).collect())
    }
}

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
    fn no_agent(&self, seat: &str) -> Option<String> {
        // Only the guest's own machine sees its program; the door asks it (fleetd-seats guestdoor.rs).
        if self.roots.seats.guest_sessions(seat).is_some() {
            return None;
        }
        if let Some(census) = self.chat.and_then(|c| c.cached_seat_census(seat)) {
            return self.roots.seats.no_agent_with(seat, &census);
        }
        match self.roots.seats.verdict(seat) {
            Err(e) => Some(format!("its program did not read ({e})")),
            Ok((_, facts)) if facts.program.as_word() != Some(fleetd_seats::state::RUNNING) => {
                Some(facts.details.get("program").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| "no live agent of this seat".to_owned()))
            }
            Ok(_) => None,
        }
    }
    fn type_line(&self, seat: &str, line: &str) -> fleetd_seats::duty::TypeAs {
        if self.roots.seats.guest_sessions(seat).is_some() {
            return self.roots.seats.guest_start(seat);
        }
        if self.record(seat).is_some_and(|record| fleetd_seats::recipe::headless(&record)) {
            return self.roots.seats.headless_turn(seat, line);
        }
        fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_chat::beaconcensus::SENDER, line)
    }
    fn pastes(&self, seat: &str) -> bool {
        fleetd_seats::duty::seat_pastes(&self.roots.seats, seat)
    }
    fn turn_runs(&self, seat: &str) -> Option<bool> {
        let (_, facts) = self.roots.seats.verdict(seat).ok()?;
        match facts.program.as_word()? {
            fleetd_seats::state::RUNNING => Some(true),
            fleetd_seats::state::NOT_RUNNING => Some(false),
            _ => None,
        }
    }
    fn setting(&self, key: &str) -> Value {
        self.setting.value(key)
    }
}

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
    fn no_agent(&self, seat: &str) -> Option<String> {
        self.seams().no_agent(seat)
    }
    fn type_line(&self, seat: &str, line: &str) -> fleetd_seats::duty::TypeAs {
        self.seams().type_line(seat, line)
    }
    fn pastes(&self, seat: &str) -> bool {
        self.seams().pastes(seat)
    }
    fn turn_runs(&self, seat: &str) -> Option<bool> {
        self.seams().turn_runs(seat)
    }
    fn setting(&self, key: &str) -> Value {
        self.setting.value(key)
    }
}

/// A held wake is offered again this often.
const HELD_EVERY_S: f64 = 15.0;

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
    /// Minutes a seat stays DEAF before the beacon pass wakes/pages its lead (prior default `beacons.deaf_wake_after_min`).
    const DEAF_WAKE_AFTER_MIN: f64 = 10.0;
    let after_s = DEAF_WAKE_AFTER_MIN * 60.0;
    // A held seat's waiting rows reach its lead unless seats.rest_rows_to says hold (fleetd-seats duty.rs ROWS_TO_KEY).
    let rows_to = setting.text_or_shipped(fleetd_seats::duty::ROWS_TO_KEY);
    let held_to_lead = rows_to.trim() == "lead";
    if after_s > 0.0 || held_to_lead {
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let mut rows = posted.rep.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
        // A seat the keeper typed this pass (beaconpass.rs `rearm_pass`) gets no second line in it for a rest that just ended.
        let typed = posted.sent.get("panewake").and_then(Value::as_array).cloned().unwrap_or_default();
        for row in rows.iter_mut().filter(|r| typed.contains(&r["seat"])) { row["typed"] = Value::Bool(true); }
        let seams = DeafWakeSeams { roots, setting, reroute: None };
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
    match parts.time("repeat-ask", || chat.sweep_repeat_ask(fleetd_bones::clock::now_utc().as_unix_f64())) {
        Ok(s) => {
            moved |= s.asked > 0;
            // Where no keeper is awake, the alarm may open the expert experts.alarm_open names for it (fleetd-seats
            // expertwake.rs); off by default.
            for a in s.alarms {
                if let Some(line) = fleetd_seats::duty::open_for_alarm(&roots.seats, &a.asks, &a.to, &a.text, fleetd_bones::clock::now_utc().as_unix_f64()) {
                    eprintln!("{line}");
                }
            }
        }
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

/// Between two passes a wake that was held at an agent's window, its sender told that it goes in by itself, is offered again
/// every [`HELD_EVERY_S`]: the window is free again after seconds.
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
    worker: PassWorker,
    /// When the next whole pass is due, and whether the worker's next turn is one.
    next_pass: f64,
    whole: Arc<std::sync::atomic::AtomicBool>,
    /// Optional reach seams override (always `None` in production; tests inject a slow `type_wake` seam).
    reach_seams: Option<Arc<dyn fleetd_chat::deafwake::Seams + Send + Sync>>,
    /// Duty 8's dispatch door the review reroute supersedes a stalled row through.
    reroute: Option<ReviewDoor>,
}

impl Body for BeaconPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(HELD_EVERY_S));
        if !fleetd_chat::attendance::PASS_ENABLED {
            return Outcome::Unchanged;
        }
        let BeaconPass { roots, setting, chat, poster, worker, next_pass, whole, reach_seams, reroute } = self;
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        // Whoever asks for the pass by name gets the whole of it.
        if ctx.trigger != "deadline" || now >= *next_pass {
            *next_pass = now + fleetd_chat::attendance::PASS_EVERY_S.max(60.0);
            whole.store(true, std::sync::atomic::Ordering::SeqCst);
        } else if !chat.wakes_held() {
            return Outcome::Unchanged;
        }
        worker.turn(now, || {
            let (roots, setting, chat, poster, whole) = (roots.clone(), setting.clone(), Arc::clone(chat), poster.clone(), Arc::clone(whole));
            let (override_seams, reroute) = (reach_seams.clone(), reroute.clone());
            move |_| {
                if !whole.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    chat.offer_held(&BeaconPaneSeams { roots: &roots, setting: &setting, chat: Some(&chat) });
                    return Ok(());
                }
                let default_seams = DeafWakeSeams { roots: &roots, setting: &setting, reroute: reroute.as_ref() };
                let seams: &dyn fleetd_chat::deafwake::Seams = override_seams.as_deref().map_or(&default_seams, |s| s);
                run_beacon_pass_once(&roots, &setting, &chat, &poster, seams).map(drop)
            }
        })
    }
}

/// The setting as the address watcher reads it: duty 11's fleet catalog at each read.
fn watcher_setting(setting: &Setting) -> fleetd_housekeeping::proxyaddr::Setting {
    let s = setting.clone();
    Arc::new(move |key: &str| s.value(key))
}

pub struct ProxyAddrPass {
    watcher: Option<fleetd_housekeeping::proxyaddr::Watcher>,
    refused: Option<String>,
    seen: (u64, Value, Value),
}

impl ProxyAddrPass {
    fn new(watcher: Option<fleetd_housekeeping::proxyaddr::Watcher>, refused: Option<String>) -> Self {
        Self { watcher, refused, seen: (0, Value::Array(Vec::new()), Value::Array(Vec::new())) }
    }
}

impl Body for ProxyAddrPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let Some(watcher) = self.watcher.as_ref() else {
            return self.refused.clone().map_or(Outcome::Unchanged, Outcome::Failed);
        };
        let every = 300.0_f64;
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
    project.and_then(|p| fleetd_seats::standin::lead_now(&roots.global, &p, fleetd_store::time::now()).ok().flatten()).unwrap_or_else(|| seat.to_owned())
}

fn proxyaddr_watcher(roots: &Roots, setting: &Setting) -> Result<fleetd_housekeeping::proxyaddr::Watcher, String> {
    use fleetd_housekeeping::{proxyaddr, proxyanswers};
    let room = "alerts".to_owned();
    let mut parts = proxyaddr::Parts::new(watcher_setting(setting), &roots.global);
    let seats = roots.seats.clone();
    parts.revive = Some(Box::new(move |spent| seats.revive_proxies(spent)));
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
    {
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

/// native-only: whether the ledger file is there, no row
fn mount_proxyaddr(bones: &fleetd_bones::Bones, roots: &Roots, setting: &Setting) -> Result<(), String> {
    let every = 300.0_f64;
    let live = fleetd_tasks::settings::Settings::load(&roots.global).is_ok_and(|st| roots.global.join(&st.ledger_file).is_file());
    let enabled = live && setting.value("proxyaddr.enabled").as_bool() == Some(true)
        && fleetd_infra::parts::own_proxy(setting.value(fleetd_infra::parts::PROXY).as_str());
    let (watcher, refused) = if enabled {
        match proxyaddr_watcher(roots, setting) {
            Ok(w) => (Some(w), None),
            Err(why) => (None, Some(why)),
        }
    } else {
        (None, None)
    };
    let due_in = watcher.is_some().then(|| fleetd_infra::time::safe_duration_secs(every));
    let at_start = watcher.is_none();
    bones
        .mount("timer:pass:proxyaddr", Mount {
            inputs: Vec::new(),
            due_in,
            at_start,
            doc: "the address watcher's clock row: a seat proxy whose upstream socket sat on an address that left is restarted".into(),
            body: Box::new(ProxyAddrPass::new(watcher, refused)),
        })
        .map_err(|e| format!("duty 2 proxyaddr: {e}"))
}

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

struct UnshownPass { global: PathBuf, state_root: PathBuf }

impl Body for UnshownPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        if let Some(next) = fleetd_actuators::notify_cli::send_unshown(&self.global, &self.state_root) {
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(next));
        }
        Outcome::Unchanged
    }
}

pub fn mount_unshown_pass(bones: &fleetd_bones::Bones, global: &Path, state_root: &Path) -> Result<(), String> {
    let inputs = vec![fleetd_bones::clock::Input::File(fleetd_infra::pushproof::path(global))];
    let body = Box::new(UnshownPass { global: global.to_path_buf(), state_root: state_root.to_path_buf() });
    let doc = "a web push no device of the owner showed in time goes by ntfy, once".into();
    bones.mount("timer:pass:unshown", Mount { inputs, due_in: None, at_start: true, doc, body }).map_err(|e| format!("duty 14 unshown: {e}"))
}

struct TierGuardPass {
    hk: Arc<fleetd_housekeeping::HousekeepingDuty>,
    /// The estate's loaded settings fold (duty 11's `SettingsDuty`), the one this front holds and reads its settings through.
    fold: Arc<fleetd_store::SettingsDuty>,
    setting: Setting,
}

impl Body for TierGuardPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(fleetd_housekeeping::tierguard::SWEEP_S));
        if !fleetd_infra::settings_read::off_if_unread(self.setting.value("tierguard.enabled").as_bool()) {
            return Outcome::Unchanged;
        }
        match self.hk.tierguard_tick(&self.fold) {
            Some(_) => Outcome::Changed,
            None => Outcome::Unchanged,
        }
    }
}

/// Mount Duty 13's tier guard (`timer:pass:tierguard`) on `bones`, on duty 5's clock.
pub fn mount_tierguard_pass(bones: &fleetd_bones::Bones, hk: Arc<fleetd_housekeeping::HousekeepingDuty>, fold: Arc<fleetd_store::SettingsDuty>, setting: Setting) -> Result<(), String> {
    let due_in = Some(fleetd_infra::time::safe_duration_secs(fleetd_housekeeping::tierguard::SWEEP_S));
    let doc = "the tier guard's clock row: unnamed systemd-run units of app.slice moved into agents-tools.slice".into();
    bones
        .mount(
            "timer:pass:tierguard",
            Mount { inputs: Vec::new(), due_in, at_start: false, doc, body: Box::new(TierGuardPass { hk, fold, setting }) },
        )
        .map_err(|e| format!("duty 13 tierguard: {e}"))
}

/// `timer:pass:incidents` (ledger/duty5.jsonl, Duty 13): resident incident watch mounted on Duty 5's clock.
struct IncidentsPass {
    engine: Arc<Mutex<fleetd_housekeeping::incidents::IncidentEngine>>,
    snapshot: fleetd_housekeeping::incidents::SharedIncidentSnapshot,
    global: PathBuf,
}

const INCIDENTS_EVERY_S: f64 = 300.0;

fn incidents_every_s(global: &Path) -> f64 {
    let mut scoped = std::collections::BTreeMap::new();
    fleetd_infra::scoped_env::apply(global, &mut scoped);
    scoped
        .get("FLEETD_TEST_INCIDENTS_EVERY_S")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(INCIDENTS_EVERY_S)
}

impl Body for IncidentsPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_else(|_| {
            fleetd_bones::clock::now_utc().as_unix_f64()
        });
        let settings = fleetd_housekeeping::settings::Settings::load(&self.global);
        const SCHEDULER_FLOOR_S: f64 = 1.0;
        let floor_s = SCHEDULER_FLOOR_S;
        let every_s = incidents_every_s(&self.global).max(floor_s);
        if !settings.bool("incidents.enabled") {
            if let Ok(mut g) = self.snapshot.lock() {
                *g = None;
            }
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(every_s));
            return Outcome::Unchanged;
        }
        let (snap, next_s) = {
            let mut guard = self.engine.lock().unwrap_or_else(|e| e.into_inner());
            let snap = guard.run_pass(&settings, now);
            let next_s = guard.next_wake_s(&settings, now);
            (snap, next_s)
        };
        let has_red = snap.rows.iter().any(|r| r.status == fleetd_housekeeping::incidents::Status::Red);
        if let Ok(mut g) = self.snapshot.lock() {
            *g = Some(snap);
        }
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(next_s));
        if has_red {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

fn flip_hold_active(
    decision: &fleetd_bones::health_passes::flips::FlipHold,
    opened: f64,
    now: f64,
    unread_max_s: f64,
) -> bool {
    match decision {
        fleetd_bones::health_passes::flips::FlipHold::Pass => false,
        fleetd_bones::health_passes::flips::FlipHold::Hold { .. } => true,
        fleetd_bones::health_passes::flips::FlipHold::Unread { .. } => now < opened + unread_max_s.max(0.0),
    }
}

/// The front's own socket beneath its state root, where every client dials it.
pub fn front_socket(state_root: &Path) -> PathBuf {
    crate::listen::SOCKET_REL.iter().fold(state_root.to_path_buf(), |p, part| p.join(part))
}

/// A front is giving its socket to the next one: its accept gate stands beside the socket, or it says it is stopping.
pub fn front_handing_over(state_root: &Path) -> bool {
    front_socket(state_root).with_file_name(crate::handover::GATE_SOCK).exists()
        || fleetd_infra::fs::read_regular(&state_root.join(crate::phase::PHASE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|doc| doc.get("phase").and_then(Value::as_str) == Some("stopping"))
}

/// Mount Duty 13's resident incident watch (`timer:pass:incidents`) on `bones`, sharing live state
/// with `HousekeepingDuty` and returning the `incident-resume` callback for `fleetd_bones::flips`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mount_incidents_pass(
    bones: &Arc<fleetd_bones::Bones>,
    roots: &Roots,
    hk: Arc<fleetd_housekeeping::HousekeepingDuty>,
    setting: Setting,
    flips: fleetd_bones::flips::Flips,
    web_slots: Option<crate::server::WebStackSlots>,
    stands: Option<fleetd_gates::watch::stand::Held>,
    hub: Option<fleetd_bones::stack_pass::look::Held>,
    tasks: Arc<fleetd_tasks::Tasks>,
) -> Result<fleetd_bones::flips::Resume, String> {
    use fleetd_housekeeping::incidents::{
        probe_front_socket_hello, restart_residents_systemd, scan_hog_tool_children,
        snapshot_is_green, AlertEvent, AlertOwner, IncidentEngine, IncidentSeams,
        IncidentSnapshot, LeadSample, ProbeReading, ProjectGrowth, QuotaRoom, Status, OWNER_ALERT_KIND,
    };

    let started = fleetd_bones::clock::now_utc().as_unix_f64();
    let global = hk.global_dir().to_path_buf();
    let state_dir = global.join(".state");
    let snapshot = hk.incidents_snapshot();

    let alert_roots = roots.clone();
    let alert_global = global.clone();
    let alert_setting = setting.clone();
    let alert: fleetd_housekeeping::incidents::AlertFn = Arc::new(move |ev: &AlertEvent| {
        let key = format!("incident/{}/{}", ev.incident, ev.at as i64);
        // Meta's paging rule: non-storm owner alerts use digest kind (`OWNER_ALERT_KIND = "notice"`,
        // outside `notify.phone_kinds`); exhausted 2-in-6h tries route as `[ACT]` rows to FleetLead.
        let push_owner = || {
            fleetd_actuators::notify_cli::owner_push(
                &alert_global,
                &ev.text,
                &format!("incident: {}", ev.incident),
                OWNER_ALERT_KIND,
                "incidents",
                Some(&ev.incident),
            )
        };
        let post_lead = |_fallback_room: &str| {
            let lead = fleetd_seats::realms::keeper_of(&alert_global, None, &[fleetd_housekeeping::incidents::code_of(&ev.incident)])
                .or_else(|| alert_setting.text("incidents.lead_seat")).unwrap_or_default();
            let (room, text) = if !lead.trim().is_empty() {
                let seat = lead.trim();
                (fleetd_chat::store::dm_room(seat), fleetd_chat::store::address_dm_text(seat, &ev.text))
            } else {
                ("alerts".to_owned(), ev.text.clone())
            };
            let lead_key = format!("{key}/lead");
            machine_post(&alert_roots, "incident-watch", &room, &text, &lead_key).unwrap_or(false)
        };
        if let Some(target) = ev.target_seat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let room = fleetd_chat::store::dm_room(target);
            let text = fleetd_chat::store::address_dm_text(target, &ev.text);
            let seat_key = format!("{key}/seat/{target}");
            return machine_post(&alert_roots, "incident-watch", &room, &text, &seat_key)
                .unwrap_or(false)
                || post_lead("alerts");
        }
        match ev.owner {
            AlertOwner::Owner => push_owner(),
            AlertOwner::FleetLead => post_lead("alerts"),
            AlertOwner::FabLead => post_lead("alerts"),
            AlertOwner::OwnerAndFleetLead => {
                let a = push_owner();
                let b = post_lead("alerts");
                a || b
            }
        }
    });

    // Point 1: wire real `door.hook_homes` + `converge_hook_homes` repair.
    let hook_patterns: Vec<String> = setting
        .value(fleetd_seats::seathooks::HOOK_HOMES_KEY)
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let fleet_home = global.parent().unwrap_or(&global);
    let expanded_hook_homes = fleetd_seats::home::config_homes(&hook_patterns, fleet_home);
    let hook_homes = (!expanded_hook_homes.is_empty()).then_some(expanded_hook_homes);
    let sync_global = global.clone();
    let sync_hook_homes: Arc<dyn Fn() -> Result<String, String> + Send + Sync> = Arc::new(move || {
        let applied = fleetd_seats::duty::converge_hook_homes(&sync_global);
        if applied.refused.is_empty() {
            Ok(applied.line())
        } else {
            Err(applied.line())
        }
    });

    // Point 1: wire real Tier-2 tailnet rebinder and Tier-3 bounded systemd restart.
    let tailnet_rebind = web_slots.as_ref().map(|ws| {
        let slot = Arc::clone(&ws.tailnet_rebind);
        Arc::new(move || match slot.get() {
            Some(f) => f(),
            None => Err("no repair connected: tailnet rebinder not bound yet".into()),
        }) as Arc<dyn Fn() -> Result<String, String> + Send + Sync>
    });
    let restart_setting = setting.clone();
    let restart_residents: Arc<dyn Fn() -> Result<String, String> + Send + Sync> = Arc::new(move || {
        let timeout_s = restart_setting.num_or_shipped("incidents.remedy_timeout_s").clamp(5.0, 300.0);
        restart_residents_systemd(
            &restart_setting.text_or_shipped("release.follow.front_unit"),
            fleetd_infra::time::safe_duration_secs(timeout_s),
        )
    });

    let console_enabled = setting.bool_or_shipped("console.enabled");
    let console_port = setting.num_or_shipped("console.port") as u16;
    let tailnet_bind = setting.text("console.tailnet_bind").unwrap_or_default();
    let loopback_health_addr = console_enabled.then(|| format!("127.0.0.1:{console_port}"));
    let tailnet_probe_addr = (console_enabled && !tailnet_bind.trim().is_empty())
        .then(|| format!("{}:{console_port}", tailnet_bind.trim()));

    let landing = stands.map(|held| {
        Arc::new(move |now: f64| {
            let held = fleetd_bones::clock::hold(&held);
            [held.still(now), held.main_red(now, MAIN_RED_AFTER_MIN)].map(|(well, said)| match well {
                Some(true) => ProbeReading::green(said),
                Some(false) => ProbeReading::red(said),
                None => ProbeReading::unknown(said),
            })
        }) as Arc<dyn Fn(f64) -> [ProbeReading; 2] + Send + Sync>
    });

    // Point 1 & 2: wire real `stack_pass` Hub vitals reader (UNKNOWN until first hub look runs).
    let vitals_reading = hub.map(|h| {
        Arc::new(move |now: f64| {
            let guard = fleetd_bones::clock::hold(&h);
            if guard.at.is_none() {
                return ProbeReading::unknown("not read: stack-hub look has not run yet");
            }
            let items = guard.items(now);
            let mut broken = Vec::new();
            let mut ok_count = 0usize;
            for item in &items {
                match item.state {
                    fleetd_bones::stack_pass::LayerState::Broken => {
                        broken.push(format!("{}: {}", item.item, item.reading));
                    }
                    fleetd_bones::stack_pass::LayerState::Ok => ok_count += 1,
                    fleetd_bones::stack_pass::LayerState::Amber => {}
                    fleetd_bones::stack_pass::LayerState::Unmeasured => {}
                }
            }
            if !broken.is_empty() {
                ProbeReading::red(broken.into_iter().take(6).collect::<Vec<_>>().join("; "))
            } else if ok_count == 0 {
                ProbeReading::unknown("not read: all hub vitals unmeasured")
            } else {
                ProbeReading::green(format!("{ok_count} hub vital(s) nominal"))
            }
        }) as Arc<dyn Fn(f64) -> ProbeReading + Send + Sync>
    });

    // Point 1: wire real `quota-underburn` headroom source from `planner.pace_record` (`even-pace.json`).
    let quota_global = global.clone();
    let quota_setting = setting.clone();
    let quota_rooms: Arc<dyn Fn(f64) -> Result<Vec<QuotaRoom>, String> + Send + Sync> = Arc::new(move |now: f64| {
        let rel = quota_setting.text_or_shipped("planner.pace_record");
        let path = quota_global.join(if rel.trim().is_empty() {
            fleetd_infra::settings_read::fleet_default_text("planner.pace_record")
        } else {
            rel.trim().to_owned()
        });
        let max_bytes = quota_setting.num_or_shipped("planner.pace_record_max_bytes") as u64;
        let vendor_max_age = quota_setting.num("capacity.vendor_max_age_s").unwrap_or(1800.0);
        let pools = fleetd_planner::pools::read_pools(&path, now, max_bytes, vendor_max_age, None)?;
        let planner = fleetd_planner::settings::Settings::load(&quota_global).unwrap_or_else(|_| fleetd_planner::settings::Settings::empty());
        let (pools, _) = fleetd_planner::offboard::drop_pools(pools, &planner);
        Ok(pools
            .into_iter()
            .map(|p| {
                let waste = fleetd_planner::modes::soonest_waste(&p);
                QuotaRoom { pool: p.name, waste }
            })
            .collect())
    });

    // The lead seats, each with what seat-health's last look says of it: `dead-lead` judges no seat itself.
    let lead_roots = roots.clone();
    let lead_setting = setting.clone();
    let lead_samples: Arc<dyn Fn() -> Result<Vec<LeadSample>, String> + Send + Sync> = Arc::new(move || {
        let all_records = lead_roots.seats.records()?;
        let configured_lead = lead_setting.text("incidents.lead_seat").unwrap_or_default();
        let configured_lead = configured_lead.trim();
        let mut project_leads: std::collections::BTreeMap<String, Option<String>> = std::collections::BTreeMap::new();
        let mut lead_seats: Vec<String> = Vec::new();
        for (seat, record) in &all_records {
            let is_role_lead = record
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("lead"))
                || (!configured_lead.is_empty() && seat == configured_lead)
                || record
                    .get("project")
                    .and_then(Value::as_str)
                    .and_then(|p| {
                        project_leads
                            .entry(p.to_string())
                            .or_insert_with(|| fleetd_seats::duty::project_lead(&lead_roots.global, p).ok().flatten())
                            .as_deref()
                    })
                    == Some(seat.as_str());
            if is_role_lead {
                lead_seats.push(seat.clone());
            }
        }
        Ok(lead_seats.into_iter().map(|seat| {
            let rewind = lead_roots.global.join("seats").join(&seat).join(".rewind.json");
            LeadSample { why_no_answer: lead_roots.seats.why_no_answer(&seat), rewind_path: rewind.is_file().then_some(rewind), seat }
        }).collect())
    });

    // Point 1: wire real non-proxied credential paths (metadata-only expiry check).
    // The homes are those of `door.hook_homes`, read anew each time: every place a Claude of this estate signs in, the
    // account pool's profiles among them. A list of its own named two old places and none of the accounts in use.
    let (cred_setting, cred_fleet_home) = (setting.clone(), fleet_home.to_path_buf());
    let login_cred_paths: Arc<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync> = Arc::new(move || {
        let patterns: Vec<String> = cred_setting
            .value(fleetd_seats::seathooks::HOOK_HOMES_KEY)
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        fleetd_seats::home::config_homes(&patterns, &cred_fleet_home)
            .into_iter()
            .filter_map(|home| {
                let cred = home.join(".credentials.json");
                // A profile's config home is `<account>/home`: its name is the account's.
                let named = if home.ends_with("home") { home.parent().unwrap_or(&home) } else { &home };
                let name = named.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                cred.is_file().then_some((name, cred))
            })
            .collect()
    });

    // Point 1: wire real Linux `/proc` hog-tool-child scanner (report-only; UNKNOWN on non-Linux).
    let hog_candidates: Arc<dyn Fn(f64) -> Result<Vec<fleetd_housekeeping::incidents::HogCandidate>, String> + Send + Sync> =
        Arc::new(|_now: f64| scan_hog_tool_children(Path::new("/proc")));

    // Point 1: wire real handover detector (`gate.sock` or `serve-phase.json` == `"stopping"`).
    let handover_state = roots.state_root.clone();
    let handing_over: fleetd_housekeeping::incidents::BoolFn = Arc::new(move || front_handing_over(&handover_state));

    let unit_uptime_s: fleetd_housekeeping::incidents::UnitUptimeFn = Arc::new(move |unit: &str, now: f64| {
        if unit.contains("fleetd") {
            Some((now - started).max(0.0))
        } else {
            None
        }
    });

    // Point 5: real framed v1 `hello` + `ping` handshake liveness check (never bare UnixStream::connect!).
    let sock_path = front_socket(&roots.state_root);
    let socket_hello: fleetd_housekeeping::incidents::BoolFn = Arc::new(move || {
        probe_front_socket_hello(&sock_path, Duration::from_secs(2))
    });

    // Point 5: lock-free discharge closure reads `SharedIncidentSnapshot`, NEVER `engine`'s main mutex!
    let snap_for_flip = Arc::clone(&snapshot);
    let bones_for_flip = Arc::clone(bones);
    let flip_setting = setting.clone();
    let flip_hold: fleetd_housekeeping::incidents::FlipHoldFn = Arc::new(move |key: &str, opened: f64, now: f64| {
        const FLIP_WINDOW_S: f64 = 600.0;
        let window_s = FLIP_WINDOW_S;
        if window_s <= 0.0 {
            return false;
        }
        let k_s = key.to_string();
        let snap = Arc::clone(&snap_for_flip);
        let green: fleetd_bones::flips::Green = Arc::new(move || snapshot_is_green(&snap, &k_s));
        let owner = flip_setting.text("incidents.lead_seat").unwrap_or_else(|| "incidents".into());
        let decision = flips.hold(&bones_for_flip, key, opened, now, window_s, &owner, green, Vec::new());
        const FLIP_UNREAD_MAX_S: f64 = 180.0;
        flip_hold_active(&decision, opened, now, FLIP_UNREAD_MAX_S)
    });

    let growth_global = global.clone();
    let task_growth: fleetd_housekeeping::incidents::TaskGrowthFn = Arc::new(move |now: f64| {
        let growth = fleetd_tasks::burn::per_project(&tasks, now, fleetd_housekeeping::incidents::TASKS_GROWING_WINDOW_S)?;
        growth
            .into_iter()
            .map(|(project, fig)| {
                let lead = fleetd_seats::standin::lead_now(&growth_global, &project, now).unwrap_or(None);
                Ok(ProjectGrowth { project, opened: fig.opened(), ended: fig.ended(), open: fig.open(), lead })
            })
            .collect()
    });

    let bones_for_beats = Arc::clone(bones);
    let job_beats: fleetd_housekeeping::incidents::VitalsReadingFn =
        Arc::new(move |now: f64| job_beats_reading(bones_for_beats.job_beats(now)));

    let seams = IncidentSeams {
        task_growth: Some(task_growth),
        job_beats: Some(job_beats),
        alert: Some(alert),
        chat_dir: Some(roots.chat_dir.clone()),
        front_state_root: Some(roots.state_root.clone()),
        hook_homes,
        sync_hook_homes: Some(sync_hook_homes),
        loopback_health_addr,
        tailnet_probe_addr,
        tailnet_rebind,
        restart_residents: Some(restart_residents),
        handing_over: Some(handing_over),
        landing,
        vitals_reading,
        quota_rooms: Some(quota_rooms),
        lead_samples: Some(lead_samples),
        login_cred_paths: Some(login_cred_paths),
        hog_candidates: Some(hog_candidates),
        unit_uptime_s: Some(unit_uptime_s),
        socket_hello: Some(socket_hello),
        flip_hold: Some(flip_hold),
        ..Default::default()
    };

    let engine = Arc::new(Mutex::new(IncidentEngine::new(global.clone(), state_dir, started, seams)));

    // Publish initial mounted snapshot immediately so `fleet incidents status` never answers "did not mount".
    let init_settings = fleetd_housekeeping::settings::Settings::load(&global);
    if init_settings.bool("incidents.enabled") {
        let eff = init_settings.bool("incidents.effects_enabled");
        if let Ok(mut g) = snapshot.lock() {
            *g = Some(IncidentSnapshot {
                mounted: true,
                enabled: true,
                effects_enabled: eff,
                mode: if eff { "active".into() } else { "report-only".into() },
                updated_at: started,
                pass_count: 0,
                ledger_error: None,
                rows: fleetd_housekeeping::incidents::ENTRIES
                    .iter()
                    .map(|spec| fleetd_housekeeping::incidents::IncidentRowSnapshot {
                        id: spec.id.to_string(),
                        status: Status::Unknown,
                        detail: "awaiting first scheduled probe".into(),
                        owner: spec.owner,
                        repair_tier: spec.repair_tier,
                        tries_in_window: 0,
                        paged: false,
                        held_reason: None,
                        last_probe_at: started,
                    })
                    .collect(),
            });
        }
    }

    let every_s = incidents_every_s(&global).max(1.0);
    let due_in = Some(fleetd_infra::time::safe_duration_secs(every_s));
    let doc = "the resident incident watch: probes 20 estate incidents with 7-rule bounded repair and owner/lead paging".into();
    let pass = IncidentsPass {
        engine: Arc::clone(&engine),
        snapshot,
        global,
    };
    bones
        .mount(
            "timer:pass:incidents",
            Mount { inputs: Vec::new(), due_in, at_start: false, doc, body: Box::new(pass) },
        )
        .map_err(|e| format!("duty 13 incidents: {e}"))?;

    let bones_for_resume = Arc::clone(bones);
    let resume: fleetd_bones::flips::Resume = Arc::new(move |key: &str| {
        let msg = engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume(key);
        let _ = bones_for_resume.ask("timer:pass:incidents");
        msg
    });
    Ok(resume)
}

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

/// Mount duty 9's journal pass over the front's chat duty, first due at `chat.boot_restore_first_s` when this boot owes the live bus its restore, else at `chat.log_flush_first_s`.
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
pub fn mount_beacon_pass(bones: &fleetd_bones::Bones, roots: &Roots, chat: Arc<fleetd_chat::ChatDuty>, setting: &Setting, reroute: Option<ReviewDoor>) -> Result<(), String> {
    let every = fleetd_chat::attendance::PASS_EVERY_S.max(60.0);
    // The dots pass (fleetd-seats seatdots.rs) asks this keeper for one seat at once, through the pass's own pane side.
    let (asked, how, keeper) = (roots.clone(), setting.clone(), Arc::clone(&chat));
    roots.seats.bind_keeper(Arc::new(move |seat: &str| {
        let side = BeaconPaneSeams { roots: &asked, setting: &how, chat: Some(&keeper) };
        keeper.beacon_rearm_one(seat, &side).unwrap_or_else(|| (true, "duty 9 serves no beacon census on this front".into()))
    }));
    bones
        .mount("timer:pass:beacon-pass", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(HELD_EVERY_S)),
            at_start: false,
            doc: "fleet beacons --post on the clock: each seat's reachability onto its roster row, its edge to #seats, its way back typed or its next turn started, and the DEAF wake".into(),
            body: Box::new(BeaconPass {
                roots: roots.clone(),
                setting: setting.clone(),
                chat,
                poster: bones.poster(),
                worker: PassWorker::new("beacon-pass"),
                next_pass: fleetd_bones::clock::now_utc().as_unix_f64() + every,
                whole: Arc::default(),
                reach_seams: None,
                reroute,
            }),
        })
        .map_err(|e| format!("duty 9 beacon-pass: {e}"))
}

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

/// Mount the meeting-stall watch over duty 9's chat store, wake plane and settings (the same reads the ask door's reach check makes, through the census's seat side).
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

/// Tells an author what the landing process answered after the author's own call had ended.
struct LandTold(Arc<fleetd_gates::land::LandDuty>);

impl Body for LandTold {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(Duration::from_secs(5));
        match self.0.tell_untaken() {
            Ok(0) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

pub fn mount_land_told(bones: &fleetd_bones::Bones, land: Arc<fleetd_gates::land::LandDuty>) -> Result<(), String> {
    bones
        .mount("timer:pass:land-told", Mount {
            inputs: Vec::new(),
            due_in: Some(Duration::ZERO),
            at_start: false,
            doc: "an answer of the landing process that nobody waits for any more goes to its author in the project's room: a no wakes, a landing is a plain row".into(),
            body: Box::new(LandTold(land)),
        })
        .map_err(|e| format!("duty 4 land-told: {e}"))
}

pub struct GoalRearmPass {
    roots: Roots,
    setting: Setting,
    watch: fleetd_seats::goalrearm::Watch,
    refresh: fleetd_seats::goalrefresh::Watch,
    tasks: Arc<fleetd_tasks::Tasks>,
}

struct GoalRearmSeams<'a> {
    roots: &'a Roots,
    setting: &'a Setting,
    census: fleetd_seats::census::Census,
    records: &'a [(String, serde_json::Map<String, Value>)],
    tasks: &'a fleetd_tasks::Tasks,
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

fn goal_binding(seat: &str, record: &Value, census: &fleetd_seats::census::Census) -> Result<fleetd_seats::goalrearm::Binding, String> {
    goal_binding_with(seat, record, census, fleetd_seats::facts::newest_transcript)
}

impl fleetd_seats::goalrearm::Seams for GoalRearmSeams<'_> {
    fn seats(&self) -> Vec<(String, Value)> {
        self.records.iter().map(|(seat, rec)| (seat.clone(), Value::Object(rec.clone()))).collect()
    }
    fn helpers(&self, _seat: &str, record: &Value) -> Option<usize> {
        record.as_object().and_then(|rec| self.roots.seats.helpers_running(rec))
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
        let recent = fleetd_seats::gather::HOOK_RECENT_DEFAULT_S;
        let record = if self.records.is_empty() {
            self.roots.seats.records().ok().and_then(|mut m| m.remove(seat)).unwrap_or_default()
        } else {
            self.records
                .binary_search_by(|(s, _)| s.as_str().cmp(seat))
                .ok()
                .map(|idx| self.records[idx].1.clone())
                .unwrap_or_default()
        };
        let working = fleetd_seats::working::WORKING_WRITE_DEFAULT_S;
        let (state, _) = fleetd_seats::gather::session_hook_turn(global, session, now, &record, recent, self.setting.num_or_shipped("seats.turn_stall_s"), working);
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

impl fleetd_seats::goalrefresh::Seams for GoalRearmSeams<'_> {
    fn seats(&self) -> Vec<(String, Map<String, Value>)> {
        self.records.iter().map(|(seat, rec)| (seat.clone(), rec.clone())).collect()
    }
    fn resting(&self, seat: &str, _record: &Map<String, Value>) -> bool {
        matches!(fleetd_seats::record::archive_read(&self.roots.global, seat), Ok(Some(rec)) if rec.get("ended").is_none_or(Value::is_null))
            || fleetd_seats::walldoor::Door::new(&self.roots.global).owes_credit_turn(seat)
    }
    fn verdicts(&self, seats: &[String]) -> std::collections::BTreeMap<String, Result<String, String>> {
        self.roots.seats.verdicts_now(seats)
    }
    fn project_paused(&self, project: &str) -> Result<bool, String> {
        fleetd_tasks::health::paused(&self.roots.global, project)
    }
    fn open_tasks(&self, names: &[String]) -> Result<std::collections::BTreeMap<String, usize>, String> {
        let seats: std::collections::BTreeSet<String> = names.iter().cloned().collect();
        fleetd_tasks::resident::lanefill::with_pass_scope(|| {
            self.tasks.open_work_of(&seats, fleetd_bones::clock::now_utc().as_unix_f64())
        })
    }
    fn type_line(&self, seat: &str, _record: &Map<String, Value>, line: &str) -> Result<(), String> {
        match fleetd_seats::duty::seat_type_as(&self.roots.seats, seat, fleetd_seats::goalrefresh::SENDER, line) {
            fleetd_seats::duty::TypeAs::Sent(_) => Ok(()),
            fleetd_seats::duty::TypeAs::Held(why) | fleetd_seats::duty::TypeAs::Refused(why) => Err(why),
            fleetd_seats::duty::TypeAs::Usage => Err("empty goal line".into()),
        }
    }
}

/// Cadence (seconds) between goal-rearm and goal-refresh sweeps on fleetd's clock.
const GOAL_REARM_EVERY_S: f64 = 60.0;
/// Hours after which an API-cleared /goal is no longer re-armed (the seat is parked).
const GOAL_REARM_MAX_AGE_H: f64 = 12.0;
/// Seconds a seat's hook record must read IDLE before re-arming a cleared /goal.
const GOAL_REARM_IDLE_S: f64 = 30.0;
/// Trailing transcript bytes read by the goal-rearm pass when a transcript changes.
const GOAL_REARM_TAIL_BYTES: usize = 65_536;

impl Body for GoalRearmPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_on(fleetd_infra::time::safe_duration_secs(GOAL_REARM_EVERY_S));
        let cfg = fleetd_seats::goalrearm::Config {
            max_age_h: GOAL_REARM_MAX_AGE_H,
            idle_s: GOAL_REARM_IDLE_S,
            tail_bytes: GOAL_REARM_TAIL_BYTES,
        };
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let map = match self.roots.seats.records() {
            Ok(map) => map,
            Err(why) => return Outcome::Failed(why),
        };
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
        let seams = GoalRearmSeams {
            roots: &self.roots,
            setting: &self.setting,
            census,
            records: &rows,
            tasks: self.tasks.as_ref(),
        };
        let rep = self.watch.run(&cfg, now, &seams);
        let refresh_cfg = fleetd_seats::goalrefresh::Config {
            traits: self
                .setting
                .value(fleetd_infra::role_traits::KEY)
                .as_array()
                .map(|rows| rows.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            prompt: self.setting.text("goals.refresh_prompt").unwrap_or_default(),
        };
        let rrep = self.refresh.run(&refresh_cfg, now, &seams);
        let mut failed = rep.failed;
        failed.extend(rrep.failed);
        if !rep.rearmed.is_empty() || !rrep.sent.is_empty() {
            Outcome::Changed
        } else if !failed.is_empty() {
            Outcome::Failed(failed.join("; "))
        } else {
            Outcome::Unchanged
        }
    }
}

/// Mount every duty 2 resident pass this file adapts on `bones`.
pub fn mount(bones: &fleetd_bones::Bones, roots: &Roots, setting: &Setting, tasks: Arc<fleetd_tasks::Tasks>) -> Result<(), String> {
    let global = roots.global.as_path();
    bones
        .mount("timer:pass:goal-rearm", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(GOAL_REARM_EVERY_S)),
            at_start: false,
            doc: "re-arms a harness /goal cleared by an API auth error once the seat is idle, and serves the goal prompt every goal_period to a program that keeps no loop of its own".into(),
            body: Box::new(GoalRearmPass {
                roots: roots.clone(),
                setting: setting.clone(),
                watch: fleetd_seats::goalrearm::Watch::new(global.join(".state")),
                refresh: fleetd_seats::goalrefresh::Watch::new(global.join(".state")),
                tasks,
            }),
        })
        .map_err(|e| format!("duty 2 goal-rearm: {e}"))?;
    bones
        .mount("timer:pass:seat-events", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(SEATEVENTS_PASS_EVERY_S)),
            at_start: false,
            doc: "one #seats row per seat incident, to the seat's project lead".into(),
            body: Box::new(SeatEventsPass { roots: roots.clone(), setting: setting.clone() }),
        })
        .map_err(|e| format!("duty 2 seat-events: {e}"))?;
    mount_proxyaddr(bones, roots, setting)?;
    let pf_setting_src = setting.clone();
    let pf_setting: fleetd_housekeeping::proxyfork::Setting =
        Arc::new(move |key: &str| pf_setting_src.value(key));
    let pf_chat = roots.chat_dir.clone();
    let pf_root = roots.state_root.clone();
    let pf_post: fleetd_housekeeping::proxyfork::Post = Arc::new(move |room, text, key| {
        fleetd_housekeeping::post_machine(
            &pf_chat,
            &pf_root,
            room,
            fleetd_housekeeping::proxyfork::SENDER,
            text,
            Some(key),
        )
        .map(|_| ())
    });
    fleetd_housekeeping::proxyfork::mount(bones, roots.global.clone(), pf_setting, pf_post)?;
    // The first cv read comes one period after the start, not at it: a release restarts the front every few minutes, and
    // a read at each start (about 1 s wall and 1.5 CPU-s) would be paid at every one. The job is mounted whatever
    // `bones.cv.every_s` says and reads it at each tick, so 0 and back take effect without a restart.
    let every = Some(fleetd_infra::settings_read::off_if_unread(setting.num("bones.cv.every_s")))
        .filter(|s| *s > 0.0)
        .unwrap_or(CV_PAUSED_LOOK_S);
    let sessions = Arc::new(Mutex::new(CvSessions::default()));
    bones
        .mount("timer:kernel:source:cv", Mount {
            inputs: Vec::new(),
            due_in: Some(fleetd_infra::time::safe_duration_secs(every)),
            at_start: false,
            doc: "cv's session list, every bones.cv.every_s".into(),
            body: Box::new(CvSource { sessions: Arc::clone(&sessions), setting: setting.clone() }),
        })
        .map_err(|e| format!("duty 2 cv: {e}"))?;
    bones
        .mount("timer:kernel:source:computer-use", Mount {
            inputs: Vec::new(),
            due_in: Some(COMPUTER_USE_LOOK),
            at_start: true,
            doc: "asks the program computer.use names what it can do".into(),
            body: Box::new(ComputerUseSource { global: global.to_path_buf(), setting: setting.clone() }),
        })
        .map_err(|e| format!("duty 2 computer-use: {e}"))?;
    bones
        .mount("timer:kernel:source:his-computers", Mount {
            inputs: Vec::new(),
            due_in: Some(HIS_COMPUTERS_LOOK),
            at_start: true,
            doc: "when the computers the owner writes from leave his network and return".into(),
            body: Box::new(HisComputersSource { global: global.to_path_buf() }),
        })
        .map_err(|e| format!("duty 2 his-computers: {e}"))?;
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

fn job_beats_reading(b: fleetd_bones::q::JobBeats) -> fleetd_housekeeping::incidents::ProbeReading {
    if !b.reds.is_empty() {
        fleetd_housekeeping::incidents::ProbeReading::red(b.reds.join("\n"))
    } else if let Some(err) = b.units_err {
        fleetd_housekeeping::incidents::ProbeReading::unknown(format!("incomplete job beat coverage: {err}"))
    } else if b.checked == 0 {
        fleetd_housekeeping::incidents::ProbeReading::unknown("no jobs checked")
    } else {
        fleetd_housekeeping::incidents::ProbeReading::green(format!("{} jobs beating, {} grey", b.checked, b.grey))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_seats::seatevents::{Config, Owner, SeatRead};

    #[test]
    fn an_absent_cv_nobody_asked_for_is_off_and_a_set_path_that_fails_is_a_fault() {
        let absent = |_: &str| Err(fleetd_seats::sessions::CV_CLAUSE.to_owned());
        for unset in ["", "cv"] {
            assert_eq!(cv_listing(300.0, unset, absent), Err(CV_ABSENT));
            assert_eq!(cv_listing(300.0, unset, |exe| Ok(vec![Value::from(exe)])), Ok(Ok(vec![Value::from("cv")])), "cv appeared: read");
        }
        assert!(matches!(cv_listing(300.0, "/opt/cv", absent), Ok(Err(why)) if why.starts_with("sessions.cv_exe /opt/cv: ")));
        let never = |_: &str| -> Result<Vec<Value>, String> { panic!("an off listing starts nothing") };
        assert_eq!(cv_listing(300.0, "none", never), Err(CV_NONE));
        assert_eq!(cv_listing(0.0, "cv", never), Err(CV_PAUSED));
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("residentpasses-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn pushes(global: &Path) -> Vec<Value> {
        std::fs::read_to_string(fleetd_actuators::notify_cli::ledger_path(global))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|r| r["source"] == fleetd_seats::seatevents::SENDER)
            .collect()
    }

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
    /// Through the front's own seams (duty 2's paging order, the settings fold, the signed machine row into the chat
    /// store): a dead seat whose project names no lead is exactly one Crashed row in #seats, to
    /// `seats.integrator_seat`; a second pass adds none; with no name left in the order the incident is owed and the
    /// clock reads it failed, never unchanged.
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
        assert!(rows[0].contains("[ACT] @lead-seat SEAT CRASHED: dead-1 is Crashed since 1970-01-01T00:16:40Z"), "{rows:?}");
        assert_eq!(pass(&setting, vec![dead("dead-1")], 1300.0), Outcome::Unchanged);
        assert_eq!(crashed_rows().len(), 1, "the same episode posts once");
        // The only name left in its order is the dead seat itself: owed, and the clock says so.
        let setting = settings("dead-2");
        let got = pass(&setting, vec![dead("dead-1"), dead("dead-2")], 1600.0);
        assert!(matches!(&got, Outcome::Failed(why) if why.contains("owed") && why.contains("dead-2@")), "{got:?}");
        assert_eq!(crashed_rows().len(), 1, "an owed incident is never addressed to the dead: {:?}", crashed_rows());
        // Whoever keeps the seats is told before fleet's lead.
        std::fs::create_dir_all(global.join("fleetd-front/seats")).unwrap();
        std::fs::write(global.join("fleetd-front/seats/seat-keeper.json"), serde_json::json!({"v": 2, "seat": "seat-keeper", "area": "rust/crates/fleetd-seats/ | seats"}).to_string()).unwrap();
        pass(&setting, vec![dead("dead-3")], 1900.0);
        assert!(crashed_rows()[1].contains("[ACT] @seat-keeper SEAT CRASHED: dead-3"), "{:?}", crashed_rows());
        let _ = std::fs::remove_dir_all(&global);
    }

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
        assert!(rows[0].contains("[ACT] @new-lead SEAT CRASHED: w "), "the live stand-in, never the rested lead: {rows:?}");
        assert_eq!(pass(1300.0), Outcome::Unchanged);
        assert_eq!(crashed_rows().len(), 1, "one row per episode");
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: reached-people: a resting fleet lead's stand-in must not outrank the seats keeper, nor duplicate it.
    #[test]
    fn seat_events_puts_keeper_before_rested_fleet_demonc_stand_in_and_dedups() {
        use fleetd_seats::seatevents::Seams as _;
        let global = scratch("seat-events-keeper-stand-in");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root);
        store.ensure_dirs().unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::write(
            state_root.join("seats/seat-keeper.json"),
            serde_json::json!({"v": 2, "seat": "seat-keeper", "area": "rust/crates/fleetd-seats/ | seats"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            chat_dir.join(".roster.json"),
            serde_json::json!({"standin-lead": {}, "seat-keeper": {}, "other-lead": {}}).to_string(),
        )
        .unwrap();
        let rest = fleetd_seats::lifecycle::rest_path(&global, "fleet-demonc");
        std::fs::create_dir_all(rest.parent().unwrap()).unwrap();
        std::fs::write(
            &rest,
            serde_json::json!({"v": 1, "seat": "fleet-demonc", "by": "owner", "because": "standin-lead covers", "at": 1_796_000_000.0}).to_string(),
        )
        .unwrap();
        let home = global.to_string_lossy().into_owned();
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"other": {"path": home}}}).to_string()).unwrap();
        std::fs::write(
            global.join("registry-authored.json"),
            serde_json::json!({"projects": {"other": {"path": home,
                "team": {"v": 1, "members": [{"seat": "other-lead", "family": "anthropic", "role": "lead"}]}}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "fleet-demonc", "alive.notifications": false}).to_string(),
        )
        .unwrap();
        let roots = Roots {
            global: global.clone(),
            state_root: state_root.clone(),
            chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone()))),
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let seams = SeatEventsSeams { roots: roots.clone(), setting, reads: Vec::new(), progress: Value::Null };

        // Fleet seat: keeper must precede fleet-demonc's live stand-in.
        let fleet_rec = serde_json::json!({"project": "noteam"}).as_object().cloned().unwrap();
        assert_eq!(seams.leads("dead-fleet", &fleet_rec), vec!["seat-keeper", "standin-lead"]);

        // Other project's seat: its own lead stays first, then seats keeper, then fleet-demonc's stand-in.
        let other_rec = serde_json::json!({"project": "other", "room": "other"}).as_object().cloned().unwrap();
        assert_eq!(seams.leads("dead-other", &other_rec), vec!["other-lead", "seat-keeper", "standin-lead"]);

        // When keeper is already in order (integrator is seat-keeper), do not duplicate it.
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.integrator_seat": "seat-keeper", "alive.notifications": false}).to_string(),
        )
        .unwrap();
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let seams = SeatEventsSeams { roots, setting, reads: Vec::new(), progress: Value::Null };
        assert_eq!(seams.leads("dead-fleet", &fleet_rec), vec!["seat-keeper"]);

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

    #[test]
    fn the_mounted_beacon_pass_pages_a_deaf_seats_lead_once_per_episode() {
        let global = scratch("beacon-pass");
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "beacons.pass_enabled": true, "beacons.deaf_wake_after_min": 10, "seats.integrator_seat": "lead-seat",
            // The refusal read below is the seat's, so the pane host is one every box has: the shipped one is a program of the box.
            "seats.pane_host": "headless",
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
        mount_beacon_pass(&bones, &roots, chat, &Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global))), None).unwrap();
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
        // The refused wake is not spent: it keeps the door's reason and is tried again each pass.
        assert_eq!((held["me"]["woke"].as_bool(), held["me"]["paged"].as_bool()), (Some(false), Some(true)), "{held}");
        assert!(held["me"]["wake"].as_str().is_some_and(|w| w.contains("unknown seat 'me'")), "{held}");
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
    fn beacon_pane_seams_type_into_a_live_agent_whatever_its_turn_reads_and_never_into_a_dead_one() {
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

        // A turn that runs, one that ended, one that ended on an error: a line goes in.
        for turn in [
            serde_json::json!({"turn-opened-at": now - 10.0, "call-at": now - 4.0}),
            serde_json::json!({"turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0}),
            serde_json::json!({"turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0, "turn-ended-error": "API Error: 529"}),
        ] {
            std::fs::write(counters.join("counters.json"), turn.to_string()).unwrap();
            assert_eq!(seams.no_agent("w1"), None, "{turn}");
        }

        // Its process gone: the pane is a bare shell, which would run the line.
        std::fs::remove_dir_all(&p).unwrap();
        assert!(seams.no_agent("w1").is_some(), "no line goes into a pane its agent left");

        let _ = std::fs::remove_dir_all(&global);
    }

    /// Both pane sides (the post door's and the beacon pass's) ask a guest seat's own machine and never its pane; a seat
    /// that is no guest keeps the pane typer's answer.
    #[cfg(unix)]
    #[test]
    fn a_guest_seats_line_starts_a_session_through_both_pane_sides() {
        use fleetd_chat::beaconpass::PaneSide;
        use fleetd_seats::duty::TypeAs;

        let global = scratch("guest-side");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        for seat in ["far", "near"] {
            std::fs::write(global.join(format!("seats/{seat}.json")), serde_json::json!({"seat": seat, "harness": "vendor-cli", "family": "claude"}).to_string()).unwrap();
        }
        write_settings(&global, "guest", &serde_json::json!({"seats.guest_sessions": ["far=2"], "seats.guest_wake_argv": ["/bin/echo", "up"]}));
        std::fs::create_dir_all(global.join("remote-seat/gates")).unwrap();
        std::fs::write(global.join("remote-seat/gates/far.json"), "{}").unwrap();
        let roots = Roots {
            global: global.clone(),
            state_root: global.clone(),
            chat_dir: global.join("chat"),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, None)),
            push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let started = TypeAs::Sent("started a session of far on its own machine (up far 2)".into());
        let pass = BeaconPaneSeams { roots: &roots, setting: &setting, chat: None };
        assert_eq!((pass.no_agent("far"), pass.type_line("far", "read")), (None, started.clone()));
        assert!(pass.no_agent("near").is_some(), "a seat with no program is typed nothing");
        assert!(matches!(pass.type_line("near", "read"), TypeAs::Refused(_)));
        let post = PostPaneSeams::new(roots.clone(), setting.clone());
        assert_eq!((post.no_agent("far"), post.type_line("far", "read")), (None, started));
        std::fs::create_dir_all(&roots.chat_dir).unwrap();
        std::fs::write(roots.chat_dir.join(".roster.json"), r#"{"far": {}}"#).unwrap();
        let tell = crate::lane_fill_tell(&global, &roots.chat_dir, &global);
        let store = fleetd_chat::store::ChatStore::new(&roots.chat_dir, &global);
        let paged = || std::fs::read_to_string(store.room_key_path(&fleetd_chat::store::dm_room("far"))).unwrap().contains("discharged:obligation:");
        tell("far", "@far [fleet] ready on n: task/1.", "k1").unwrap();
        assert!(!paged(), "a login guest is paged nothing");
        // A missing gate is ordinary, but an unreadable one must leave the ready line available for retry.
        let gate = global.join("remote-seat/gates/far.json");
        std::fs::remove_file(&gate).unwrap();
        tell("far", "@far [fleet] ready on n: task/3.", "k3").unwrap();
        assert!(!paged());
        std::fs::create_dir(&gate).unwrap();
        tell("far", "ordinary notice", "k4").unwrap();
        let room = store.room_key_path(&fleetd_chat::store::dm_room("far"));
        let before = std::fs::read(&room).unwrap();
        let retry = || {
            let result = tell("far", "@far [fleet] ready on n: task/2.", "k2");
            assert!(matches!(&result, Err(why) if why.contains("guest gate")), "broken gate consumed ready line: {result:?}");
            assert_eq!(std::fs::read(&room).unwrap(), before);
        };
        retry();
        std::fs::remove_dir(&gate).unwrap();
        for bad in ["{", "null", r#"{"run":false}"#, r#"{"run":{"pi":null}}"#] {
            std::fs::write(&gate, bad).unwrap();
            retry();
        }
        std::fs::write(global.join("remote-seat/gates/far.json"), r#"{"run": {"node": "n", "pi": {}}}"#).unwrap();
        tell("far", "@far [fleet] ready on n: task/2.", "k2").unwrap();
        assert!(paged());
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn the_review_reroute_reads_free_lanes_from_the_slots_memos() {
        use fleetd_chat::deafwake::Seams;
        let global = scratch("review-lanes");
        let (state_root, chat_dir) = (global.join("state"), global.join("chat"));
        for dir in [&state_root, &chat_dir, &global.join(".state")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        for (seat, free) in [("s1", 0), ("s2", 2)] {
            std::fs::write(global.join(format!(".state/stopguard-slots-{seat}.json")),
                serde_json::json!({"v": 1, "seat": seat, "at": now - 5.0, "free": free, "running": 0, "effective": free}).to_string()).unwrap();
        }
        let roots = Roots {
            global: global.clone(), state_root: state_root.clone(), chat_dir: chat_dir.clone(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir))), push: owner_push_door(&global),
        };
        let setting = Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&global)));
        let got = DeafWakeSeams { roots: &roots, setting: &setting, reroute: None }.seat_lanes().expect("the lane reading is bound");
        assert_eq!((got.get("s1"), got.get("s2"), got.get("s3")), (Some(&0), Some(&2), None));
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
        let mut chat = fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global);
        chat.store.room_window_min_drop_bytes = 0;
        let chat = Arc::new(chat);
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
        let mut chat = fleetd_chat::ChatDuty::new(&chat_dir, &state_root).with_settings_root(&global);
        chat.store.room_window_min_drop_bytes = 0;
        fleetd_chat::rotate_flush::log_flush(&chat.store, None, None).unwrap();
        assert_eq!(std::fs::read_to_string(&room).unwrap().lines().count(), 2);
        chat.store.room_size_cap_bytes = 4096;
        let chat = Arc::new(chat);
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount_chat_flush(&bones, &global, chat).unwrap();
        let id = "timer:pass:chat-flush";

        bones.ask(id).unwrap();
        let first = wait_job(&bones, id, 1);
        let after = std::fs::read_to_string(&room).unwrap();
        assert_eq!(after.lines().count(), 1, "window sweep must trim the aged row: {after}");
        assert!(after.contains("new1") && !after.contains("old1"), "{after}");
        assert_eq!(
            first.last.as_ref().map(|r| &r.outcome),
            Some(&Outcome::Changed),
            "trimming an already-flushed room must report Outcome::Changed"
        );

        bones.ask(id).unwrap();
        let second = wait_job(&bones, id, 2);
        assert_eq!(second.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged), "quiet follow-up pass is Unchanged");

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
                fleetd_housekeeping::proxyaddr::defaults(&[]),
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
        let quiet_bones = fleetd_bones::Bones::start(&quiet_root).unwrap();
        quiet_bones
            .mount(id, Mount {
                inputs: Vec::new(),
                due_in: None,
                at_start: false,
                doc: "test proxyaddr quiet".into(),
                body: Box::new(ProxyAddrPass::new(Some(quiet_watcher), None)),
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
        let acted_bones = fleetd_bones::Bones::start(&acted_root).unwrap();
        acted_bones
            .mount(id, Mount {
                inputs: Vec::new(),
                due_in: None,
                at_start: false,
                doc: "test proxyaddr acted".into(),
                body: Box::new(ProxyAddrPass::new(Some(acted_watcher), None)),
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
        let tasks = fleetd_tasks::Tasks::open(&global);
        let seams = GoalRearmSeams { roots: &roots, setting: &setting, census: Census::default(), records: &[], tasks: &tasks };

        // 1. binding reads record session + facts::newest_transcript, and fails closed on incomplete census.
        let rec = serde_json::json!({"config_home": home.to_string_lossy(), "session": sid});
        let bound = seams.binding("seat-a", &rec).unwrap();
        assert_eq!(bound.session, sid);
        assert_eq!(bound.transcript.as_deref(), Some(transcript.as_path()));
        let mut incomplete = Census::default();
        incomplete.sources.insert(Source::ProcListing, SourceState::Unreadable("denied".into()));
        let bad = GoalRearmSeams { roots: &roots, setting: &setting, census: incomplete, records: &[], tasks: &tasks };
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

        // danger: refusal: the door ends the rest before it types; the prepaid try still owns the turn.
        let path = global.join(".state").join(fleetd_seats::walldoor::RECORD);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let deferred = |seat| fleetd_seats::goalrefresh::Seams::resting(&seams, seat, rec.as_object().unwrap());
        let mut wall = serde_json::json!({"seat-a": {
            "reading": "its prepaid credit is used up until renewal", "until": now, "rest_at": now - 60.0,
            "resume_at": now, "resume_tries": 1, "resume_from": now, "resumed": null, "released": null
        }});
        std::fs::write(&path, wall.to_string()).unwrap();
        assert!(deferred("seat-a"), "goal-refresh must wait for the prepaid answer even without a standing rest");
        assert!(!deferred("seat-b"));
        for (field, value) in [
            ("resumed", serde_json::json!(now + 1.0)),
            ("released", serde_json::json!(now + 1.0)),
            ("hand", serde_json::json!("lead-a")),
            ("reading", serde_json::json!("hourly")),
        ] {
            let mut changed = wall.clone();
            changed["seat-a"][field] = value;
            std::fs::write(&path, changed.to_string()).unwrap();
            assert!(!deferred("seat-a"), "{field} must leave goal-refresh alone");
        }
        wall["seat-a"]["resume_tries"] = serde_json::json!(0);
        std::fs::write(&path, wall.to_string()).unwrap();
        assert!(deferred("seat-a"), "the due wake belongs to the door, too");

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
            serde_json::json!({}).to_string(),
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
                        refresh: fleetd_seats::goalrefresh::Watch::new(global.join(".state")),
                        tasks: Arc::new(fleetd_tasks::Tasks::open(&global)),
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

    /// Synchronizes deterministically via channels/condvars: `type_wake` holds blocked until the sibling clock fires
    /// >= 4 ticks strictly while `type_wake` is in flight, removing wallclock-gap flakiness under heavy CI load.
    #[test]
    fn a_slow_type_wake_in_beacon_pass_never_delays_sibling_bones_clock_ticks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Condvar};

        struct SlowWakeSeams {
            in_wake: Arc<AtomicBool>,
            entered_tx: Mutex<Option<mpsc::SyncSender<()>>>,
            release_rx: Mutex<Option<mpsc::Receiver<()>>>,
            typed: Arc<Mutex<Vec<(String, String)>>>,
        }
        impl fleetd_chat::deafwake::Seams for SlowWakeSeams {
            fn type_wake(&self, seat: &str, text: &str) -> fleetd_seats::duty::TypeAs {
                self.in_wake.store(true, Ordering::SeqCst);
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
                self.in_wake.store(false, Ordering::SeqCst);
                self.typed.lock().unwrap().push((seat.to_owned(), text.to_owned()));
                fleetd_seats::duty::TypeAs::Sent("typed".into())
            }
            fn lead(&self, _seat: &str) -> Option<String> { None }
            fn post(&self, _text: &str, _key: &str) -> Result<bool, String> { Ok(true) }
        }

        struct TickProbe {
            every: Duration,
            in_wake: Arc<AtomicBool>,
            state: Arc<(Mutex<(usize, usize)>, Condvar)>,
        }
        impl Body for TickProbe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let (lock, cvar) = &*self.state;
                let mut counts = lock.lock().unwrap();
                counts.0 += 1;
                if self.in_wake.load(Ordering::SeqCst) {
                    counts.1 += 1;
                }
                cvar.notify_all();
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

        let in_wake = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let typed = Arc::new(Mutex::new(Vec::new()));
        let slow_seams = Arc::new(SlowWakeSeams {
            in_wake: Arc::clone(&in_wake),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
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
                        worker: PassWorker::new("beacon-pass"),
                        next_pass: 0.0,
                        whole: Arc::default(),
                        reach_seams: Some(slow_seams),
                        reroute: None,
                    }),
                },
            )
            .unwrap();

        let tick_state = Arc::new((Mutex::new((0usize, 0usize)), Condvar::new()));
        bones
            .mount(
                "timer:pass:goal-rearm",
                Mount {
                    inputs: Vec::new(),
                    due_in: Some(Duration::from_millis(20)),
                    at_start: true,
                    doc: "sibling clock tick probe".into(),
                    body: Box::new(TickProbe {
                        every: Duration::from_millis(20),
                        in_wake: Arc::clone(&in_wake),
                        state: Arc::clone(&tick_state),
                    }),
                },
            )
            .unwrap();

        // Wait until sibling probe has started ticking.
        let (lock, cvar) = &*tick_state;
        {
            let guard = lock.lock().unwrap();
            let (guard, _) = cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |counts| counts.0 < 2)
                .unwrap();
            assert!(guard.0 >= 2, "probe never ticked");
        }

        // Trigger beacon-pass and wait until type_wake is actively blocked inside the call.
        bones.ask("timer:pass:beacon-pass").unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("slow type_wake was never called");

        // Require >= 4 sibling clock ticks STRICTLY WHILE type_wake is held blocked (proves concurrency with 0 wallclock sensitivity).
        let ticks_during_wake = {
            let guard = lock.lock().unwrap();
            let (guard, _) = cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |counts| counts.1 < 4)
                .unwrap();
            guard.1
        };

        // Release type_wake and wait on sibling tick notifications until it finishes and latches reach.json.
        let _ = release_tx.send(());
        let mut latched = false;
        let mut ticks_checked = 0usize;
        while ticks_checked < 500 {
            let latch_ok = std::fs::read(&latch_path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|v| v.get("aa1100000001:alice").is_some());
            if !typed.lock().unwrap().is_empty() && latch_ok {
                latched = true;
                break;
            }
            let guard = lock.lock().unwrap();
            let prev = guard.0;
            let (guard, wait_res) = cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |counts| counts.0 == prev)
                .unwrap();
            if wait_res.timed_out() {
                break;
            }
            ticks_checked += 1;
            drop(guard);
        }

        bones.stop();
        let _ = std::fs::remove_dir_all(&global);

        assert!(
            ticks_during_wake >= 4,
            "blocking type_wake starved sibling bones clock ticks: only {ticks_during_wake} ticks while type_wake was held blocked"
        );
        assert!(latched, "slow type_wake never completed and latched reach.json");
    }

    #[test]
    fn t14079_flip_unread_max_s_caps_unread_release_journal_hold() {
        let unread_max_s = 180.0;

        let unread = fleetd_bones::health_passes::flips::FlipHold::Unread {
            note: "release journal unread".into(),
        };
        let hold = fleetd_bones::health_passes::flips::FlipHold::Hold {
            until: 1600.0,
            oid: "back-up/web-chat-down@abc".into(),
            why: "inside flip window".into(),
            note: "inside flip window".into(),
        };
        let pass = fleetd_bones::health_passes::flips::FlipHold::Pass;

        assert!(flip_hold_active(&unread, 1000.0, 1179.0, unread_max_s), "Unread must hold before opened + flip_unread_max_s");
        assert!(!flip_hold_active(&unread, 1000.0, 1180.0, unread_max_s), "Unread must release at opened + flip_unread_max_s");
        assert!(flip_hold_active(&hold, 1000.0, 1500.0, unread_max_s), "Hold must stay held regardless of unread_max_s");
        assert!(!flip_hold_active(&pass, 1000.0, 1001.0, unread_max_s), "Pass must never hold");
    }

    #[test]
    fn job_beats_reading_turns_unknown_on_units_err_or_zero_checked() {
        use fleetd_bones::q::JobBeats;
        use fleetd_housekeeping::incidents::Status;

        let r_red = job_beats_reading(JobBeats {
            reds: vec!["RED a".into()],
            grey: 0,
            checked: 1,
            units_err: Some("systemctl down".into()),
        });
        assert_eq!(r_red.status, Status::Red);

        let r_err = job_beats_reading(JobBeats {
            reds: Vec::new(),
            grey: 1,
            checked: 3,
            units_err: Some("systemctl refused".into()),
        });
        assert_eq!(r_err.status, Status::Unknown);
        assert!(r_err.detail.contains("incomplete job beat coverage: systemctl refused"), "{}", r_err.detail);

        let r_zero = job_beats_reading(JobBeats {
            reds: Vec::new(),
            grey: 0,
            checked: 0,
            units_err: None,
        });
        assert_eq!(r_zero.status, Status::Unknown);
        assert!(r_zero.detail.contains("no jobs checked"), "{}", r_zero.detail);

        let r_ok = job_beats_reading(JobBeats {
            reds: Vec::new(),
            grey: 1,
            checked: 3,
            units_err: None,
        });
        assert_eq!(r_ok.status, Status::Green);
        assert_eq!(r_ok.detail, "3 jobs beating, 1 grey");
    }
}
