//! THE HANG REMEDY (`seats.hang_restart.enabled`, crate::hangrestart): a fired `hang` row is not paged. It is proved a second
//! time, the process is ended and the seat resumed, and the keeper of agents is told in one row, or told why not. One
//! that turns out to work is told of nobody; an end that gives up is proven again while the sensor fires.
//!
//! THE PAGE (`timer:kernel:sub:seat-health-page` after each pass, remedy `seat-health-page`): every fresh firing row opens
//! ONE obligation `seat-health/<seat>/<sensor>@<since micros>`, due at its own `since`, discharged when the sensor stops
//! firing, its episode changes or its reading goes stale. Its breach pages the eligible rescuer (`seats.rescuer` through
//! `bones.seathealth.rescuer_setting`), else the first eligible lead (`Bindings::leads`, unbound: `seats.integrator_seat`),
//! through `Bindings::tell`; unbound, the page is said undelivered.

use crate::health::{eval_screen_mark, pane_mark, pane_reading, fold_reading, ApiSettings, LedgerInput, MainBinding, PaneSettings, PaneWatch, Reading};
use crate::health_read::{live_fold, own_row, own_row_for_indices, recorded_failure, seat_api_reading, seat_api_reading_with_aside, seat_hold, ApiFold, HangSettings, HangWatch, HealthReadCache, WriteWatch, SCREEN_CHARS};
use crate::accountpage::{self, Pages};
use crate::hangrestart;
use crate::panetail::last_lines;
use crate::SeatsDuty;
use fleetd_bones::bnw::Tell;
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::seat_passes::{clock_day_hm, clock_hm, foldable_cause, seathealth_page_text, FiringSensor, IdleIndex, SeatHealthState, NONE_BROKEN, SENSORS};
use fleetd_bones::seat_passes::DIALOG_SENSOR;
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The ledger's registration this Tick is the body of (ledger/duty5.jsonl).
pub const TICK: &str = "timer:kernel:tick:seat-health";
/// The subscription that opens one page obligation per firing episode, and its remedy.
pub const SUB: &str = "timer:kernel:sub:seat-health-page";
pub const REMEDY: &str = "seat-health-page";
/// The projection `fleet q seat-health` reads.
pub const PROJECTION: &str = "seat-health";
pub const PREFIX: &str = "seat-health/";
/// The duty that owns these bodies.
const DUTY: u8 = 2;
/// A crash so many looks before a start still belongs to it: the look that saw it can be one behind.
const LOOKS_BEFORE_START: f64 = 2.0;
/// And never less than this, however often it looks.
const BEFORE_START_S: f64 = 15.0;
const DOC: &str = "each seat's four health sensors and the instant each firing episode began";

/// A seat's pane tail `(tail or None, why)`, given its register record.
/// `fresh` asks for the screen now; otherwise a pane that has not written since its tail was read answers that tail.
pub type PaneFn = Arc<dyn Fn(&str, &Map<String, Value>, bool) -> (Option<String>, Option<String>) + Send + Sync>;
/// The task fold's rows by id (the pane sensor's owed rows), or why it did not read.
pub type RowsFn = Arc<dyn Fn() -> Result<Arc<BTreeMap<String, Arc<Map<String, Value>>>>, String> + Send + Sync>;
/// The ids of those rows a live stand-down holds at an instant (duty 8's `standdown_hold`, which this crate sits below).
pub type StoodDownFn = Arc<dyn Fn(&BTreeMap<String, Arc<Map<String, Value>>>, f64) -> BTreeSet<String> + Send + Sync>;
pub type PostedFn = Arc<dyn Fn(&str, f64) -> Option<f64> + Send + Sync>;
pub type LeadsFn = Arc<dyn Fn(&str, &Map<String, Value>) -> Vec<(String, String)> + Send + Sync>;
pub type BlockedFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// One process census pass (the fold and hang sensors' own-window reads).
pub type CensusFn = Arc<dyn Fn() -> crate::census::Census + Send + Sync>;
/// Every seat the account switch left stuck on limit-dialog debt, `{seat: {kind, why, at, debt}}`, read from the state
/// the switch writes (fleetd-planner `autoswitch::dialog_debt`, bound by the front); `Err` is UNKNOWN.
pub type DialogDebtFn = Arc<dyn Fn() -> Result<BTreeMap<String, Value>, String> + Send + Sync>;
pub type WakeFn = Arc<dyn Fn(&str, &str, &str, f64) -> Result<Option<(String, String)>, String> + Send + Sync>;

/// The agents the pane host says wait on a person, by handle; None: it cannot say.
pub type WaitingFn = Arc<dyn Fn() -> Option<BTreeMap<String, crate::host::Waiting>> + Send + Sync>;

/// The owner's phone `(title, body)`, or why it did not go (fleetd-front binds duty 14's push).
pub type PhoneFn = Arc<dyn Fn(&str, &str) -> Result<String, String> + Send + Sync>;

/// Read-only proxywall clause (`proxy dead:` / `provider hold:`) over the shared `ApiState` fold for a firing `api`
/// reading (`fleetd_planner::proxywall::wall_clause_at`, bound by the front); `None` when disabled or no verdict holds.
pub type ApiWallFn = Arc<dyn Fn(&crate::health::ApiState, Option<&str>, &str, f64) -> Option<String> + Send + Sync>;

/// Orca's pane list, or None when it did not answer.
pub type PanesFn = Arc<dyn Fn() -> Option<Vec<crate::host::Pane>> + Send + Sync>;

/// The `folder` sensor's first sight of each misplaced pane, under the fleet global dir: kept across restarts of fleetd.
const MISPLACED: &str = ".state/pane-folders.json";

/// The wall clock seat-health reads, in epoch seconds: the Tick's and the page subscription's `now`, the projection's, the
/// pane tail's and the continue remedy's fresh read. Unbound, each reads the time it always did (the bones clock's
/// `ctx.now`, else the system time). A test binds one frozen clock, so a wall its fixture states (a turn that ended 1 s
/// ago, a continue eligible 2.5 s after it) is not raced by the node's load between the fixture's write and the remedy's
/// read (land gate job_5519f258baaa8dd75a31ee9f: a loaded node passed the wall before the first breach, so no retry came).
pub type WallFn = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Clone, Default)]
pub struct Bindings {
    pub pane: Option<PaneFn>,
    /// The `folder` sensor's pane list; unbound beside an unbound `pane`, the Orca host is asked.
    pub panes: Option<PanesFn>,
    /// Orca's answer to who waits; unbound beside an unbound `pane`, the Orca host is asked.
    pub waiting: Option<WaitingFn>,
    pub tasks: Option<RowsFn>,
    /// The rows of `tasks` no seat is owed work on now; unbound, a stand-down is not read.
    pub stood_down: Option<StoodDownFn>,
    pub posted: Option<PostedFn>,
    pub census: Option<CensusFn>,
    pub proc: Option<PathBuf>,
    pub tell: Option<Tell>,
    pub leads: Option<LeadsFn>,
    pub blocked: Option<BlockedFn>,
    /// The dialog-debt rows (`fleet q seat-health`'s "stuck on limit-dialog debt" section); unbound, none is read.
    pub dialog: Option<DialogDebtFn>,
    pub waker: Option<WakeFn>,
    /// The owner's phone; unbound, nothing is sent there.
    pub phone: Option<PhoneFn>,
    /// Shared `ApiFold` over `proxy-usage.jsonl` (shared with `fleetd_planner::proxywall::WallPass`); unbound, `mount` creates one.
    pub api_fold: Option<Arc<Mutex<ApiFold>>>,
    /// Proxywall `proxy dead` / `provider hold` clause for firing `api` readings on `fleet q seat-health`; unbound, none.
    pub api_wall: Option<ApiWallFn>,
    /// The wall clock every seat-health read takes its `now` from; unbound, the clock it always read ([`WallFn`]).
    pub wall: Option<WallFn>,
    /// The ordinary resume of a seat whose hung CLI was ended; unbound, duty 2's own.
    pub resume: Option<ResumeFn>,
    pub prompt_stall_s: Option<f64>,
    pub pane_min: Option<f64>,
    pub pane_every_s: Option<f64>,
    pub hang_confirm_s: Option<f64>,
    pub hang_proof_s: Option<f64>,
    pub hang_cpu_share: Option<f64>,
    /// A test's proof runs 2 s, not 60: the same 60 sleeps are 30 a second there.
    pub hang_min_sleeps_per_s: Option<f64>,
    pub hang_min_age_s: Option<f64>,
    pub hang_detect_enabled: Option<bool>,
    pub hang_restart_enabled: Option<bool>,
    pub errored_min: Option<f64>,
    pub transient_resume_after_s: Option<f64>,
}

/// `fleet seat resume <seat>` as the kernel: what it said, or why not.
pub type ResumeFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// The hang remedy's act (`seats.hang_restart.enabled`, 60 s proof, `seats.hang_again_s`, `seats.hang_person_s`, 600 s min age).
#[derive(Clone)]
struct HangRestart {
    enabled: bool,
    proof_s: f64,
    again_s: f64,
    person_s: f64,
    min_age_s: f64,
}

/// The thread that ends and resumes a proven hung seat: whose hang it took, and what it came to.
struct Act {
    since: i64,
    pid: i64,
    born: u64,
    left: Arc<Mutex<Left>>,
}

enum Left {
    Running,
    Over,
    /// Nothing was ended; the evidence it had kept by then, which the same process's same hang is not asked for again.
    Aborted(Option<PathBuf>),
}

/// A hung seat whose second proof runs: its episode, the last look, whether a proof held, whether it moved, and whether
/// a row has named it as hung beside another.
struct Proving {
    since: i64,
    seen: hangrestart::Still,
    proved_at: Option<f64>,
    first_proved_at: Option<f64>,
    working: bool,
    told: bool,
}

/// The settings this pass reads, as the file stands at each look and each page (`Settings::refresh`); each default is the
/// shipped catalog's (rust/crates/fleetd-store/src/settings/shipped_fleet.json).
#[derive(Clone)]
struct Settings {
    enabled: bool,
    look_s: f64,
    window_s: f64,
    checkpoint_every_s: f64,
    api: ApiSettings,
    pane: PaneSettings,
    /// `seats.vendor_cli_idle_marker`'s `<cli>=<regex>` words: each seat's pane is read against its own CLI's ([`Settings::pane_for`]).
    idle_words: Vec<String>,
    pane_tail_lines: usize,
    fold_window_s: f64,
    fold_bound_tokens: i64,
    freeze_dir: String,
    hang: HangSettings,
    hang_restart: HangRestart,
    /// Disk write rate (MB/s, write_bytes between two looks) at which a seat's write sensor
    /// fires (inlined at 10 MB/s).
    write_mbps_max: f64,
    /// `seats.pane_folder_alarm_days`: how long a living seat's pane stands in another project's folder before the
    /// folder sensor fires; 0 turns it off.
    folder_days: f64,
    /// `seats.turn_stall_s` and `seats.working_write_s`, the turn reader's own bars ([`Tick::seat_not_stuck`]).
    turn_stall_s: f64,
    working_write_s: f64,
    /// `TRANSCRIPT_TAIL_BYTES_DEFAULT`: how much of a transcript's end is read for a turn end ([`Tick::finished_a_turn`]).
    transcript_tail_bytes: u64,
    rescuer: Value,
    integrator: String,
    continue_remedy: bool,
    continues_per_hour: usize,
    continue_wait_max_s: f64,
    wall_door: bool,
    wall_door_min_s: f64,
    /// `MASS_CRASH_MIN` and `MASS_CRASH_WINDOW_S` ([`CrashWatch`]).
    mass_crash_min: usize,
    mass_crash_window_s: f64,
    orca_runtime_file: String,
}

/// Claude Code's account question as fleet's settings draw it: how many rows a page may end above, and its pages.
fn account_pages(duty: &SeatsDuty) -> (usize, Pages) {
    let hs = crate::duty::DutyHostSettings { global: duty.global(), state_root: duty.state_root() };
    let rows = crate::host::Settings::number(&hs, "autoswitch.dialog_last_rows").unwrap_or(6.0).max(1.0) as usize;
    (rows, Pages::from_settings(&hs).0)
}

/// Whether a seat runs Claude Code on a login of its own, the only seat its account question comes to: a proxied one has none.
pub(crate) fn own_login(record: &Map<String, Value>) -> bool {
    matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | "claude-native"))
}

/// Seconds of transcript fold history kept for seat-health fold checks.
const SEATHEALTH_FOLD_WINDOW_S: f64 = 1800.0;
/// Maximum automatic continue keystrokes typed into one seat per hour.
const SEATHEALTH_CONTINUES_PER_HOUR: usize = 2;

impl Settings {
    /// The pane sensor's settings for one seat: its CLI's `seats.vendor_cli_idle_marker` patterns (its record's `cli`, else
    /// its program row's CLI, as the turn reader resolves it; unknown: every word).
    fn pane_for(&self, record: &Map<String, Value>) -> PaneSettings {
        let cli = record.get("cli").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or_else(|| crate::recipe::program_row(record).map(|f| f.cli.unwrap_or(f.name)));
        let account = self.pane.account.clone().filter(|_| own_login(record));
        PaneSettings {
            idle: crate::cliprompt::markers_for(&self.idle_words, cli),
            account,
            agy_signin: crate::health::is_agy_record(record),
            vendor_cli: !crate::duty::claude_harness(record),
            ..self.pane.clone()
        }
    }

    fn read(bones: &Bones, duty: &SeatsDuty, bind: &Bindings) -> Settings {
        Settings::of(bones.settings(), duty, bind)
    }

    /// The settings now, but for the api fold's window and checkpoint cadence: the fold is built with them at the mount
    /// and holds no turn older than its window. `PANE_TAIL_LINES_DEFAULT` sizes the pane cache there too.
    fn refresh(&mut self, s: &fleetd_bones::settings::Settings, duty: &SeatsDuty, bind: &Bindings) {
        *self = Settings { window_s: self.window_s, checkpoint_every_s: self.checkpoint_every_s, ..Settings::of(s, duty, bind) };
    }

    fn look_s(s: &fleetd_bones::settings::Settings) -> f64 {
        s.raw("bones.seathealth.look_s").and_then(Value::as_f64).unwrap_or(60.0)
    }

    fn of(s: &fleetd_bones::settings::Settings, duty: &SeatsDuty, bind: &Bindings) -> Settings {
        const PANE_MIN: f64 = 10.0;
        const PANE_EVERY_S: f64 = 60.0;
        const PROMPT_STALL_S: f64 = 60.0;
        const HANG_CONFIRM_S: f64 = 60.0;
        const HANG_PROOF_S: f64 = 60.0;
        const HANG_CPU_SHARE: f64 = 0.9;
        const HANG_MIN_AGE_S: f64 = 600.0;
        const MASS_CRASH_WINDOW_S: f64 = 300.0;
        let (duty_global, duty_state_root) = (duty.global(), duty.state_root());
        let file_map = crate::duty::read_settings_cached(duty_global);
        let hs = crate::duty::FileSettings { map: &file_map, state_root: duty_state_root };
        let flag = |key: &str, default: bool| s.raw(key).and_then(Value::as_bool).unwrap_or(default);
        let text = |key: &str, default: &str| s.raw(key).and_then(Value::as_str).unwrap_or(default).to_owned();
        let rescuer_key = crate::fold::RESCUER;
        let account_rows = crate::host::Settings::number(&hs, "autoswitch.dialog_last_rows").unwrap_or(6.0).max(1.0) as usize;
        let account = (account_rows, Pages::from_settings(&hs).0);
        let mut api = ApiSettings::read(|key| s.raw(key).cloned());
        if let Some(v) = bind.errored_min {
            api.errored_min = v;
        }
        if let Some(v) = bind.transient_resume_after_s {
            api.transient_resume_after_s = v;
        }
        Settings {
            enabled: flag("bones.seathealth.enabled", true),
            look_s: Settings::look_s(s),
            window_s: crate::health_read::SEATHEALTH_API_WINDOW_S,
            checkpoint_every_s: 300.0,
            api,
            pane: PaneSettings {
                pane_every_s: bind.pane_every_s.unwrap_or(PANE_EVERY_S),
                pane_min_s: bind.pane_min.unwrap_or(PANE_MIN) * 60.0,
                // The one table the relaunch watcher answers from (crate::cliprompt): the sensor reads the same
                // questions, after the same boxed-dialog stripping. An answered row on a RUNNING vendor seat is typed
                // back once per dialog appearance through the one gated typer (seats.blocking_prompt_repeat_s bounds
                // the repeats); a named-only row still only reads blocked. The table
                // is a fleet catalog key, read as duty 2 reads its settings (the file, else the shipped default):
                // bones' own spec table does not carry it.
                prompts: crate::cliprompt::table(&hs),
                prompt_stall_s: bind.prompt_stall_s.unwrap_or(PROMPT_STALL_S),
                prompt_repeat_s: BLOCKING_PROMPT_REPEAT_S,
                // The turn reader's own word for "shows nothing new".
                page_still_s: crate::gather::FRAME_STALE_DEFAULT_S,
                // The status bars a CLI draws under its composer (fleetd_bones PaneChrome), read as the table above is: the
                // file, else the shipped default; a file that does not read keeps the shipped bars.
                chrome: crate::cliprompt::chrome(&hs),
                idle: Vec::new(),
                min_cols: crate::health::MIN_COLS_DEFAULT,
                account: Some(account),
                agy_signin: false,
                vendor_cli: false,
            },
            // The empty-prompt table the turn reader reads (crate::cliprompt), read as the chrome is: a pane at its CLI's
            // empty prompt is between turns before any row under it is weighed.
            idle_words: crate::host::Settings::words(&hs, crate::cliprompt::IDLE_KEY)
                .unwrap_or_default(),
            pane_tail_lines: crate::gather::PANE_TAIL_LINES_DEFAULT,
            fold_window_s: SEATHEALTH_FOLD_WINDOW_S,
            fold_bound_tokens: crate::fold::BOUND_DEFAULT,
            freeze_dir: crate::lifecycle::FREEZE_RECORD_DIR.to_owned(),
            hang: HangSettings {
                enabled: bind.hang_detect_enabled.unwrap_or_else(|| flag("seats.hang_detect.enabled", true)),
                cpu_share: bind.hang_cpu_share.unwrap_or(HANG_CPU_SHARE),
                min_sleeps_per_s: bind.hang_min_sleeps_per_s.unwrap_or(HANG_MIN_SLEEPS_PER_S),
                confirm_s: bind.hang_confirm_s.unwrap_or(HANG_CONFIRM_S),
            },
            hang_restart: HangRestart {
                enabled: bind.hang_restart_enabled.unwrap_or_else(|| flag("seats.hang_restart.enabled", true)),
                proof_s: bind.hang_proof_s.unwrap_or(HANG_PROOF_S),
                again_s: HANG_AGAIN_S,
                person_s: HANG_PERSON_S,
                min_age_s: bind.hang_min_age_s.unwrap_or(HANG_MIN_AGE_S),
            },
            write_mbps_max: crate::health_read::WRITE_MBPS_MAX_DEFAULT,
            folder_days: PANE_FOLDER_ALARM_DAYS,
            turn_stall_s: crate::host::Settings::number(&hs, crate::gather::keys::TURN_STALL_S).unwrap_or(0.0),
            working_write_s: crate::working::WORKING_WRITE_DEFAULT_S,
            transcript_tail_bytes: crate::gather::TRANSCRIPT_TAIL_BYTES_DEFAULT,
            rescuer: s.raw(rescuer_key).cloned().unwrap_or(Value::Null),
            integrator: text("seats.integrator_seat", "").trim().to_owned(),
            continue_remedy: true,
            continues_per_hour: SEATHEALTH_CONTINUES_PER_HOUR,
            continue_wait_max_s: 21_600.0,
            wall_door: flag(crate::walldoor::ENABLED_KEY, true),
            wall_door_min_s: crate::walldoor::WALL_DOOR_MIN_DEFAULT_S,
            mass_crash_min: MASS_CRASH_MIN,
            mass_crash_window_s: MASS_CRASH_WINDOW_S,
            orca_runtime_file: text(crate::versionlag::RUNTIME_KEY, "").trim().to_owned(),
        }
    }

    fn fresh_s(&self) -> f64 {
        self.look_s * 3.0
    }
}

/// `at` in epoch seconds, or the bound wall clock's reading when one is bound ([`Bindings::wall`]).
fn wall_at(wall: Option<&WallFn>, at: SystemTime) -> f64 {
    wall.map_or_else(|| epoch(at), |read| read())
}

fn epoch(at: SystemTime) -> f64 {
    at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Minimum seconds between re-typing an answered blocking prompt for the same dialog appearance.
const BLOCKING_PROMPT_REPEAT_S: f64 = 900.0;
/// Voluntary context switches per second below which a hot main thread is judged hung.
const HANG_MIN_SLEEPS_PER_S: f64 = 1.0;
/// Cooldown (seconds) before a seat restarted as hung may be automatically restarted again.
const HANG_AGAIN_S: f64 = 3600.0;
const HANG_PERSON_S: f64 = 120.0;
/// Days a living seat's pane may stand in another project's folder before raising an alarm.
const PANE_FOLDER_ALARM_DAYS: f64 = 1.0;
/// Minimum seats reading Crashed within the crash window to raise a single mass-crash row.
const MASS_CRASH_MIN: usize = 3;

fn event(seat: &str, sensor: &str, firing: bool, reading: Option<&str>, why: Option<&str>, since: Option<f64>, fresh_s: f64) -> Map<String, Value> {
    let Value::Object(m) = json!({"seat": seat, "sensor": sensor, "firing": firing, "reading": reading, "why": why,
        "since": since, "fresh_s": fresh_s}) else { unreachable!("a json object") };
    m
}

/// The pane sensor's words for a seat Orca says waits at a page the screen reader does not know.
const UNKNOWN_TO_READER: &str = "Orca says its agent waits at a question, on a page fleet's screen reader does not know";

/// The seat's Orca terminal handle, when its pane is in this machine's Orca.
pub(crate) fn orca_handle(record: &Map<String, Value>) -> Option<&str> {
    let orca = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca") == "orca";
    record.get("handle").and_then(Value::as_str).filter(|h| orca && !h.is_empty())
}

/// Maximum concurrent pane-tail subprocesses during one pass prefetch (bounds host fan-out).
const MAX_PANE_WORKERS: usize = 8;

type PaneTailResult = (Option<String>, Option<String>);
type PrefetchedPanes = BTreeMap<(String, String), PaneTailResult>;
type HostListResult = (String, Result<Vec<crate::host::Pane>, String>);
type FetchedTail = (String, String, Option<f64>, Result<String, String>);
type PassSeat = (String, Arc<Map<String, Value>>, Option<String>, bool);

pub(crate) fn remote_node_map(record: &Map<String, Value>) -> Option<&str> {
    let node = record.get("node")?.as_str()?;
    if node.is_empty() || node == "hub" || node == "local" {
        None
    } else {
        Some(node)
    }
}

#[derive(Debug, Clone)]
struct KeptTail {
    stamp: f64,
    lines: usize,
    text: String,
}


/// Instance-owned pane-list and pane-tail cache for `Tick` when no custom `Bindings::pane` is bound.
/// Lists distinct stale hosts in parallel and fetches only changed live pane tails concurrently (never
/// holding a shared mutex across blocking `orca`/`ssh` subprocess calls), cutting the single-threaded
/// bones clock wall stall from O(N) sequential subprocesses to bounded parallel batches.
struct HealthPaneCache {
    duty: Arc<SeatsDuty>,
    state_root: PathBuf,
    lines: usize,
    /// Per host: `(pass_now, panes)`.
    listed: BTreeMap<String, (f64, Vec<crate::host::Pane>)>,
    /// Per `(host, handle)`: last read tail + output cursor. Pruned whenever the host's list refreshes.
    kept: BTreeMap<(String, String), KeptTail>,
}

impl HealthPaneCache {
    fn new(duty: Arc<SeatsDuty>, lines: usize) -> Self {
        let state_root = duty
            .register()
            .records_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| duty.global().to_path_buf());
        Self { duty, state_root, lines, listed: BTreeMap::new(), kept: BTreeMap::new() }
    }

    fn settings(&self) -> crate::duty::DutyHostSettings<'_> {
        crate::duty::DutyHostSettings { global: self.duty.global(), state_root: &self.state_root }
    }

    /// Prefetch all needed `(host, handle, is_held)` pane looks for this pass:
    /// 1) list all stale distinct hosts in parallel (using `now` so a list never expires mid-pass),
    /// 2) answer absent/dead/unchanged panes from memory in O(1),
    /// 3) fetch only changed live pane tails concurrently with bounded parallelism.
    fn prefetch(
        &mut self,
        needed: &[(String, String, bool)],
        now: f64,
    ) -> PrefetchedPanes {
        let mut out: PrefetchedPanes = BTreeMap::new();
        if needed.is_empty() {
            return out;
        }
        let max_age_s = self.duty.pane_list_max_age_s();
        // Deduplicate requests by (host, handle), remembering whether any unheld seat needs it.
        let mut by_key: BTreeMap<(String, String), bool> = BTreeMap::new();
        let mut hosts_needed: BTreeSet<String> = BTreeSet::new();
        for (host, handle, is_held) in needed {
            hosts_needed.insert(host.clone());
            let entry = by_key.entry((host.clone(), handle.clone())).or_insert(false);
            if !*is_held {
                *entry = true;
            }
        }

        // Phase 1: refresh stale host lists concurrently.
        let mut host_errs: BTreeMap<String, String> = BTreeMap::new();
        let mut to_list: Vec<String> = Vec::new();
        let hs = self.settings();
        for host_name in &hosts_needed {
            let fresh = self
                .listed
                .get(host_name)
                .is_some_and(|(at, _)| now - at < max_age_s && now >= *at);
            if fresh {
                continue;
            }
            // Unknown hosts (e.g. "held") fail fast in memory with zero subprocesses.
            match crate::host::host_of(&hs, host_name) {
                Ok(_) => to_list.push(host_name.clone()),
                Err(e) => {
                    host_errs.insert(host_name.clone(), e.to_string());
                }
            }
        }

        let mut list_errs: BTreeMap<String, String> = BTreeMap::new();
        if !to_list.is_empty() {
            let global = self.duty.global();
            let state_root = self.state_root.as_path();
            let list_results: Vec<HostListResult> = if to_list.len() == 1 {
                let h = &to_list[0];
                let settings = crate::duty::DutyHostSettings { global, state_root };
                let res = crate::host::host_of(&settings, h)
                    .and_then(|host| host.list(None))
                    .map_err(|e| e.to_string());
                vec![(h.clone(), res)]
            } else {
                std::thread::scope(|s| {
                    let handles: Vec<_> = to_list
                        .iter()
                        .map(|h| {
                            let h_name = h.as_str();
                            s.spawn(move || {
                                fleetd_infra::dutyio::fold("healthtick-list", || {
                                    let settings = crate::duty::DutyHostSettings { global, state_root };
                                    let res = crate::host::host_of(&settings, h_name)
                                        .and_then(|host| host.list(None))
                                        .map_err(|e| e.to_string());
                                    (h_name.to_owned(), res)
                                })
                            })
                        })
                        .collect();
                    handles.into_iter().map(|j| j.join().expect("pane list worker")).collect()
                })
            };
            for (h, res) in list_results {
                match res {
                    Ok(panes) => {
                        let live_handles: BTreeSet<&str> = panes.iter().map(|p| p.handle.as_str()).collect();
                        self.kept.retain(|(kh, handle), _| kh != &h || live_handles.contains(handle.as_str()));
                        self.listed.insert(h, (now, panes));
                    }
                    Err(e) => {
                        list_errs.insert(h, e);
                    }
                }
            }
        }

        // Phase 2: resolve from fresh lists + kept tails, collecting only changed live panes to fetch.
        struct FetchTarget {
            host: String,
            handle: String,
            stamp: Option<f64>,
            use_held: bool,
        }
        let mut to_fetch: Vec<FetchTarget> = Vec::new();
        let lines = self.lines;
        for ((host_name, handle), any_unheld) in by_key {
            if let Some(err) = host_errs.get(&host_name) {
                out.insert((host_name, handle), (None, Some(err.clone())));
                continue;
            }
            if let Some(list_err) = list_errs.get(&host_name) {
                if any_unheld {
                    // Unheld owed seat: preserve PaneTails' fail-closed fallback to direct tail read.
                    to_fetch.push(FetchTarget { host: host_name, handle, stamp: None, use_held: false });
                } else {
                    // Held seat on an unreachable host: avoid N redundant fallback SSH calls per tick.
                    out.insert((host_name, handle), (None, Some(list_err.clone())));
                }
                continue;
            }
            if let Some((_, panes)) = self.listed.get(&host_name) {
                match panes.iter().find(|p| p.handle == handle) {
                    Some(p) if !p.alive => {
                        out.insert(
                            (host_name.clone(), handle.clone()),
                            (None, Some(format!("its pane {handle} is not live on {host_name}"))),
                        );
                    }
                    None => {
                        out.insert(
                            (host_name.clone(), handle.clone()),
                            (None, Some(format!("its pane {handle} is not open on {host_name}"))),
                        );
                    }
                    Some(p) => {
                        // The host's own stamp is the cursor, never an age re-based on a second clock read (panetail.rs).
                        let stamp = p.last_output_at;
                        let key = (host_name.clone(), handle.clone());
                        if let Some(st) = stamp {
                            if let Some(k) = self.kept.get(&key).filter(|k| {
                                k.stamp == st && k.lines >= lines
                            }) {
                                out.insert(key, (Some(last_lines(&k.text, lines)), None));
                                continue;
                            }
                        }
                        to_fetch.push(FetchTarget {
                            host: host_name,
                            handle,
                            stamp,
                            use_held: stamp.is_none(),
                        });
                    }
                }
            }
        }

        // Phase 3: fetch changed live pane tails concurrently (bounded worker pool, zero persistent threads).
        if !to_fetch.is_empty() {
            let global = self.duty.global();
            let state_root = self.state_root.as_path();
            let fetched: Vec<FetchedTail> = if to_fetch.len() == 1 {
                let t = &to_fetch[0];
                let settings = crate::duty::DutyHostSettings { global, state_root };
                let res = crate::host::host_of(&settings, &t.host)
                    .and_then(|host| if t.use_held { host.tail_held(&t.handle, lines) } else { host.tail(&t.handle, lines) })
                    .map_err(|e| e.to_string());
                vec![(t.host.clone(), t.handle.clone(), t.stamp, res)]
            } else {
                let next = AtomicUsize::new(0);
                let workers = to_fetch.len().min(MAX_PANE_WORKERS);
                let results = Mutex::new(Vec::with_capacity(to_fetch.len()));
                let targets = &to_fetch;
                std::thread::scope(|s| {
                    for _ in 0..workers {
                        let next_ref = &next;
                        let results_ref = &results;
                        s.spawn(move || {
                            fleetd_infra::dutyio::fold("healthtick-tail", || {
                                let settings = crate::duty::DutyHostSettings { global, state_root };
                                let mut local_hosts: BTreeMap<String, Result<Box<dyn crate::host::PaneHost>, String>> = BTreeMap::new();
                                let mut local_out = Vec::new();
                                loop {
                                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                                    if idx >= targets.len() {
                                        break;
                                    }
                                    let t = &targets[idx];
                                    let host_res = local_hosts
                                        .entry(t.host.clone())
                                        .or_insert_with(|| crate::host::host_of(&settings, &t.host).map_err(|e| e.to_string()));
                                    let res = match host_res {
                                        Ok(host) => (if t.use_held { host.tail_held(&t.handle, lines) } else { host.tail(&t.handle, lines) })
                                            .map_err(|e| e.to_string()),
                                        Err(e) => Err(e.clone()),
                                    };
                                    local_out.push((t.host.clone(), t.handle.clone(), t.stamp, res));
                                }
                                results_ref.lock().unwrap_or_else(|e| e.into_inner()).extend(local_out);
                            });
                        });
                    }
                });
                results.into_inner().unwrap_or_else(|e| e.into_inner())
            };

            for (host, handle, stamp, res) in fetched {
                let key = (host, handle);
                match res {
                    Ok(text) => {
                        if let Some(st) = stamp {
                            self.kept.insert(key.clone(), KeptTail { stamp: st, lines, text: text.clone() });
                        } else {
                            self.kept.remove(&key);
                        }
                        out.insert(key, (Some(text), None));
                    }
                    Err(e) => {
                        out.insert(key, (None, Some(e)));
                    }
                }
            }
        }

        out
    }

    /// Direct on-demand read (confirming `fresh == true` re-read, or hang-episode screen capture).
    fn read_one(&mut self, record: &Map<String, Value>, now: f64, fresh: bool) -> (Option<String>, Option<String>) {
        let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
            return (None, Some("no pane binds this seat".to_owned()));
        };
        let host_name = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca");
        if !fresh {
            let mut got = self.prefetch(&[(host_name.to_owned(), handle.to_owned(), false)], now);
            return got
                .remove(&(host_name.to_owned(), handle.to_owned()))
                .unwrap_or((None, Some("the pane did not read".to_owned())));
        }
        let hs = self.settings();
        let host = match crate::host::host_of(&hs, host_name) {
            Ok(h) => h,
            Err(e) => return (None, Some(e.to_string())),
        };
        match host.tail(handle, self.lines) {
            Ok(text) => {
                let key = (host_name.to_owned(), handle.to_owned());
                if let Some((_, panes)) = self.listed.get(host_name) {
                    if let Some(stamp) = panes.iter().find(|p| p.handle == handle).and_then(|p| p.last_output_at) {
                        self.kept.insert(key, KeptTail { stamp, lines: self.lines, text: text.clone() });
                    } else {
                        self.kept.remove(&key);
                    }
                }
                (Some(text), None)
            }
            Err(e) => (None, Some(e.to_string())),
        }
    }
}

type TaskRowsArc = Arc<BTreeMap<String, Arc<Map<String, Value>>>>;
type TaskRowsWeak = std::sync::Weak<BTreeMap<String, Arc<Map<String, Value>>>>;

/// The owed index of one pass: the bound fold's open/in_progress rows (filtered once per source `Arc` identity,
/// tracked via `Weak` so the tick never retains a strong reference to the full task map),
/// those a live stand-down holds at `now` counted as owed to nobody.
fn owed_index_cached(
    bind: &Bindings,
    open_cache: &mut Option<(TaskRowsWeak, TaskRowsArc)>,
    now: f64,
) -> Result<IdleIndex, String> {
    let rows = bind.tasks.as_ref().ok_or("no task fold is bound here")?()?;
    let open_only = match open_cache {
        Some((prev_weak, cached_open))
            if prev_weak.upgrade().is_some_and(|prev| Arc::ptr_eq(&prev, &rows)) =>
        {
            Arc::clone(cached_open)
        }
        _ => {
            let filtered: BTreeMap<String, Arc<Map<String, Value>>> = rows
                .iter()
                .filter(|(_, r)| matches!(r.get("status").and_then(Value::as_str), Some("open" | "in_progress")))
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            let filtered_arc = Arc::new(filtered);
            *open_cache = Some((Arc::downgrade(&rows), Arc::clone(&filtered_arc)));
            filtered_arc
        }
    };
    let held = bind.stood_down.as_ref().map(|f| f(&open_only, now)).unwrap_or_default();
    Ok(IdleIndex::build_maps(&open_only, false, |id| held.contains(id)))
}

/// What one pass reads once and shares across seats: the task fold's owed index, the process census,
/// and the prefetched pane tails for this pass.
#[derive(Default)]
struct Pass {
    owed: Option<Result<IdleIndex, String>>,
    census: Option<crate::census::Census>,
    /// Pre-indexed `seat -> indices into census.rows`, built once when `census` is populated.
    census_by_seat: BTreeMap<String, Vec<usize>>,
    prefetched_panes: PrefetchedPanes,
    vendored: Option<BTreeSet<String>>,
    state_root: Option<PathBuf>,
    /// The seats this pass read Crashed and why (the boot pass's own verdict, `SeatsDuty::boot_eval`), for [`CrashWatch`], and
    /// those whose verdict did not read.
    crashed: BTreeMap<String, String>,
    unread: BTreeSet<String>,
    asked: PaneQuestions,
    /// Who Orca says waits, by handle; populated lazily at most once per pass only if a live Orca seat has an unknown screen.
    waiting: Option<BTreeMap<String, crate::host::Waiting>>,
    /// Orca's panes, listed once a pass when the folder sensor first asks; `Some(None)`: the list did not answer.
    orca_panes: Option<Option<Vec<crate::host::Pane>>>,
    /// Pass-scoped folder resolution cache (settings, registry, per-project folder, canonicalized paths).
    folder_cache: crate::duty::FolderPassCache,
    /// Wall clock captured once at pass start for stat-cache settle checks.
    now_wall: f64,
}

#[cfg(unix)]
type OrcaStamp = fleetd_infra::filecache::FileStamp;
#[cfg(not(unix))]
type OrcaStamp = (u64, Option<SystemTime>);

fn orca_started(file: &str, seen: &mut Option<OrcaStamp>) -> bool {
    if file.is_empty() { return false; }
    let Ok(meta) = std::fs::metadata(file) else { return false };
    #[cfg(unix)]
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    #[cfg(not(unix))]
    let stamp = (meta.len(), meta.modified().ok());
    let Some(last) = seen.as_ref() else { *seen = Some(stamp); return false };
    if *last != stamp { *seen = Some(stamp); return true; }
    false
}

#[derive(Debug)]
struct CrashEpisode {
    since: f64,
    rose_at: f64,
    seats: BTreeSet<String>,
    still: usize,
}

pub const ORCA_START_EVENT: &str = "seat.orca_start";

#[derive(Debug, Default)]
pub struct CrashWatch {
    onset: BTreeMap<String, Option<f64>>,
    /// Each seat of `onset` and the verdict's own why, for [`Self::named`].
    whys: BTreeMap<String, String>,
    seeded: bool,
    /// The row up: when its first seat crashed, when the episode rose, its seats, and how many of them still read Crashed.
    episode: Option<CrashEpisode>,
    /// Seats already start-raised for a given Orca start timestamp, so each seat raises at most once per Orca start.
    orca_raised: Option<(u64, BTreeSet<String>)>,
}

impl CrashWatch {
    /// Fold one pass's Crashed set; -> `(since, seats)` on the pass the row rises, else None.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        crashed: &BTreeSet<String>,
        unread: &BTreeSet<String>,
        complete: bool,
        now: f64,
        min: usize,
        window_s: f64,
        orca_start: Option<(f64, f64)>,
    ) -> Option<(f64, BTreeSet<String>)> {
        if !complete { return None; }
        let seeded = self.seeded;
        self.onset.retain(|seat, _| crashed.contains(seat) || unread.contains(seat));
        for seat in crashed {
            self.onset.entry(seat.clone()).or_insert(seeded.then_some(now));
        }
        self.seeded = true;
        let pick_orca = |recent: &BTreeMap<String, f64>, orca_raised: &mut Option<(u64, BTreeSet<String>)>, after_end: Option<f64>| -> BTreeMap<String, f64> {
            let Some((t, before_s)) = orca_start else { return BTreeMap::new() };
            if after_end.is_some_and(|ep_end| t <= ep_end) {
                return BTreeMap::new();
            }
            let key = t.to_bits();
            if orca_raised.as_ref().is_some_and(|(k, _)| *k != key) {
                *orca_raised = None;
            }
            let already = orca_raised.as_ref().map(|(_, s)| s);
            recent
                .iter()
                .filter(|(s, a)| **a >= t - before_s && **a <= t + window_s && already.is_none_or(|seen| !seen.contains(*s)))
                .map(|(s, a)| (s.clone(), *a))
                .collect()
        };
        if let Some(ep) = &mut self.episode {
            let ep_end = ep.rose_at + window_s;
            if min > 0 && now <= ep_end {
                // A SECOND WAVE (neon HOLD 13-12 #4): a seat first read Crashed inside the episode's window while the row is
                // up (the seat waker's settle, its first wave still dead) joins the row and is raised to the waker as its own
                // wave, one seat or many; it raised nothing until the first wave came back, so the waker never heard it.
                let joined: BTreeMap<String, f64> = self.onset.iter()
                    .filter(|(s, _)| crashed.contains(*s) && !ep.seats.contains(*s))
                    .filter_map(|(s, at)| at.filter(|a| *a <= ep_end && now - a <= window_s).map(|a| (s.clone(), a)))
                    .collect();
                ep.seats.extend(joined.keys().cloned());
                ep.still = ep.seats.iter().filter(|s| crashed.contains(*s)).count();
                if !joined.is_empty() {
                    let since = joined.values().copied().fold(f64::INFINITY, f64::min);
                    return Some((since, joined.into_keys().collect()));
                }
                if ep.still > 0 { return None; }
                self.episode = None;
            } else {
                ep.still = ep.seats.iter().filter(|s| crashed.contains(*s)).count();
                if ep.still == 0 {
                    self.episode = None;
                } else {
                    // Past the episode's window while earlier seats remain Crashed: a single new crash must not join the old
                    // episode and bypass `seats.mass_crash_min`, while `min` fresh crashes (or a fresh Orca-start crash)
                    // after the window open a new episode without re-counting stale seats.
                    if min == 0 { return None; }
                    let recent: BTreeMap<String, f64> = self.onset.iter()
                        .filter(|(s, _)| crashed.contains(*s))
                        .filter_map(|(s, at)| at.filter(|a| *a > ep_end && now - a <= window_s).map(|a| (s.clone(), a)))
                        .collect();
                    let chosen = if recent.len() >= min {
                        recent
                    } else {
                        let picked = pick_orca(&recent, &mut self.orca_raised, Some(ep_end));
                        if !picked.is_empty() {
                            let key = orca_start.unwrap().0.to_bits();
                            self.orca_raised.get_or_insert_with(|| (key, BTreeSet::new())).1.extend(picked.keys().cloned());
                        }
                        picked
                    };
                    if chosen.is_empty() { return None; }
                    let since = chosen.values().copied().fold(f64::INFINITY, f64::min);
                    let seats: BTreeSet<String> = chosen.into_keys().collect();
                    self.episode = Some(CrashEpisode { since, rose_at: now, still: seats.len(), seats: seats.clone() });
                    return Some((since, seats));
                }
            }
        }
        if min == 0 { return None; }
        let recent: BTreeMap<String, f64> = self.onset.iter()
            .filter(|(s, _)| crashed.contains(*s))
            .filter_map(|(s, at)| at.filter(|a| now - a <= window_s).map(|a| (s.clone(), a)))
            .collect();
        let chosen = if recent.len() >= min {
            recent
        } else {
            let picked = pick_orca(&recent, &mut self.orca_raised, None);
            if !picked.is_empty() {
                let key = orca_start.unwrap().0.to_bits();
                self.orca_raised.get_or_insert_with(|| (key, BTreeSet::new())).1.extend(picked.keys().cloned());
            }
            picked
        };
        if chosen.is_empty() { return None; }
        let since = chosen.values().copied().fold(f64::INFINITY, f64::min);
        let seats: BTreeSet<String> = chosen.into_keys().collect();
        self.episode = Some(CrashEpisode { since, rose_at: now, still: seats.len(), seats: seats.clone() });
        Some((since, seats))
    }

    /// Keep why each seat reads Crashed; a seat this pass could not judge keeps what it had, as its onset does.
    fn explain(&mut self, crashed: &BTreeMap<String, String>) {
        self.whys.retain(|seat, _| self.onset.contains_key(seat));
        self.whys.extend(crashed.iter().filter(|(seat, _)| self.onset.contains_key(*seat)).map(|(seat, why)| (seat.clone(), why.clone())));
    }

    /// EACH CRASHED SEAT BY NAME: the seats the mass-crash row does not already name, one line each, shaped as a firing
    /// sensor's.
    pub fn named(&self) -> Vec<String> {
        let rows: Vec<String> = self.onset.iter().filter(|(seat, _)| self.episode.as_ref().is_none_or(|ep| !ep.seats.contains(*seat))).map(|(seat, at)| {
            let since = at.map_or_else(|| "before this resident's first look".to_owned(), clock_day_hm);
            format!("  {seat:<20} {:<10} since {since}: reads Crashed on `fleet seat state {seat}`: {}", "crashed", self.whys.get(seat).map_or("", String::as_str))
        }).collect();
        if rows.is_empty() {
            return rows;
        }
        std::iter::once(format!("seat-health: {} seat(s) read Crashed (no live process of a seat that is expected to be up)", rows.len())).chain(rows).collect()
    }

    /// The row `fleet q seat-health` leads with while a mass crash is up.
    pub fn lines(&self) -> Vec<String> {
        let Some(ep) = &self.episode else { return Vec::new() };
        vec![
            format!("seat-health: MASS CRASH: {} seat(s) read Crashed together from {} ({} still Crashed; seats.mass_crash_min; the seat waker's pass: fleet q seat-wake)", ep.seats.len(), clock_hm(ep.since), ep.still),
            format!("  {}", ep.seats.iter().map(String::as_str).collect::<Vec<_>>().join(", ")),
        ]
    }
}

/// What seat-health holds of every seat, for another watch to ask instead of judging the seat a second time
/// ([`SeatsDuty::why_no_answer`]).
pub(crate) struct Held {
    state: Arc<Mutex<SeatHealthState>>,
    crash: Arc<Mutex<CrashWatch>>,
    asked: Arc<Mutex<Option<Looked>>>,
    fold: Option<Arc<Mutex<ApiFold>>>,
    wall: Option<WallFn>,
    /// The questions he chose an option of from the console, by [`PaneQuestion::id`], and when: one is answered once.
    chosen: Mutex<BTreeMap<String, f64>>,
    /// Held through one choice, so a second waits and then finds the first.
    choosing: Mutex<()>,
}

/// One question an agent's CLI waits on in its own pane, for the person (the console's On You page).
#[derive(Clone, Debug, PartialEq)]
pub struct PaneQuestion {
    pub seat: String,
    /// The question in the page's own words; empty when they have left the screen.
    pub words: String,
    pub since: f64,
    /// The options he may choose from the console; empty when it is answered in its window alone.
    pub choices: Vec<crate::cliprompt::Choice>,
}

impl PaneQuestion {
    /// This one appearance of the question, its words and options whole: what a page showed him is what he answers.
    pub fn id(&self) -> String {
        fleetd_infra::crypto::sha256_hex(format!("{self:?}").as_bytes())[..24].to_owned()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaneQuestions {
    pub waiting: Vec<PaneQuestion>,
    /// The agents whose pane did not read, so a question may stand there.
    pub unread: Vec<String>,
}

/// One pass's [`PaneQuestions`], when it was read and for how long it is current.
struct Looked {
    at: f64,
    fresh_s: f64,
    read: PaneQuestions,
}

impl Held {
    /// The questions the last look read. Err: no look is current, so whether one waits is unknown.
    pub(crate) fn pane_questions(&self) -> Result<PaneQuestions, String> {
        let now = wall_at(self.wall.as_ref(), SystemTime::now());
        match &*hold(&self.asked) {
            None => Err("no look at the agents' windows has ended yet".to_owned()),
            Some(l) if now - l.at >= l.fresh_s => Err(format!("the last look at the agents' windows was at {}", clock_hm(l.at))),
            Some(l) => {
                let mut read = l.read.clone();
                let chosen = hold(&self.chosen);
                // One he has answered leaves now; when a later look still reads it, its window is where to see why.
                read.waiting.retain_mut(|q| match chosen.get(&q.id()) {
                    None => true,
                    Some(at) => { q.choices.clear(); l.at > *at }
                });
                Ok(read)
            }
        }
    }

    pub(crate) fn choosing(&self) -> std::sync::MutexGuard<'_, ()> { hold(&self.choosing) }
    pub(crate) fn chosen(&self, id: &str) -> bool { hold(&self.chosen).contains_key(id) }
    /// Enter is about to go into the question `id`: nothing more is typed for it, whatever becomes of the key.
    pub(crate) fn note_chosen(&self, id: &str) {
        let now = wall_at(self.wall.as_ref(), SystemTime::now());
        let mut chosen = hold(&self.chosen);
        chosen.retain(|_, at| now - *at < 86_400.0);
        chosen.insert(id.to_owned(), now);
    }

    #[cfg(test)]
    pub(crate) fn asking(question: PaneQuestion) -> Held {
        let looked = Looked { at: wall_at(None, SystemTime::now()), fresh_s: 3600.0, read: PaneQuestions { waiting: vec![question], unread: Vec::new() } };
        Held { state: Arc::default(), crash: Arc::default(), asked: Arc::new(Mutex::new(Some(looked))), fold: None, wall: None, chosen: Mutex::default(), choosing: Mutex::default() }
    }

    pub(crate) fn api_fold(&self) -> Option<Arc<Mutex<ApiFold>>> {
        self.fold.clone()
    }

    /// Why `seat` does not answer: it crashed, or a sensor of it fires. Empty: it is well, or held on purpose. None: unread.
    pub(crate) fn why_no_answer(&self, seat: &str) -> Option<Vec<String>> {
        let mut why = hold(&self.state).broken(seat, wall_at(self.wall.as_ref(), SystemTime::now()))?;
        let crash = hold(&self.crash);
        why.extend(crash.onset.contains_key(seat).then(|| format!("crashed: {}", crash.whys.get(seat).map_or("", String::as_str))));
        Some(why)
    }
}

/// Cache key for per-CLI `PaneSettings` variants within a `settings_gen`: `(cli, own_login, is_agy, vendor_cli)`.
type PaneKey = (Option<String>, bool, bool, bool);

/// A held seat's last live-CLI look; screen evaluation itself is memoized in `PaneWatch::screen_cache`.
struct RestedLook {
    at: f64,
    live: Option<bool>,
}


/// The Tick: every registered seat's sensors, as `seat.health` events folded into the projection's state.
struct Tick {
    duty: Arc<SeatsDuty>,
    fold: Arc<Mutex<ApiFold>>,
    state: Arc<Mutex<SeatHealthState>>,
    settings: Settings,
    /// Monotonic generation bumped only when `bones` or file settings change; gates `pane_settings_cache` and `PaneWatch::screen_cache`.
    settings_gen: u64,
    last_live_settings: Option<Arc<fleetd_bones::settings::Settings>>,
    last_file_settings: Option<Arc<Map<String, Value>>>,
    /// `rest::owner_names` resolved once per `settings_gen`, never once per rested seat.
    owner_names: Vec<String>,
    /// Per-`(cli, own_login, is_agy)` `PaneSettings` and its signature for `settings_gen`, avoiding 280 clones/pass.
    pane_settings_cache: BTreeMap<PaneKey, (u64, PaneSettings)>,
    /// Open/in_progress subset of `Bindings::tasks` keyed by source `Weak` identity so `owed_index` skips closed rows without retaining the full map.
    open_rows_cache: Option<(TaskRowsWeak, TaskRowsArc)>,
    bind: Bindings,
    pane: PaneWatch,
    hang: HangWatch,
    write: WriteWatch,
    /// {seat: the first look that read it in two windows}.
    doubled: BTreeMap<String, f64>,
    /// {seat: the first look that read its pane in another project's folder} ([`MISPLACED`]); None until read.
    misplaced: Option<BTreeMap<String, f64>>,
    rested_look: BTreeMap<String, RestedLook>,
    /// Stat-keyed bounded cache of per-seat records, rest/archive/counters/fold files.
    read_cache: HealthReadCache,
    /// Parallel pass-scoped pane cache when no custom `Bindings::pane` was injected.
    pane_cache: Option<HealthPaneCache>,
    crash: Arc<Mutex<CrashWatch>>,
    orca_since: Option<OrcaStamp>,
    /// Wall clock of the most recent observed Orca start, retained for `mass_crash_window_s` so a seat that exits
    /// slightly before, during, or after `orca_runtime_file` updates is still raised.
    orca_started_at: Option<f64>,
    /// What the last pass read for the person, whole ([`Held::pane_questions`]).
    asked: Arc<Mutex<Option<Looked>>>,
}

#[allow(clippy::too_many_arguments)]
fn read_seat_api(
    duty: &SeatsDuty,
    fold: &Arc<Mutex<ApiFold>>,
    settings: &Settings,
    bind: &Bindings,
    seat: &str,
    record: &Map<String, Value>,
    now: f64,
    refresh_fold: bool,
    cached: Option<(&mut HealthReadCache, bool)>,
) -> (crate::health::ApiReading, Option<Value>) {
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
    let main = session.map_or(MainBinding::Unnamed, |s| MainBinding::Named(s.to_owned()));
    let (ended, archive_absent) = match cached {
        Some((cache, archive_absent)) => (
            session.and_then(|s| cache.recorded_failure_cached(duty.global(), s, now)),
            archive_absent,
        ),
        None => (session.and_then(|s| recorded_failure(duty.global(), s, now)), false),
    };
    let provider_from_record = record.get("provider").and_then(Value::as_str).map(str::to_owned);
    let mut guard = hold(fold);
    if refresh_fold {
        guard.read(now);
    }
    let floor = now - settings.window_s;
    let has_failure = guard
        .state()
        .seats
        .get(seat)
        .is_some_and(|rows| rows.iter().any(|r| r.at >= floor && r.failed));
    let posted = has_failure
        .then(|| bind.posted.as_ref().and_then(|f| f(seat, floor)))
        .flatten();
    let input = LedgerInput {
        state: guard.state(),
        why: guard.why.clone(),
        main,
        settings: &settings.api,
        provider_from_record,
        posted_epoch: posted,
    };
    let r = if archive_absent {
        seat_api_reading_with_aside(seat, now, input, ended.as_ref(), None, None, None, None)
    } else {
        seat_api_reading(duty.global(), seat, now, input, ended.as_ref(), None, None, None)
    };
    (r, ended)
}

impl Tick {
    fn pane_key(record: &Map<String, Value>) -> PaneKey {
        let cli = record
            .get("cli")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| crate::recipe::program_row(record).map(|f| f.cli.unwrap_or(f.name)))
            .map(str::to_owned);
        (cli, own_login(record), crate::health::is_agy_record(record), !crate::duty::claude_harness(record))
    }

    fn refresh_settings_if_changed(&mut self, live: Arc<fleetd_bones::settings::Settings>) {
        let file = crate::duty::read_settings_cached(self.duty.global()).ok();
        let live_same = self.last_live_settings.as_ref().is_some_and(|prev| Arc::ptr_eq(prev, &live));
        let file_same = match (&self.last_file_settings, &file) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => self.last_live_settings.is_some(),
            _ => false,
        };
        if live_same && file_same {
            return;
        }
        self.settings.refresh(&live, &self.duty, &self.bind);
        self.settings_gen = self.settings_gen.wrapping_add(1).max(1);
        self.last_live_settings = Some(live);
        self.last_file_settings = file;
        self.owner_names = crate::wake::rest::owner_names(self.duty.global());
        self.pane_settings_cache.clear();
    }

    fn look_pane(
        pane_cache: &mut Option<HealthPaneCache>,
        bind_pane: Option<&PaneFn>,
        pass_panes: &PrefetchedPanes,
        seat: &str,
        record: &Map<String, Value>,
        now: f64,
        fresh: bool,
    ) -> PaneTailResult {
        if let Some(cache) = pane_cache.as_mut() {
            let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
                return (None, Some("no pane binds this seat".to_owned()));
            };
            let host = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca");
            if !fresh {
                if let Some(hit) = pass_panes.get(&(host.to_owned(), handle.to_owned())) {
                    return hit.clone();
                }
            }
            return cache.read_one(record, now, fresh);
        }
        bind_pane.map_or((None, Some("no pane host is bound here".to_owned())), |f| f(seat, record, fresh))
    }

    fn api(&mut self, seat: &str, record: &Map<String, Value>, now: f64, archive_absent: bool) -> Option<Map<String, Value>> {
        let (mut r, _) = read_seat_api(
            &self.duty,
            &self.fold,
            &self.settings,
            &self.bind,
            seat,
            record,
            now,
            false,
            Some((&mut self.read_cache, archive_absent)),
        );
        let firing = match r.reading {
            Reading::Unknown(_) => return None,
            Reading::Unwell(_) => true,
            Reading::Healthy => false,
        };
        if firing {
            if let Some(wall) = self.bind.api_wall.as_ref() {
                let clause = {
                    let guard = hold(&self.fold);
                    wall(guard.state(), guard.why.as_deref(), seat, now)
                };
                if let Some(clause) = clause.filter(|s| !s.is_empty()) {
                    r.text = format!("{}; {}", r.text, clause);
                }
            }
        }
        let mut m = event(seat, "api", firing, Some(&r.text), None, r.since, self.settings.fresh_s());
        for (k, v) in [("cause", json!(r.cause)), ("last_ok", json!(r.last_ok)), ("last_ok_size", json!(r.last_ok_size)),
            ("source_session", json!(r.source_session)), ("held", json!(r.held)), ("count", json!(r.count)),
            ("trying_last", json!(r.trying_last)), ("gates", json!(r.gates)), ("remedy", json!(r.remedy)), ("remedies", json!(r.remedies)), ("wait_until", json!(r.wait_until))] {
            m.insert(k.into(), v);
        }
        let watched = crate::gather::Watched::read(&self.duty.global().join(".state").join("proxywatch.json"));
        m.insert("route_watched".into(), json!(watched.seats.get(seat).is_some_and(|routes| !routes.is_empty())));
        let hook_call_at = record
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|s| crate::gather::hook_times(self.duty.global(), s, now))
            .and_then(|times| times.0);
        m.insert("hook_call_at".into(), json!(hook_call_at));
        Some(m)
    }

    fn pane(&mut self, seat: &str, record: &Map<String, Value>, now: f64, pass: &mut Pass) -> Option<Map<String, Value>> {
        let key = Self::pane_key(record);
        if !self.pane_settings_cache.contains_key(&key) {
            let sig = ((self.settings_gen & 0xffff_ffff) << 32) | (self.pane_settings_cache.len() as u64 + 1);
            let ps = self.settings.pane_for(record);
            self.pane_settings_cache.insert(key.clone(), (sig, ps));
        }
        let (pane_sig, pane_settings) = self.pane_settings_cache.get(&key).expect("just inserted");
        let pane_sig = *pane_sig;
        let bind = &self.bind;
        let bind_pane = bind.pane.as_ref();
        let fresh_s = self.settings.fresh_s();
        let pane_cache = &mut self.pane_cache;
        let pane_watch = &mut self.pane;
        let open_rows_cache = &mut self.open_rows_cache;
        let prefetched = &pass.prefetched_panes;
        let pass_owed = &mut pass.owed;
        // The first look may answer the tail read before when the pane has not written since; the ladder's second look in
        // one reading is its confirming re-read before a page, which reads the screen now.
        let mut looks = 0;
        let mut look = || {
            looks += 1;
            Self::look_pane(pane_cache, bind_pane, prefetched, seat, record, now, looks > 1)
        };
        let mut owed = || {
            let index = pass_owed.get_or_insert_with(|| owed_index_cached(bind, open_rows_cache, now));
            match index {
                Ok(idx) => (Some(idx.owes(seat)), None),
                Err(why) => (None, Some(why.clone())),
            }
        };
        let duty = Arc::clone(&self.duty);
        let mut answer = |seat: &str, prompt: &crate::cliprompt::Prompt| crate::duty::seat_prompt_answer(&duty, seat, prompt);
        // The seat's own turn sensor, read only for a pane that holds still with nothing known on it: a hook record whose
        // call or turn start is newer than its turn end and inside HOOK_RECENT_DEFAULT_S (300 s, BUSY), or a turn end with its work
        // still in flight (WORKING), is a turn running whatever the pane draws.
        let mut live = || {
            let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
            match duty.session_turn(session, now, record) {
                (Some("BUSY"), why) => Some(why),
                (Some(word), why) if word == crate::working::WORKING => Some(why),
                _ => None,
            }
        };
        pane_watch.screen_sig = Some(pane_sig);
        let r = pane_reading(pane_watch, seat, now, pane_settings, &mut look, &mut owed, Some(&mut answer), Some(&mut live));
        pane_watch.screen_sig = None;
        if r.looked_s == 0.0 && pane_watch.account.get(seat) == Some(&false) { accountpage::forget_told(self.duty.global(), seat); }
        if let Some(line) = &r.say {
            send(self.bind.tell.as_ref(), Some(seat.to_owned()), &format!("bones/seat-health/permission/{seat}/{}", now as i64), line);
        }
        let firing = r.firing?;
        if firing {
            if let Some(said) = self.finished_a_turn(seat, record, now) {
                // The stretch is over: a pane that still shows this past that turn end begins a new one.
                self.pane.stuck.remove(seat);
                self.pane.look.remove(seat);
                return Some(event(seat, "pane", false, Some(&said), None, None, fresh_s));
            }
            if let Some(said) = self.seat_not_stuck(seat, record, now, pass) {
                return Some(event(seat, "pane", false, Some(&said), None, None, fresh_s));
            }
        }
        Some(event(seat, "pane", firing, r.reading.as_deref(), r.why.as_deref(), r.since, fresh_s))
    }

    fn finished_a_turn(&self, seat: &str, record: &Map<String, Value>, now: f64) -> Option<String> {
        let since = self.pane.stuck.get(seat)?.since;
        let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
        let ended = crate::working::turn_completed_after(self.duty.global(), record, session, since, now, self.settings.transcript_tail_bytes)?;
        Some(format!("it ended a turn at {}, after this look at its screen began, so the screen does not hold it", clock_hm(ended)))
    }

    /// A DRAWN LINE ALONE NEVER MAKES A SEAT BROKEN. Before a still screen with no known row pages, the seat's own
    /// state is asked, the one `fleet seat state` prints (`SeatsDuty::verdict_with`): why the seat is not stuck, or
    /// None and the page stands. Working counts only with a sign off the screen (`working::pane_in_flight`: a live tool
    /// process, a fresh model call), since that reader also calls a frozen spinner Working for `seats.turn_stall_s`;
    /// and only until the screen has stood that long, so a hung tool is called too (0 or unread: it never counts).
    /// Listening counts only when the seat's hooks dated the turn's end, since a quiet pane alone reads "between turns"
    /// for a CLI that hangs, and when no page of the CLI lies over the prompt (its hint row names esc, or it is the
    /// exit dialog's "exit:"): a woken seat could not take a row there. An error screen and a CLI's question are seen
    /// on the pane and are not asked about.
    fn seat_not_stuck(&mut self, seat: &str, record: &Map<String, Value>, now: f64, pass: &mut Pass) -> Option<String> {
        let (tail, since) = self.pane.stuck.get(seat).map(|s| (s.tail.clone(), s.since))?;
        let (kind, _) = pane_mark(&tail, &self.settings.pane_for(record))?;
        if kind != "frozen" && kind != "busy" && kind != crate::health::UNDRAWN { return None; }
        let proc = self.bind.proc.clone().unwrap_or_else(|| self.duty.proc_root().to_path_buf());
        let census = Self::walk_pass_census(&self.duty, self.bind.census.as_ref(), pass);
        let (verdict, facts) = self.duty.verdict_lazy_with(seat, census, &proc).ok()?;
        let detail = |key: &str| facts.details.get(key).cloned().unwrap_or_default();
        if verdict.state == crate::state::WORKING {
            if now - since >= self.settings.turn_stall_s { return None; }
            let own = census.by_seat.get(seat).and_then(|pids| pids.first()).map(|pid| i64::from(*pid));
            return crate::working::pane_in_flight(self.duty.global(), &proc, record, own, None, now, self.settings.working_write_s)
                .map(|sign| format!("its screen is drawn over, its turn is running ({sign})"));
        }
        let over_prompt = tail.lines().rev().filter(|l| !l.trim().is_empty()).take(3)
            .any(|l| l.trim_start().to_lowercase().starts_with("exit:") || l.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| w == "esc"));
        if verdict.state != crate::state::LISTENING || over_prompt { return None; }
        let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
        match self.duty.session_turn(session, now, record) {
            (Some("IDLE"), ended) => Some(format!("its screen is drawn over, it rests between turns ({ended}) and a row wakes it ({})", detail("listener"))),
            _ => None,
        }
    }

    fn walk_pass_census<'p>(duty: &SeatsDuty, bind_census: Option<&CensusFn>, pass: &'p mut Pass) -> &'p crate::census::Census {
        if pass.census.is_none() {
            let census = if let Some(f) = bind_census {
                f()
            } else if duty.proc_root() == Path::new("/proc") {
                if let (Some(vendored), Some(state_root)) = (pass.vendored.as_ref(), pass.state_root.as_ref()) {
                    let options = crate::census::WalkOptions {
                        vendored: vendored.clone(),
                        state_dir: Some(state_root.clone()),
                        global_dir: Some(duty.global().to_path_buf()),
                        ..Default::default()
                    };
                    duty.walk_census_cached_with_options(&options)
                } else {
                    duty.walk_census_cached()
                }
            } else {
                duty.walk_census_cached()
            };
            pass.census_by_seat.clear();
            for (idx, row) in census.rows.iter().enumerate() {
                if let Some(seat) = row.seat.as_deref() {
                    pass.census_by_seat.entry(seat.to_owned()).or_default().push(idx);
                }
            }
            pass.census = Some(census);
        }
        pass.census.as_ref().expect("populated above")
    }

    /// Resolve a seat's own CLI `(pid, starttime)` once from the pass-indexed census.
    fn seat_own_cli(
        duty: &SeatsDuty,
        bind_census: Option<&CensusFn>,
        seat: &str,
        record: &Map<String, Value>,
        pass: &mut Pass,
    ) -> Result<(i64, u64), String> {
        let _ = Self::walk_pass_census(duty, bind_census, pass);
        let census = pass.census.as_ref().expect("populated above");
        let indices = pass.census_by_seat.get(seat).map(Vec::as_slice).unwrap_or(&[]);
        own_row_for_indices(record, census, indices)
            .map(|r| (i64::from(r.pid), r.starttime))
            .ok_or_else(|| "no live CLI window of it in the process census".to_owned())
    }

    fn fold(&mut self, seat: &str, record: &Map<String, Value>, now: f64, pass: &mut Pass) -> Option<Map<String, Value>> {
        let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
        let got = session.map_or(Ok(None), |s| self.read_cache.fold_receipt_cached(self.duty.global(), seat, s));
        let doc = got.as_ref().ok().and_then(|r| r.as_ref().map(|(_, d)| d.clone()));
        let live = match &got {
            Ok(Some((r, d))) if now - r.at <= self.settings.fold_window_s => {
                let c = Self::walk_pass_census(&self.duty, self.bind.census.as_ref(), pass);
                live_fold(record, d, c, seat)
            }
            _ => false,
        };
        let r = fold_reading(seat, now, got.map(|r| r.map(|(r, _)| r)), live, hold(&self.fold).state(), self.settings.fold_window_s, self.settings.fold_bound_tokens);
        let firing = r.firing?;
        let mut m = event(seat, "fold", firing, Some(&r.reading), r.why.as_deref(), r.since, self.settings.fresh_s());
        m.insert("cause".into(), json!(r.cause));
        m.insert("receipt".into(), doc.unwrap_or(Value::Null));
        Some(m)
    }

    /// The write sensor (crate::health_read::WriteWatch): the seat CLI's disk write rate between two looks, over its own
    /// CLI window in the census, firing at [`crate::health_read::WRITE_MBPS_MAX_DEFAULT`] (10 MB/s).
    fn write(&mut self, seat: &str, record: &Map<String, Value>, now: f64, own_cli: Option<&Result<(i64, u64), String>>, pass: &mut Pass) -> Option<Map<String, Value>> {
        let cli = if self.settings.write_mbps_max.is_nan() || self.settings.write_mbps_max <= 0.0 {
            Some(Err("write_mbps_max is 0: the write sensor is off".to_owned()))
        } else if let Some(node) = remote_node_map(record) {
            Some(Err(format!("its CLI runs on node {node}, not here")))
        } else {
            Some(match own_cli {
                Some(res) => res.clone(),
                None => Self::seat_own_cli(&self.duty, self.bind.census.as_ref(), seat, record, pass),
            })
        };
        let proc = self.bind.proc.as_deref().unwrap_or_else(|| self.duty.proc_root());
        let r = self.write.reading(seat, now, self.settings.write_mbps_max, proc, cli);
        let firing = r.firing?;
        let mut m = event(seat, "write", firing, r.reading.as_deref(), r.why.as_deref(), r.since, self.settings.fresh_s());
        m.insert("mbps".into(), json!(r.mbps));
        Some(m)
    }

    fn hang(&mut self, seat: &str, record: &Map<String, Value>, now: f64, own_cli: Option<&Result<(i64, u64), String>>, pass: &mut Pass) -> Option<Map<String, Value>> {
        let cli = if !self.settings.hang.enabled {
            None
        } else if let Some(node) = remote_node_map(record) {
            Some(Err(format!("its CLI runs on node {node}, not here")))
        } else {
            Some(match own_cli {
                Some(res) => res.clone(),
                None => Self::seat_own_cli(&self.duty, self.bind.census.as_ref(), seat, record, pass),
            })
        };
        let proc = self.bind.proc.as_deref().unwrap_or_else(|| self.duty.proc_root());
        let bind_pane = self.bind.pane.as_ref();
        let pane_cache = &mut self.pane_cache;
        let prefetched = &pass.prefetched_panes;
        let mut screen = || match Self::look_pane(pane_cache, bind_pane, prefetched, seat, record, now, false) {
            (Some(t), _) if !t.is_empty() => t.chars().rev().take(SCREEN_CHARS).collect::<Vec<_>>().into_iter().rev().collect(),
            (_, why) => format!("(its pane did not read: {})", why.as_deref().unwrap_or("empty")),
        };
        let r = self.hang.reading(seat, now, &self.settings.hang, proc, cli, &mut screen);
        let firing = r.firing?;
        let mut m = event(seat, "hang", firing, r.reading.as_deref(), r.why.as_deref(), r.since, self.settings.fresh_s());
        m.insert("screen".into(), json!(r.screen));
        Some(m)
    }

    fn windows(&mut self, seat: &str, record: &Map<String, Value>, now: f64, pass: &mut Pass) -> Option<Map<String, Value>> {
        if remote_node_map(record).is_some() { return None; }
        let _ = Self::walk_pass_census(&self.duty, self.bind.census.as_ref(), pass);
        let census = pass.census.as_ref().expect("populated above");
        // A census that did not read whole judges nothing.
        if !census.complete() { return None; }
        let indices = pass.census_by_seat.get(seat).map(Vec::as_slice).unwrap_or(&[]);
        let mains = indices.iter().filter_map(|&i| census.rows.get(i)).filter(|r| !r.child && !r.headless && !census.stranger(r.pid));
        let windows: BTreeMap<&str, i32> = mains.filter_map(|r| Some((r.pane.as_deref()?, r.pid))).collect();
        let fresh_s = self.settings.fresh_s();
        if windows.len() < 2 {
            self.doubled.remove(seat);
            return Some(event(seat, "windows", false, None, None, None, fresh_s));
        }
        let since = *self.doubled.entry(seat.to_owned()).or_insert(now);
        let named = windows.iter().map(|(pane, pid)| format!("pid {pid} in pane {pane}")).collect::<Vec<_>>().join(", ");
        let recorded = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or("no pane");
        let reading = format!("it runs in {} windows at once: {named}; its record names {recorded}", windows.len());
        Some(event(seat, "windows", now > since, Some(&reading), None, Some(since), fresh_s))
    }

    fn folder(&mut self, seat: &str, record: &Map<String, Value>, now: f64, pass: &mut Pass) -> Option<Map<String, Value>> {
        if remote_node_map(record).is_some() { return None; }
        let fresh_s = self.settings.fresh_s();
        let fine = || Some(event(seat, "folder", false, None, None, None, fresh_s));
        let days = self.settings.folder_days;
        let Some(handle) = orca_handle(record).filter(|_| days > 0.0) else { return self.well_filed(seat).and_then(|()| fine()) };
        let _ = Self::walk_pass_census(&self.duty, self.bind.census.as_ref(), pass);
        let census = pass.census.as_ref().expect("populated above");
        let indices = pass.census_by_seat.get(seat).map(Vec::as_slice).unwrap_or(&[]);
        if !indices.iter().filter_map(|&i| census.rows.get(i)).any(|r| !r.child && !r.headless && !census.stranger(r.pid)) {
            if !census.complete() { return None; }
            self.well_filed(seat)?;
            return fine();
        }
        if pass.orca_panes.is_none() {
            pass.orca_panes = Some(match (&self.bind.panes, self.pane_cache.as_ref()) {
                (Some(list), _) => list(),
                (None, Some(cache)) => {
                    let max_age_s = cache.duty.pane_list_max_age_s();
                    if let Some((at, panes)) = cache.listed.get("orca").filter(|(at, _)| now - at < max_age_s && now >= *at) {
                        let _ = at;
                        Some(panes.clone())
                    } else {
                        crate::host::host_of(&cache.settings(), "orca").and_then(|host| host.list(None)).ok()
                    }
                }
                (None, None) => None,
            });
        }
        let panes = pass.orca_panes.as_ref()?.as_ref()?;
        let stands = panes.iter().find(|p| p.handle == handle && p.alive && !p.orphaned).and_then(|p| p.cwd.clone());
        let wrong = stands.and_then(|stands| Some((self.duty.pane_belongs_elsewhere_pass(seat, record, &stands, &mut pass.folder_cache)?, stands)));
        let Some((belongs, stands)) = wrong else {
            self.well_filed(seat)?;
            return fine();
        };
        let first = self.first_misplaced()?;
        let since = match first.get(seat) {
            Some(since) => *since,
            None => {
                first.insert(seat.to_owned(), now);
                self.keep_misplaced()?;
                now
            }
        };
        let reading = format!("its pane stands in {stands} and belongs in {belongs}");
        Some(event(seat, "folder", now - since >= days * 86_400.0, Some(&reading), None, Some(since), fresh_s))
    }

    /// The kept first sights; None when the file stands but does not read, so no day is started over.
    fn first_misplaced(&mut self) -> Option<&mut BTreeMap<String, f64>> {
        if self.misplaced.is_none() {
            self.misplaced = match fleetd_infra::fs::read_regular(&self.duty.global().join(MISPLACED)) {
                Ok(bytes) => serde_json::from_slice(&bytes).ok(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(BTreeMap::new()),
                Err(_) => None,
            };
        }
        self.misplaced.as_mut()
    }

    // writes: fleet's own
    fn keep_misplaced(&self) -> Option<()> {
        let path = self.duty.global().join(MISPLACED);
        std::fs::create_dir_all(path.parent()?).ok()?;
        fleetd_infra::fs::replace_atomic(&path, json!(self.misplaced).to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).ok()
    }

    /// Forget `seat`'s first sight: its next misplacement starts its own day.
    fn well_filed(&mut self, seat: &str) -> Option<()> {
        if self.first_misplaced()?.remove(seat).is_some() { self.keep_misplaced()?; }
        Some(())
    }

    fn rested(&mut self, seat: &str, why: &str, record: &Map<String, Value>, now: f64, pass: &Pass) -> Vec<Map<String, Value>> {
        self.pane.stuck.remove(seat);
        self.pane.look.remove(seat);
        self.pane.asked.remove(seat);
        self.hang.forget(seat);
        self.write.forget(seat);
        let every = self.settings.pane.pane_every_s;
        let live = match self.rested_look.get(seat) {
            Some(prev) if every > 0.0 && now - prev.at < every => prev.live,
            _ => {
                let got = Self::look_pane(
                    &mut self.pane_cache,
                    self.bind.pane.as_ref(),
                    &pass.prefetched_panes,
                    seat,
                    record,
                    now,
                    false,
                );
                let live = match got {
                    (Some(t), _) if !t.trim().is_empty() => {
                        let key = Self::pane_key(record);
                        if !self.pane_settings_cache.contains_key(&key) {
                            let sig = ((self.settings_gen & 0xffff_ffff) << 32) | (self.pane_settings_cache.len() as u64 + 1);
                            let ps = self.settings.pane_for(record);
                            self.pane_settings_cache.insert(key.clone(), (sig, ps));
                        }
                        let (pane_sig, ps) = self.pane_settings_cache.get(&key).expect("just inserted");
                        match eval_screen_mark(&mut self.pane, seat, &t, ps, Some(*pane_sig)) {
                            Some((kind, _)) if crate::health::no_verdict(&kind) => None,
                            mark => Some(mark.is_none_or(|(kind, _)| kind == "busy")),
                        }
                    }
                    _ => None,
                };
                self.rested_look.insert(seat.to_owned(), RestedLook { at: now, live });
                live
            }
        };
        let quiet = format!("held on purpose (expected): {why}");
        SENSORS.iter().filter(|sensor| **sensor != "windows").map(|sensor| {
            let pane = *sensor == "pane";
            let words = if pane && live == Some(true) { format!("held on purpose ({why}), yet its pane shows a live CLI: the hold may be stale") } else { quiet.clone() };
            let mut m = event(seat, sensor, false, Some(&words), None, None, self.settings.fresh_s());
            m.insert("rested".into(), json!(why));
            // Held from work, but it answers: a reader that asks whether a message will be answered goes by this.
            if crate::wake::rest::says_answers(why) { m.insert(crate::wake::rest::ANSWERS_ONLY.into(), json!(true)); }
            if pane {
                m.insert("live".into(), json!(live));
            }
            m
        }).collect()
    }

    /// Whether the seat's MAIN conversation has already made a hook event strictly after Orca's `waiting` start `since`.
    /// Helper/subagent calls (`helper-call-at`) do not count, and an agent with no hook record returns `false`.
    fn orca_wait_answered(
        &self,
        seat: &str,
        record: &Map<String, Value>,
        census: Option<&crate::census::Census>,
        since: f64,
        now: f64,
    ) -> bool {
        let session = record
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                census
                    .and_then(|c| own_row(record, c, seat))
                    .and_then(|r| r.session.as_deref())
                    .filter(|s| !s.trim().is_empty())
            });
        crate::gather::main_hook_at(self.duty.global(), session, now).is_some_and(|at| at > since)
    }

    const MOVED_TURN_WAIT_S: f64 = 600.0;

    fn check_moved_at(&self, seat: &str, record: &Map<String, Value>, now: f64) {
        let Some(m) = record.get(crate::duty::seatset::MOVED_AT).and_then(Value::as_object) else { return };
        let Some(at) = m.get("at").and_then(Value::as_f64) else { return };
        let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
        let ran = session
            .and_then(|s| crate::working::turn_completed_after(self.duty.global(), record, s, at, now, self.settings.transcript_tail_bytes))
            .is_some()
            || session
                .and_then(|s| crate::gather::main_hook_at(self.duty.global(), Some(s), now))
                .is_some_and(|t| t > at)
            || self.bind.posted.as_ref().and_then(|f| f(seat, at)).is_some_and(|t| t > at)
            || crate::served::answered_since(record, at).is_some();
        if ran {
            crate::duty::seatset::clear_moved_at(&self.duty, seat, at);
            return;
        }
        if m.get("told_at").is_some_and(Value::is_f64) {
            return;
        }
        let Some(typed_at) = m.get("typed_at").and_then(Value::as_f64) else { return };
        if now - typed_at < Self::MOVED_TURN_WAIT_S {
            return;
        }
        let from = m.get("from").and_then(Value::as_str).unwrap_or("?");
        let to = m.get("to").and_then(Value::as_str).unwrap_or("?");
        let who = seats_keeper(self.duty.global(), &self.settings.integrator, seat);
        let text = format!(
            "[fleet seat-health] @{seat} moved from {from} to {to} at {}, a message was typed at {}, and no turn has run in the new folder in {}m. Check `fleet seat status {seat}` and its pane (`fleet seat where {seat}`).",
            clock_hm(at),
            clock_hm(typed_at),
            ((now - typed_at) / 60.0) as i64
        );
        let key = format!("bones/seat-health/moved-no-turn/{seat}@{}", at as i64);
        let said = send(self.bind.tell.as_ref(), who, &key, &text);
        if said.starts_with("paged ") {
            crate::duty::seatset::note_moved_told(&self.duty, seat, at, now);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read_seat(
        &mut self,
        seat: &str,
        record: &Map<String, Value>,
        hold_why: Option<&str>,
        archive_absent: bool,
        now: f64,
        pass: &mut Pass,
        fact_pass: &mut crate::duty::FactPass<'_>,
    ) -> Vec<Map<String, Value>> {
        self.check_moved_at(seat, record, now);
        if let Some(why) = hold_why {
            let mut held = self.rested(seat, why, record, now, pass);
            // A hold explains a seat that is down, never one that runs twice.
            held.extend(self.windows(seat, record, now, pass));
            return held;
        }
        self.rested_look.remove(seat);
        let _ = Self::walk_pass_census(&self.duty, self.bind.census.as_ref(), pass);
        let census = pass.census.as_ref().expect("populated above");
        let seat_indices = pass.census_by_seat.get(seat).map(Vec::as_slice).unwrap_or(&[]);
        // A seat with a live main process is not Crashed: only the others are judged.
        let live = seat_indices.iter().filter_map(|&i| census.rows.get(i)).any(|r| !r.child && !r.headless);
        if !live {
            let (state, why) = self.duty.boot_eval_crash_with_record(seat, seat, record, census, fact_pass);
            if state == crate::state::CRASHED {
                pass.crashed.insert(seat.to_owned(), why);
            }
        } else if let Some((at, path)) = self.read_cache.handstop_cut_cached(seat, record, now, pass.now_wall) {
            self.duty.carry_on_after_esc_from_cut(seat, record, at, &path, now);
        }
        let own_cli = (remote_node_map(record).is_none() && (self.settings.hang.enabled || (self.settings.write_mbps_max > 0.0 && !self.settings.write_mbps_max.is_nan())))
            .then(|| {
                own_row_for_indices(record, census, seat_indices)
                    .map(|r| (i64::from(r.pid), r.starttime))
                    .ok_or_else(|| "no live CLI window of it in the process census".to_owned())
            });
        let mut api = self.api(seat, record, now, archive_absent);
        let mut pane = self.pane(seat, record, now, pass);
        if crate::health::is_agy_record(record) {
            let pane_signin = pane.as_ref().and_then(|p| {
                let firing = p.get("firing").and_then(Value::as_bool).unwrap_or(false);
                let reading = p.get("reading").and_then(Value::as_str)?;
                let why = reading.strip_prefix(&format!("{}: ", crate::health::NEEDS_SIGNIN))?;
                firing.then(|| (p.get("since").and_then(Value::as_f64).unwrap_or(now), why.to_owned()))
            });
            if let Some((since, why)) = pane_signin {
                let _ = crate::health::record_agy_signin_refusal(self.duty.global(), seat, since, "pane", &why);
            } else if let Some(refusal) = crate::health::active_agy_signin_refusal(
                self.duty.state_root(),
                self.duty.global(),
                seat,
                record,
                crate::agy_signin::DEFAULT_MAX_BYTES,
            ) {
                let _ = crate::health::record_agy_signin_refusal(
                    self.duty.global(),
                    seat,
                    refusal.at,
                    &refusal.source,
                    &refusal.why,
                );
                let api_already_firing = api
                    .as_ref()
                    .and_then(|m| m.get("firing").and_then(Value::as_bool))
                    .unwrap_or(false);
                if !api_already_firing {
                    let reading = format!("{}: {}", crate::health::NEEDS_SIGNIN, refusal.why);
                    let mut m = event(seat, "api", true, Some(&reading), None, Some(refusal.at), self.settings.fresh_s());
                    m.insert("cause".into(), json!("agy sign-in refused"));
                    m.insert("remedy".into(), Value::Null);
                    m.insert("remedies".into(), json!([]));
                    api = Some(m);
                }
            } else {
                let _ = crate::health::clear_agy_signin_refusal(self.duty.global(), seat);
            }
        }
        // A pane whose program is gone asks nothing. The census here does not see another machine's programs.
        if live || (remote_node_map(record).is_some() && !pass.crashed.contains_key(seat)) {
            match self.pane.asked.get(seat) {
                Some(Ok(Some(q))) if !q.answered || now - q.since >= self.settings.pane.prompt_stall_s =>
                    pass.asked.waiting.push(PaneQuestion { seat: seat.to_owned(), words: q.words.clone(), since: q.since, choices: q.choices.clone() }),
                // Orca's word counts only over a page the reader does not know: an input box or a turn on screen wins,
                // and Orca's "waiting since T" stands only while the seat's main conversation has no hook event after T.
                // Ask Orca lazily (at most once per pass) only when a live Orca seat actually sits on an unknown screen.
                Some(Ok(_)) => if self.pane.unknown.contains(seat) {
                    if let Some(handle) = orca_handle(record) {
                        let waiting = pass.waiting.get_or_insert_with(|| {
                            let answer = match (&self.bind.waiting, self.pane_cache.as_ref()) {
                                (Some(ask), _) => ask(),
                                (None, Some(cache)) => crate::host::host_of(&cache.settings(), "orca")
                                    .ok()
                                    .and_then(|host| host.waiting()?.ok()),
                                (None, None) => None,
                            };
                            answer.unwrap_or_default()
                        });
                        if let Some(w) = waiting
                            .get(handle)
                            .filter(|w| !self.orca_wait_answered(seat, record, pass.census.as_ref(), w.since, now))
                        {
                            pass.asked.waiting.push(PaneQuestion { seat: seat.to_owned(), words: w.words.clone(), since: w.since, choices: Vec::new() });
                            if let Some(sensor) = pane.as_mut() {
                                sensor.insert("reading".into(), json!(UNKNOWN_TO_READER));
                            }
                        }
                    }
                }
                Some(Err(_)) | None => if live || !self.duty.pane_window_absent(record, now) { pass.asked.unread.push(seat.to_owned()); },
            }
        }
        let fold = self.fold(seat, record, now, pass);
        let hang = self.hang(seat, record, now, own_cli.as_ref(), pass);
        let write = self.write(seat, record, now, own_cli.as_ref(), pass);
        let windows = self.windows(seat, record, now, pass);
        let folder = self.folder(seat, record, now, pass);
        [api, pane, fold, hang, write, windows, folder].into_iter().flatten().collect()
    }
}

impl Tick {
    /// The rows a server that stopped between a hung agent's end and its start left unsent ([`hangrestart::Owed`]).
    fn tell_owed(&self, now: f64) {
        let mut owed = hangrestart::owed(self.duty.state_root());
        owed.retain(|_, row| row.server != std::process::id());
        if owed.is_empty() {
            return;
        }
        let census = self.bind.census.as_ref().map_or_else(|| self.duty.walk_census(), |read| read());
        for (seat, row) in owed {
            let mut runs = census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat.as_str())).map(|r| (r.pid, r.starttime)).peekable();
            let back = runs.peek().is_some();
            // Its old process still there: nothing was ended, and the sensor will see it. Nobody back: looked at again.
            if !runs.any(|p| p == row.old) {
                if back {
                    let said = send(self.bind.tell.as_ref(), row.who.clone(), &row.key, &row.row(&clock_hm(now)));
                    if !said.starts_with("paged ") {
                        continue;
                    }
                    let _ = hangrestart::note_restart(self.duty.state_root(), &seat, now);
                } else if now - row.at < self.settings.hang_restart.again_s {
                    continue;
                }
            }
            let _ = hangrestart::owe(self.duty.state_root(), &seat, None);
        }
    }
}

impl Body for Tick {

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.refresh_settings_if_changed(ctx.settings());
        let look_s = if self.settings.look_s.is_finite() {
            self.settings.look_s.clamp(1.0, 86_400.0 * 365.0)
        } else {
            60.0
        };
        ctx.wake_on(fleetd_infra::time::safe_duration_secs(look_s));
        if !self.settings.enabled {
            return Outcome::Unchanged;
        }
        let now = wall_at(self.bind.wall.as_ref(), ctx.now);
        self.tell_owed(now);
        let register = self.duty.register();
        let names = match register.names() {
            Ok(names) => names,
            Err(e) => return Outcome::Failed(format!("the seat register did not read: {e}")),
        };
        let api_fold_mark = fleetd_bones::clock::Spent::start();
        hold(&self.fold).read(now);
        ctx.note_part("api_fold", &fleetd_bones::clock::Spent::finish(api_fold_mark));
        let state_root = register
            .records_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.duty.global().to_path_buf());
        let rest_dir = crate::lifecycle::rest_dir(self.duty.global());

        // Phase 1: stat-cached read of seat records and hold states, plus active key sets for pruning.
        let p1_mark = fleetd_bones::clock::Spent::start();
        let now_wall = fleetd_infra::time::now_epoch();
        let mut active_seats: BTreeSet<String> = BTreeSet::new();
        let mut active_counters: BTreeSet<String> = BTreeSet::new();
        let mut active_folds: BTreeSet<String> = BTreeSet::new();
        let mut vendored: BTreeSet<String> = BTreeSet::new();
        let mut seats_in_pass: Vec<PassSeat> = Vec::with_capacity(names.len());
        for seat in &names {
            active_seats.insert(seat.clone());
            // One unreadable record costs only its own seat.
            let Ok(Some(record)) = self.read_cache.seat_record(&register, seat) else { continue };
            vendored.extend(crate::census::vendor_names(&record));
            if let Some(sess) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                active_counters.insert(HealthReadCache::counter_key(sess));
                active_folds.insert(HealthReadCache::fold_key(seat, sess));
            }
            let (hold_res, archive_absent) = self.read_cache.seat_hold_cached(
                self.duty.global(),
                &rest_dir,
                seat,
                &record,
                &self.settings.freeze_dir,
                &self.owner_names,
                now,
                now_wall,
            );
            let hold_why = hold_res.ok().flatten();
            seats_in_pass.push((seat.clone(), record, hold_why, archive_absent));
        }
        ctx.note_part("phase1_holds", &fleetd_bones::clock::Spent::finish(p1_mark));
        let mut pass = Pass {
            owed: None,
            census: None,
            census_by_seat: BTreeMap::new(),
            prefetched_panes: BTreeMap::new(),
            vendored: Some(vendored),
            state_root: Some(state_root),
            crashed: BTreeMap::new(),
            unread: BTreeSet::new(),
            asked: PaneQuestions::default(),
            waiting: None,
            orca_panes: None,
            folder_cache: crate::duty::FolderPassCache::default(),
            now_wall,
        };

        // Phase 2: when using the live pane host (no injected test `Bindings::pane`), prefetch all
        // needed pane tails for this pass concurrently so blocking `orca`/`ssh` calls do not serialize.
        let p2_mark = fleetd_bones::clock::Spent::start();
        if self.pane_cache.is_some() {
            let every = self.settings.pane.pane_every_s;
            let mut needed: Vec<(String, String, bool)> = Vec::new();
            for (seat, record, hold_why, _) in &seats_in_pass {
                let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
                    continue;
                };
                let host = record.get("pane_host").and_then(Value::as_str).unwrap_or("orca");
                if hold_why.is_some() {
                    let cached = self
                        .rested_look
                        .get(seat)
                        .is_some_and(|prev| every > 0.0 && now - prev.at < every);
                    if !cached {
                        needed.push((host.to_owned(), handle.to_owned(), true));
                    }
                } else {
                    let cached = self
                        .pane
                        .look
                        .get(seat)
                        .is_some_and(|(at, held)| !held.live && every > 0.0 && now - *at < every);
                    if cached {
                        continue;
                    }
                    let index = pass.owed.get_or_insert_with(|| owed_index_cached(&self.bind, &mut self.open_rows_cache, now));
                    if let Ok(idx) = index {
                        if own_login(record) || crate::health::is_agy_record(record) || !crate::duty::claude_harness(record) || idx.owes(seat) || !self.settings.pane.prompts.is_empty() {
                            needed.push((host.to_owned(), handle.to_owned(), false));
                        }
                    }
                }
            }
            if let Some(cache) = self.pane_cache.as_mut() {
                pass.prefetched_panes = cache.prefetch(&needed, now);
            }
        }
        ctx.note_part("prefetch", &fleetd_bones::clock::Spent::finish(p2_mark));

        // Phase 3: evaluate all sensors per seat using prefetched panes and cached state.
        let p3_mark = fleetd_bones::clock::Spent::start();
        let duty = Arc::clone(&self.duty);
        let mut fact_pass = duty.fact_pass();
        let mut events = Vec::new();
        for (seat, record, hold_why, archive_absent) in &seats_in_pass {
            events.extend(self.read_seat(seat, record, hold_why.as_deref(), *archive_absent, now, &mut pass, &mut fact_pass));
        }

        self.read_cache.prune(&active_seats, &active_counters, &active_folds);
        self.rested_look.retain(|seat, _| active_seats.contains(seat));
        self.doubled.retain(|seat, _| active_seats.contains(seat));
        self.pane.asked.retain(|seat, _| active_seats.contains(seat));
        self.pane.unknown.retain(|seat| active_seats.contains(seat));
        self.pane.screen_cache.retain(|seat, _| active_seats.contains(seat));
        *hold(&self.asked) = Some(Looked { at: now, fresh_s: self.settings.fresh_s(), read: std::mem::take(&mut pass.asked) });
        ctx.note_part("sensors", &fleetd_bones::clock::Spent::finish(p3_mark));

        let dc_mark = fleetd_bones::clock::Spent::start();
        // The dialog-debt rows: one read a pass. A `dialog` reading goes for each seat the switch's state holds stuck, and a
        // settling one for each seat the projection still holds stuck that the state no longer names; a seat that never was
        // stuck gets none, so a quiet fleet adds no seat.health event a pass. An unread state says nothing.
        if let Some(Ok(stuck)) = self.bind.dialog.as_ref().map(|f| f()) {
            let fresh_s = self.settings.fresh_s();
            let held: BTreeSet<String> = hold(&self.state).dialog.keys().cloned().collect();
            let seats: BTreeSet<&str> = stuck.keys().map(String::as_str).chain(held.iter().map(String::as_str)).collect();
            for seat in seats {
                let row = stuck.get(seat);
                let mut m = event(seat, DIALOG_SENSOR, row.is_some(), row.and_then(|r| r["why"].as_str()), None, row.and_then(|r| r["at"].as_f64()), fresh_s);
                if let Some(r) = row {
                    m.insert("kind".into(), r["kind"].clone());
                    m.insert("debt".into(), r["debt"].clone());
                }
                events.push(m);
            }
        }
        let complete = pass.census.as_ref().is_none_or(crate::census::Census::complete);
        let rose = {
            let mut watch = hold(&self.crash);
            let started = orca_started(&self.settings.orca_runtime_file, &mut self.orca_since);
            if started {
                self.orca_started_at = Some(now);
                ctx.emit(ORCA_START_EVENT, &format!("orca-start@{}", (now * 1e6).round() as i64), json!({"started": true}));
            }
            let orca_at = self.orca_started_at.filter(|at| now - at <= self.settings.mass_crash_window_s);
            if orca_at.is_none() {
                self.orca_started_at = None;
            }
            let before_s = (self.settings.look_s * LOOKS_BEFORE_START).max(BEFORE_START_S).min(self.settings.mass_crash_window_s);
            let rose = watch.observe(
                &pass.crashed.keys().cloned().collect(),
                &pass.unread,
                complete,
                now,
                self.settings.mass_crash_min,
                self.settings.mass_crash_window_s,
                orca_at.map(|t| (t, before_s)),
            );
            if complete { watch.explain(&pass.crashed); }
            rose
        };
        if let Some((since, seats)) = &rose {
            let key = format!("mass-crash@{}", (since * 1e6).round() as i64);
            ctx.emit(crate::waketick::MASS_CRASH_EVENT, &key, json!({"since": since, "seats": seats, "min": self.settings.mass_crash_min, "window_s": self.settings.mass_crash_window_s}));
            self.duty.raise_mass_crash(*since, seats.iter().cloned().collect());
        }
        ctx.note_part("dialog_crash", &fleetd_bones::clock::Spent::finish(dc_mark));
        let emit_mark = fleetd_bones::clock::Spent::start();
        let events_read = events.len() + usize::from(rose.is_some());
        let mut state = hold(&self.state);
        for data in events {
            let data = Value::Object(data);
            state.apply(now, &data);
            let key = format!("{}/{}@{}", data["seat"].as_str().unwrap_or(""), data["sensor"].as_str().unwrap_or(""), (now * 1e6).round() as i64);
            ctx.emit("seat.health", &key, data);
        }
        ctx.note_part("emit", &fleetd_bones::clock::Spent::finish(emit_mark));
        if events_read == 0 { Outcome::Unchanged } else { Outcome::Changed }
    }
}

struct Projection {
    state: Arc<Mutex<SeatHealthState>>,
    crash: Arc<Mutex<CrashWatch>>,
    wall: Option<WallFn>,
}

impl Body for Projection {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let (mut lines, named) = {
            let crash = hold(&self.crash);
            (crash.lines(), crash.named())
        };
        let mut read = hold(&self.state).query(wall_at(self.wall.as_ref(), SystemTime::now()));
        if !named.is_empty() { read.retain(|line| line != NONE_BROKEN); }
        lines.extend(named);
        lines.extend(read);
        Some(lines)
    }
}

/// One due page: the seat, the sensor, the episode's start (micros), its reading, fold receipt, and api identity.
struct Due {
    seat: String,
    sensor: String,
    since: i64,
    reading: Option<String>,
    receipt: Option<Value>,
    cause: Option<String>,
    source_session: Option<String>,
    wait_until: Option<f64>,
}

struct Page {
    state: Arc<Mutex<SeatHealthState>>,
    opener: Opener,
    wall: Option<WallFn>,
}

impl Body for Page {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (now, fresh_s) = (wall_at(self.wall.as_ref(), ctx.now), Settings::look_s(&ctx.settings()) * 3.0);
        let due: Vec<Due> = {
            let st = hold(&self.state);
            st.seats.iter().flat_map(|(seat, held)| SENSORS.iter().filter_map(move |sensor| {
                let row = held.get(*sensor)?;
                (now - row.at < fresh_s && now >= row.since).then(|| Due {
                    seat: seat.clone(),
                    sensor: (*sensor).to_owned(),
                    since: (row.since * 1e6).round() as i64,
                    reading: row.reading.clone(),
                    receipt: row.receipt.clone(),
                    cause: row.cause.clone(),
                    source_session: row.source_session.clone(),
                    wait_until: row.wait_until,
                })
            })).collect()
        };
        let mut failed = Vec::new();
        for d in due {
            let (seat, sensor, since) = (d.seat, d.sensor, d.since);
            let (state, fresh, s2, n2, wall) = (Arc::clone(&self.state), fresh_s, seat.clone(), sensor.clone(), self.wall.clone());
            let ob = Obligation {
                id: format!("{PREFIX}{seat}/{sensor}@{since}"),
                owner: seat.clone(),
                deadline: UNIX_EPOCH + Duration::from_micros(since.max(0) as u64),
                remedy: REMEDY.into(),
                args: json!({
                    "seat": seat, "sensor": sensor, "since": since,
                    "reading": d.reading, "receipt": d.receipt,
                    "cause": d.cause, "source_session": d.source_session, "wait_until": d.wait_until,
                }),
                why: format!("{seat}'s {sensor} sensor has fired since {}", clock_hm(since as f64 / 1e6)),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(TICK.into())],
                discharge: Box::new(move |at| {
                    let st = hold(&state);
                    Ok(match st.seats.get(&s2).and_then(|m| m.get(&n2)) {
                        None => Some(format!("{s2}'s {n2} sensor stopped firing")),
                        Some(h) if (h.since * 1e6).round() as i64 != since => Some(format!("{s2}'s {n2} episode ended and a new one began")),
                        Some(h) if wall_at(wall.as_ref(), at) - h.at >= fresh => Some(format!("{s2}'s {n2} reading went stale")),
                        Some(_) => None,
                    })
                }),
            };
            // Over a discharged one: a reading that went stale for a moment ends the obligation, not the episode, and a page held
            // back ([`Answer::Retry`]) must come again with it. One that was made is on record and is not made twice.
            if let Err(e) = self.opener.obligate_over_discharged(ob, None) {
                failed.push(e);
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }
}

const NO_UNDO: &str = "no `fleet seat fold undo` is bound in this release";

fn seats_keeper(global: &Path, integrator: &str, seat: &str) -> Option<String> {
    crate::realms::keeper_of(global, None, &["rust/crates/fleetd-seats"])
        .filter(|k| !k.eq_ignore_ascii_case(seat))
        .or_else(|| (!integrator.is_empty() && !integrator.eq_ignore_ascii_case(seat)).then(|| integrator.to_owned()))
}

/// One row to `who` through the chat door; what became of it.
fn send(tell: Option<&Tell>, who: Option<String>, key: &str, text: &str) -> String {
    let Some(who) = who else { return "page undelivered: no eligible recipient".to_owned() };
    match tell.map_or(Err("no chat door is bound here".to_owned()), |t| t(&who, text, key)) {
        Ok(()) => format!("paged @{who}"),
        Err(err) => format!("page undelivered to @{who}: {err}"),
    }
}

/// A page's [ACT] is put to whoever it is sent to.
fn put_to(who: &str, seat: &str, text: String) -> String {
    match text.strip_prefix(&format!("[ACT] @{seat}")) {
        Some(rest) => format!("[ACT] @{who}: {seat}{rest}"),
        None => text,
    }
}

struct Pager {
    state: Arc<Mutex<SeatHealthState>>,
    fold: Arc<Mutex<ApiFold>>,
    duty: Arc<SeatsDuty>,
    settings: Settings,
    live: fleetd_bones::settings::Live,
    bind: Bindings,
    continued: BTreeMap<String, Vec<f64>>,
    /// Dedup keys already posted for a mid-length walled notice (`bones/seat-health-walled/<seat>/api@<since>`).
    walled_told: BTreeSet<String>,
    api_held: BTreeMap<String, f64>,
    proving: BTreeMap<String, Proving>,
    acts: BTreeMap<String, Act>,
}

/// What the continue arm decided: the remedy's whole answer, a continue typed (its detail + fresh reading), or why none was (the page's tail).
enum Continued {
    Answer(Answer),
    Typed { detail: String, reading: String },
    Not(String),
}

fn continue_line(reading: &str) -> String {
    let said: String = reading.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    format!("[fleet seat-health] your last turn ended on an API error and nothing ran after it ({said}). Please continue the work you were doing.")
}

impl Pager {
    fn route(&self, seat: &str) -> (Vec<(String, String)>, Vec<String>) {
        let (mut chosen, mut missed) = (Vec::new(), Vec::new());
        let mut choose = |name: String, role: String, missed: &mut Vec<String>| {
            if name.eq_ignore_ascii_case(seat) {
                missed.push(format!("{role} is the broken agent itself"));
                return false;
            }
            match self.bind.blocked.as_ref().and_then(|b| b(&name)) {
                Some(why) => { missed.push(format!("{role} @{name} {why}")); false }
                None => { chosen.push((name, role)); true }
            }
        };
        match crate::fold::rescuer_for(&self.settings.rescuer, seat) {
            Some(named) => if choose(named, "its rescuer".into(), &mut missed) { return (chosen, missed) },
            None => missed.push("no rescuer is named for it".into()),
        }
        let record = self.duty.register().get_map(seat).ok().flatten().unwrap_or_default();
        let leads = match &self.bind.leads {
            Some(f) => f(seat, &record),
            None => {
                let mut named: Vec<_> = (!self.settings.integrator.is_empty()).then(|| (self.settings.integrator.clone(), "the integrator".to_owned())).into_iter().collect();
                if self.settings.integrator.eq_ignore_ascii_case(seat) {
                    let settings = crate::duty::read_settings_map(self.duty.global()).unwrap_or_default();
                    let leads = crate::lead::candidates(self.duty.global(), self.duty.chat_dir(), &record, &|key| settings.get(key).cloned(), crate::record::now_epoch());
                    named.extend(leads.into_iter().map(|name| (name, "a lead".to_owned())));
                }
                named
            }
        };
        for (name, role) in leads {
            if choose(name, role, &mut missed) {
                break;
            }
        }
        (chosen, missed)
    }

    /// One row to the eligible rescuer, else the first eligible lead under explicit dedup `key`.
    fn deliver_key(&self, key: &str, seat: &str, text: impl FnOnce(&str) -> String) -> String {
        let (names, missed) = self.route(seat);
        let Some((who, role)) = names.first() else {
            return [format!("page undelivered: no eligible recipient for {seat}")].into_iter().chain(missed).collect::<Vec<_>>().join("; ");
        };
        let which = std::iter::once(role.clone()).chain(missed).collect::<Vec<_>>().join("; ");
        let text = put_to(who, seat, text(&which));
        match self.bind.tell.as_ref().map_or(Err("no chat door is bound here".to_owned()), |t| t(who, &text, key)) {
            Ok(()) => format!("paged @{who} ({which})"),
            Err(err) => format!("page undelivered to @{who} ({which}): {err}"),
        }
    }

    /// One row to the eligible rescuer, else the first eligible lead: `text(which)` is the row, given whom it reaches.
    fn deliver(&self, b: &Breach, seat: &str, text: impl FnOnce(&str) -> String) -> String {
        self.deliver_key(&format!("bones/{}", b.id), seat, text)
    }

    /// True when `SeatsDuty::wall_door_turn`'s own empty-ledger read of `ended` opens the wall door for this wall.
    fn wall_door_owns(&self, seat: &str, record: &Map<String, Value>, ended: Option<&Value>, now: f64) -> bool {
        if !self.settings.wall_door {
            return false;
        }
        let Some(ending) = ended else { return false };
        let empty = crate::health::ApiState::new(self.settings.window_s);
        let provider = record.get("provider").and_then(Value::as_str).map(str::to_owned);
        let input = LedgerInput { state: &empty, why: None, main: MainBinding::Unbound, settings: &self.settings.api, provider_from_record: provider, posted_epoch: None };
        let got = crate::health::ledger_reading(seat, now, input);
        let reading = crate::health::turn_reading(now, got, Some(ending), None, None, None, &self.settings.api, None);
        crate::walldoor::opens(true, self.settings.wall_door_min_s, &reading, now).is_some()
    }

    fn continue_once(&mut self, seat: &str, since: i64, held: &FiringSensor, a: &Value) -> Continued {
        let now = wall_at(self.bind.wall.as_ref(), SystemTime::now());
        if now - held.at >= self.settings.fresh_s() {
            return Continued::Answer(Answer::Done(format!("not continued: {seat}'s api reading is stale")));
        }
        if (held.since * 1e6).round() as i64 != since {
            return Continued::Answer(Answer::Done(format!("not continued: {seat}'s api episode ended and a new one began")));
        }
        let record = match self.duty.register().get_map(seat) {
            Ok(Some(record)) => record,
            Ok(None) => return Continued::Answer(Answer::Done(format!("not continued: {seat} has no seat record"))),
            Err(err) => return Continued::Answer(Answer::Done(format!("not continued: {seat}'s seat record did not read ({err})"))),
        };
        if ["retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false))) {
            return Continued::Answer(Answer::Done(format!("not continued: {seat} is retired or archived")));
        }
        match seat_hold(self.duty.global(), seat, &record, &self.settings.freeze_dir, now) {
            Ok(Some(why)) => return Continued::Answer(Answer::Done(format!("not continued: {seat} is held on purpose ({why})"))),
            Err(why) => return Continued::Answer(Answer::Done(format!("not continued: {seat}'s hold did not read ({why})"))),
            Ok(None) => {}
        }
        let (fresh, ended) = read_seat_api(&self.duty, &self.fold, &self.settings, &self.bind, seat, &record, now, true, None);
        if !matches!(fresh.reading, Reading::Unwell(_)) {
            return Continued::Answer(Answer::Done(format!("not continued: {seat}'s api episode is no longer firing")));
        }
        if fresh.last_ok.is_some_and(|ok| ok.is_finite() && ok > held.since) {
            return Continued::Answer(Answer::Done(format!("not continued: {seat} had a successful request after this episode began")));
        }
        let prior_source = a["source_session"].as_str().or(held.source_session.as_deref());
        if let (Some(prev), Some(curr)) = (prior_source, fresh.source_session.as_deref()) {
            if prev != curr {
                return Continued::Answer(Answer::Done(format!("not continued: {seat}'s api episode moved to another session")));
            }
        }
        if fresh.remedy.as_deref() != Some("continue") {
            return Continued::Not(" Fleet did not type a continue: a fresh read no longer calls this wall a continue.".into());
        }
        let prior_cause = a["cause"].as_str().or(held.cause.as_deref());
        if prior_cause.is_none() || fresh.cause.as_deref() != prior_cause || !fresh.since.is_some_and(f64::is_finite) {
            return Continued::Answer(Answer::Done(format!("not continued: {seat}'s api error identity changed")));
        }
        let prior_wait = a["wait_until"].as_f64().filter(|u| u.is_finite());
        let is_stream = fresh.cause.as_deref().is_some_and(|c| c.starts_with("turn error (stream) "));
        if fresh.wait_until.is_none_or(|u| !u.is_finite()) && (prior_wait.is_some_and(|u| u > now) || !is_stream) {
            return Continued::Not(" Fleet did not type a continue: a fresh read could not confirm its wall reset.".into());
        }
        if let Some(until) = fresh.wait_until.filter(|u| u.is_finite()) {
            if self.settings.wall_door && until - now >= self.settings.wall_door_min_s && self.wall_door_owns(seat, &record, ended.as_ref(), now) {
                return Continued::Answer(Answer::Done(format!(
                    "not continued: {seat} is walled until {}, which the wall door's own pass rests, reroutes and resumes ({})",
                    clock_hm(until), crate::walldoor::ENABLED_KEY
                )));
            }
            if until - now > self.settings.continue_wait_max_s {
                return Continued::Not(format!(" Fleet did not type a continue: its wall resets at {}, past the 6h continue wait cap.", clock_hm(until)));
            }
            if until > now {
                if until - now > self.settings.api.transient_resume_after_s {
                    let walled_key = format!("bones/seat-health-walled/{seat}/api@{since}");
                    if self.walled_told.insert(walled_key.clone()) {
                        if self.walled_told.len() > 256 {
                            self.walled_told.clear();
                            self.walled_told.insert(walled_key.clone());
                        }
                        let _ = self.deliver_key(&walled_key, seat, |_which| format!(
                            "[fleet seat-health] @{seat} is walled until {} by its error's stated wait. A provider refusal reroutes the work, it never holds it: move the work it owns to a seat of another family now. Fleet types one continue into its pane after {}, once a fresh read still shows the same wall. `fleet q seat-health` names every broken seat.",
                            crate::pytext::epoch_ts(until), clock_hm(until)
                        ));
                    }
                }
                return Continued::Answer(Answer::Retry {
                    why: format!("{seat} is walled until {}; one continue follows a fresh read after it", clock_hm(until)),
                    after: fleetd_infra::time::safe_duration_secs((until - now).clamp(1.0, 86_400.0 * 365.0)),
                });
            }
        }
        let Some(waker) = self.bind.waker.clone() else {
            return Continued::Not(" Fleet did not type a continue: no pane waker is bound here.".into());
        };
        let cap = self.settings.continues_per_hour;
        let typed = self.continued.entry(seat.to_owned()).or_default();
        typed.retain(|t| now - t < 3600.0);
        if typed.len() >= cap {
            return Continued::Not(format!(" Fleet did not type a continue: {} continue(s) already typed into it in the last hour (cap {cap}/h).", typed.len()));
        }
        let key = format!("seat-health-continue/{seat}@{since}");
        let (status, detail) = match waker(seat, &continue_line(&fresh.text), &key, now) {
            Ok(Some(got)) => got,
            Ok(None) => ("skipped".to_owned(), "the waker found no record or pane to type into".to_owned()),
            Err(err) => ("skipped".to_owned(), err),
        };
        match status.as_str() {
            "sent" | "queued" => {
                typed.push(now);
                Continued::Typed {
                    detail: if detail.is_empty() { key } else { format!("{key}: {detail}") },
                    reading: fresh.text,
                }
            }
            "already" => Continued::Answer(Answer::Done(format!("not continued: {key} was already typed into {seat}'s pane"))),
            "running" => Continued::Answer(Answer::Done(format!("not continued: {seat}'s turn is running ({detail})"))),
            // The waker's unjam posted its notice; its Escape and the continue follow on the next look.
            "noticed" => {
                let look = if self.settings.look_s.is_finite() { self.settings.look_s.clamp(1.0, 86_400.0 * 365.0) } else { 60.0 };
                Continued::Answer(Answer::Retry { why: format!("{seat}'s turn is jammed: {detail}"), after: fleetd_infra::time::safe_duration_secs(look) })
            }
            _ => Continued::Not(format!(" Fleet could not type a continue into its pane ({status}: {detail}). Check `fleet seat doctor {seat}` for the current hold or pane state.")),
        }
    }

    fn api_usage_limit_look(&mut self, seat: &str, since: i64, held: &FiringSensor, record: &Map<String, Value>) -> Option<Answer> {
        let now = wall_at(self.bind.wall.as_ref(), SystemTime::now());
        if now - held.at >= self.settings.fresh_s() {
            return Some(Answer::Done(format!("not paged: {seat}'s api reading is stale")));
        }
        if (held.since * 1e6).round() as i64 != since {
            return Some(Answer::Done(format!("not paged: {seat}'s api episode ended and a new one began")));
        }
        let (fresh, _) = read_seat_api(&self.duty, &self.fold, &self.settings, &self.bind, seat, record, now, true, None);
        if !matches!(fresh.reading, Reading::Unwell(_)) {
            return Some(Answer::Done(format!("not paged: {seat}'s api episode is no longer firing")));
        }
        let key = format!("{seat}@{since}");
        let qualifies = fresh.usage_limited && self.pool_has_room(record, &fresh.accounts, now);
        match self.api_held.get(&key).copied() {
            // The second look: still every failure a usage limit and the pool still reads room — speak unless
            // a request went through since the hold (a success breaks the run, so this is the rare edge).
            Some(held_at) if qualifies => {
                self.api_held.remove(&key);
                if fresh.last_ok.is_some_and(|ok| ok.is_finite() && ok > held_at) {
                    return Some(Answer::Done(format!("not paged: {seat} had a successful request after its alarm was held")));
                }
                None
            }
            Some(_) => {
                self.api_held.remove(&key);
                None
            }
            None if qualifies => {
                // A held mark for an episode that ended is never revisited; bound the map like `walled_told`.
                if self.api_held.len() >= 256 {
                    self.api_held.clear();
                }
                self.api_held.insert(key, now);
                let look = if self.settings.look_s.is_finite() { self.settings.look_s.clamp(1.0, 86_400.0 * 365.0) } else { 60.0 };
                Some(Answer::Retry {
                    why: format!("{seat}'s api failures are all usage limits and another account of its pool reads room: the proxy reroutes itself; the alarm speaks on the next look if no request has gone through"),
                    after: fleetd_infra::time::safe_duration_secs(look),
                })
            }
            None => None,
        }
    }

    /// [`crate::wallfront::seat_pool_room`] with this seat's settings and its record's family candidates.
    fn pool_has_room(&self, record: &Map<String, Value>, failed: &std::collections::BTreeSet<String>, now: f64) -> bool {
        let settings = crate::duty::read_settings_cached(self.duty.global()).unwrap_or_default();
        crate::wallfront::seat_pool_room(self.duty.global(), record, &|k| settings.get(k).cloned(), failed, now)
    }

    fn page(&mut self, b: &Breach) -> Answer {
        self.settings.refresh(&self.live.now(), &self.duty, &self.bind);
        let a = b.args;
        let (seat, sensor) = (a["seat"].as_str().unwrap_or(""), a["sensor"].as_str().unwrap_or(""));
        let held = hold(&self.state).seats.get(seat).and_then(|m| m.get(sensor)).cloned();
        let Some(held) = held else { return Answer::Done(format!("not paged: {seat}'s {sensor} sensor stopped firing")) };
        let remedy = if sensor == "api" {
            held.remedy.clone().or_else(|| held.cause.as_deref().filter(|c| foldable_cause(c)).map(|_| "fold".to_owned()))
        } else {
            None
        };
        let reading = held.reading.as_deref().or_else(|| a["reading"].as_str()).unwrap_or("?").to_owned();
        let since = a["since"].as_i64().unwrap_or(0);
        if sensor == "hang" && self.settings.hang_restart.enabled {
            return self.hung(b, seat, since);
        }
        if sensor == "pane" && crate::health::is_folder_gone_reading(&reading) {
            let who = seats_keeper(self.duty.global(), &self.settings.integrator, seat);
            let text = format!(
                "[fleet seat-health] @{seat} cannot run turns: {reading} (pane since {}). Check its room and symlink (`fleet seat status {seat}`).",
                clock_hm(since as f64 / 1e6)
            );
            return Answer::Done(send(self.bind.tell.as_ref(), who, &format!("bones/seat-health/{seat}/pane@{since}"), &text));
        }
        let helpers = self.duty.register().get_map(seat).ok().flatten().and_then(|record| {
            match self.bind.census.as_ref() {
                Some(f) => self.duty.helpers_running_with_census(&record, &f()),
                None => self.duty.helpers_running(&record),
            }
        });
        let mut skipped = String::new();
        if remedy.as_deref() == Some("continue") && self.settings.continue_remedy {
            match self.continue_once(seat, since, &held, a) {
                Continued::Answer(answer) => return answer,
                Continued::Not(why) => skipped = why,
                Continued::Typed { detail, reading } => {
                    let at = clock_hm(since as f64 / 1e6);
                    return Answer::Done(self.deliver(b, seat, |which| format!(
                        "[fleet seat-health] @{seat}'s last turn ended on an API error: api since {at} ({reading}). Fleet typed one continue into its pane ({detail}; {which}). `fleet q seat-health` names every broken seat."
                    )));
                }
            }
        }
        let undo = if sensor == "fold" {
            format!("The way back is `fleet seat fold undo {seat}`, which this release does not carry yet: undo the fold by hand (the receipt names the source session and the placed file) and say so on the row. {NO_UNDO}")
        } else {
            String::new()
        };
        let press = if sensor == "pane" { self.account_question_press(seat, &reading) } else { None };
        let Some((press, id)) = press else {
            let record = self.duty.register().get_map(seat).ok().flatten().unwrap_or_default();
            if sensor == "api" {
                if let Some(answer) = self.api_usage_limit_look(seat, since, &held, &record) {
                    return answer;
                }
            }
            let session = record.get("session").and_then(Value::as_str);
            let (_, pages) = account_pages(&self.duty);
            let own_prompt = pages.is_own_prompt_reading(&reading);
            let unknown_pane = sensor == "pane" && (reading.starts_with("its pane shows no prompt:") || own_prompt);
            let unknown_id = accountpage::question_id(&record, None);
            if unknown_pane {
                if let Some(by) = accountpage::told_by(self.duty.global(), seat, &unknown_id) {
                    return Answer::Done(format!("not paged: {by} told of the page fleet does not know that {seat} stands at"));
                }
                if accountpage::unknown_told(&self.pass_state(), seat, session) {
                    return Answer::Done(format!("not paged: {} told of the page fleet does not know that {seat} stands at", accountpage::AUTOSWITCH_TELLER));
                }
            }
            let lead = self.deliver(b, seat, |which| seathealth_page_text(seat, sensor, &reading, since, which, &undo, held.screen.as_deref(), helpers) + &skipped);
            if unknown_pane && lead.starts_with("paged @") {
                let is_unknown = self.bind.pane.as_ref()
                    .and_then(|p| p(seat, &record, false).0)
                    .is_some_and(|tail| accountpage::unknown(&tail, 1, &pages, &self.settings.pane.prompts).is_some());
                if is_unknown {
                    let noted = accountpage::note_told(self.duty.global(), seat, accountpage::SENSOR, &unknown_id, crate::record::now_epoch())
                        .map_or_else(|e| format!("; its telling was not kept ({e})"), |()| String::new());
                    return Answer::Done(format!("{lead}{noted}"));
                }
            }
            return Answer::Done(lead);
        };
        // The autoswitch pass tells of the same question, and a redraw of the page opens a new episode here: told once, by whichever
        // met it first.
        let global = self.duty.global();
        if let Some(by) = accountpage::told_by(global, seat, &id) {
            return Answer::Done(format!("not paged: {by} told of the account question {seat} stands at"));
        }
        let mut since = since as f64 / 1e6;
        if let Some(wait) = self.pass_answers_s() {
            since = accountpage::first_sight(global, seat, &id, since);
            let left = since + wait - wall_at(self.bind.wall.as_ref(), SystemTime::now());
            if left > 0.0 && accountpage::pass_gave_up(&self.pass_state(), seat, &id).is_none() {
                let look = if self.settings.look_s.is_finite() { self.settings.look_s.max(1.0) } else { 60.0 };
                return Answer::Retry { why: format!("{seat}'s account question is fleet's own pass's to answer until {}; it is paged then, or once a pass says it cannot", clock_hm(since + wait)),
                                       after: fleetd_infra::time::safe_duration_secs(left.clamp(0.05, look)) };
            }
        }
        // Asked again: the pass notes its telling before it files its row, and both may have come since.
        if let Some(by) = accountpage::told_by(global, seat, &id) {
            return Answer::Done(format!("not paged: {by} told of the account question {seat} stands at"));
        }
        let text = |which: &str| format!("[ACT] @{seat} is stopped: pane since {} ({which}). {reading}. {press}", clock_hm(since));
        let (mut lead, front) = (self.deliver(b, seat, text), self.deliver_front(b, seat, text));
        // No page goes to the stopped seat itself: where no other took one, the owner is phoned now; what did not go is left
        // to the autoswitch pass, which phones him too.
        let mut told = lead.starts_with("paged @") || front.starts_with("; paged @");
        if !told {
            match self.phone_owner(seat) {
                Ok(()) => { told = true; lead.push_str("; the owner's phone was paged"); }
                Err(e) => lead.push_str(&format!("; the owner's phone was not paged ({e})")),
            }
        }
        let noted = if told {
            accountpage::note_told(global, seat, accountpage::SENSOR, &id, crate::record::now_epoch()).map_or_else(|e| format!("; its telling was not kept ({e})"), |()| String::new())
        } else { String::new() };
        Answer::Done(format!("{lead}{front}{noted}"))
    }

    /// The keeper of agents (the Realms keeper of this crate) hears what became of a hung seat; with none who can answer,
    /// whoever the seat's page reaches.
    fn keeper(&self, seat: &str) -> Option<String> {
        crate::realms::keeper_of(self.duty.global(), None, &["rust/crates/fleetd-seats"]).or_else(|| self.route(seat).0.first().map(|(who, _)| who.clone()))
    }

    fn tell_keeper(&self, key: &str, seat: &str, text: &str) -> String {
        send(self.bind.tell.as_ref(), self.keeper(seat), key, text)
    }

    /// How long a held second proof counts toward "hung at the same time" (two proof windows, or confirm + proof).
    fn hang_window_s(&self) -> f64 {
        let proof = self.settings.hang_restart.proof_s.max(1.0);
        proof + proof.max(self.settings.hang.confirm_s)
    }

    /// Other seats whose second proof held within the last hang window (a seat whose own counters moved does not count).
    fn proven_hung_others(&self, seat: &str, now: f64) -> Vec<String> {
        let window = self.hang_window_s();
        self.proving
            .iter()
            .filter(|(other, p)| other.as_str() != seat && !p.working && p.proved_at.is_some_and(|at| now - at <= window))
            .map(|(other, _)| other.clone())
            .collect()
    }

    /// Why `seat`, whose sensor says hung, is told of and not restarted; None restarts it once the proof holds.
    fn hang_refused(&self, seat: &str, record: &Map<String, Value>, proc: &Path, born: u64, transcript: &Path, now: f64) -> Option<String> {
        match hangrestart::last_restart(self.duty.state_root(), seat) {
            Err(why) => return Some(why),
            Ok(Some(at)) if now - at < self.settings.hang_restart.again_s => return Some(format!("fleet restarted it as hung at {}, so a second hang is a person's to read", clock_hm(at))),
            Ok(_) => {}
        }
        if self.settings.hang_restart.min_age_s > 0.0 {
            let Some(started) = crate::census::started_at(proc, born) else {
                return Some(format!("its start time did not read, so the minimum process age ({:.0}s) could not be checked", self.settings.hang_restart.min_age_s));
            };
            if now - started < self.settings.hang_restart.min_age_s {
                return Some(format!("it started {:.0}s ago, under the minimum process age ({:.0}s)", (now - started).max(0.0), self.settings.hang_restart.min_age_s));
            }
        }
        match seat_hold(self.duty.global(), seat, record, &self.settings.freeze_dir, now) {
            Ok(None) => {}
            Ok(Some(why)) => return Some(format!("it is held: {why}")),
            Err(why) => return Some(format!("whether it is held did not read ({why})")),
        }
        if let Some(why) = crate::wake::rest::stop_words(record) {
            return Some(format!("it was stopped on purpose ({why})"));
        }
        if crate::relaunchqueue::read(&self.duty.state_root().join("seats"), seat).is_some() {
            return Some("a restart of it is already queued".into());
        }
        if let Err(holder) = self.duty.hold_relaunch(seat, "seat-health (hung)") {
            return Some(format!("a restart {holder} asked is under way"));
        }
        hangrestart::person_typed_since(transcript, now - self.settings.hang_restart.person_s)
            .then(|| format!("a person's turn was typed in it in the last {}s, or its conversation did not read", self.settings.hang_restart.person_s))
    }

    /// The remedy of the hang sensor (crate::hangrestart): a second proof over 60 s, the guards, then the end
    /// of exactly that process and the ordinary resume, on a thread of its own so the clock is not held.
    // writes: fleet's own
    fn hung(&mut self, b: &Breach, seat: &str, since: i64) -> Answer {
        let (now, at) = (wall_at(self.bind.wall.as_ref(), SystemTime::now()), since as f64 / 1e6);
        let window = self.hang_window_s();
        self.proving.retain(|other, p| other == seat || now - p.proved_at.unwrap_or(p.seen.at) <= window);
        let after = fleetd_infra::time::safe_duration_secs(self.settings.hang_restart.proof_s.max(1.0));
        let (key, hung) = (format!("bones/{}", b.id), format!("[fleet seat-health] @{seat} hung at {}", clock_hm(at)));
        let not = |why: &str| format!("{hung} and was NOT restarted: {why}. `fleet seat resume {seat}` takes its conversation up once its process is ended.");
        // Its end and resume may still run, or have left it standing: an abort is proven again, never the last word.
        let mut kept = None;
        if let Some(act) = self.acts.get(seat) {
            match &*hold(&act.left) {
                Left::Running => return Answer::Retry { why: format!("{seat} is proven hung: its end and resume run"), after },
                Left::Over if act.since == since => return Answer::Done(format!("{seat} was proven hung: its end and resume are over")),
                Left::Aborted(path) if act.since == since => kept = path.clone().map(|path| ((act.pid, act.born), path)),
                _ => {}
            }
        }
        // One whose last look found it at work and whose process then ends was never hung: no row about it either.
        let worked = self.proving.get(seat).is_some_and(|p| p.since == since && p.working);
        let record = self.duty.register().get_map(seat).ok().flatten().unwrap_or_default();
        let census = self.bind.census.as_ref().map_or_else(|| self.duty.walk_census(), |read| read());
        let proc = self.bind.proc.clone().unwrap_or_else(|| self.duty.proc_root().to_path_buf());
        let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let found = own_row(&record, &census, seat).and_then(|row| {
            let session = row.session.as_deref().or_else(|| text("session"))?;
            let transcript = ["config_home", "launched_home"].into_iter().filter_map(text).find_map(|home| crate::facts::newest_transcript(home, session))?;
            Some((i64::from(row.pid), row.starttime, session.to_owned(), transcript))
        });
        let Some((pid, born, session, transcript)) = found else {
            self.proving.remove(seat);
            if worked {
                return Answer::Done(format!("not restarted: {seat} was at work, and its process is gone"));
            }
            return Answer::Done(self.tell_keeper(&key, seat, &not("its process and conversation file did not both read")));
        };
        let seen = match hangrestart::look(&proc, pid, born, &transcript, now) {
            Ok(seen) => seen,
            Err(why) => {
                self.proving.remove(seat);
                if worked {
                    return Answer::Done(format!("not restarted: {seat} was at work, and {why}"));
                }
                return Answer::Done(self.tell_keeper(&key, seat, &not(&why)));
            }
        };
        let prior = self.proving.remove(seat).filter(|p| p.since == since && (p.seen.pid, p.seen.born) == (pid, born));
        let Some(prior) = prior else {
            self.proving.insert(seat.to_owned(), Proving { since, seen, proved_at: None, first_proved_at: None, working: false, told: false });
            return Answer::Retry { why: format!("{seat}'s second proof that it is hung runs"), after };
        };
        if now - prior.seen.at < self.settings.hang_restart.proof_s {
            let left = fleetd_infra::time::safe_duration_secs((prior.seen.at + self.settings.hang_restart.proof_s - now).max(0.1));
            self.proving.insert(seat.to_owned(), prior);
            return Answer::Retry { why: format!("{seat}'s second proof that it is hung runs"), after: left };
        }
        if let Some(works) = hangrestart::moved(&prior.seen, &seen, self.settings.hang.cpu_share, self.settings.hang.min_sleeps_per_s) {
            // It works, so it was never hung: no row.
            self.proving.insert(seat.to_owned(), Proving { since, seen, proved_at: None, first_proved_at: None, working: true, told: prior.told });
            return Answer::Retry { why: format!("{seat} is not restarted: {works}"), after };
        }
        // The guards speak of a proven hang only: before the proof, a program at work would be called hung in their row.
        if let Some(why) = self.hang_refused(seat, &record, &proc, born, &transcript, now) {
            return Answer::Done(self.tell_keeper(&key, seat, &not(&why)));
        }
        let first_proved = prior.first_proved_at.unwrap_or(now);
        let others = self.proven_hung_others(seat, now);
        if !others.is_empty() {
            let why = format!("{} hung at the same time, so the machine is the likelier cause", others.join(", "));
            if !prior.told {
                // One row for all of them: each named one is told with it.
                let mut all = others.clone();
                all.push(seat.to_owned());
                all.sort();
                let names = all.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(" and ");
                self.tell_keeper(&format!("{key}/same-time"), seat, &format!("[fleet seat-health] {names} hung at {} and were NOT restarted: they hung at the same time, so the machine is the likelier cause. `fleet seat resume <seat>` takes each conversation up once its process is ended.", clock_hm(at)));
                for other in &others {
                    if let Some(p) = self.proving.get_mut(other) {
                        p.told = true;
                    }
                }
            }
            self.proving.insert(seat.to_owned(), Proving {
                since,
                seen,
                proved_at: Some(now),
                first_proved_at: Some(first_proved),
                working: false,
                told: true,
            });
            return Answer::Retry { why: format!("{seat} is not restarted: {why}"), after };
        }
        let wait_cap = first_proved + self.settings.hang_restart.proof_s.max(1.0) + 1.0;
        if now < wait_cap {
            let pending_due = self.proving.iter()
                .filter(|(other, p)| other.as_str() != seat && !p.working && p.proved_at.is_none())
                .map(|(_, p)| p.seen.at + self.settings.hang_restart.proof_s)
                .min_by(f64::total_cmp);
            let wait_s = if let Some(due) = pending_due {
                Some((due - now).clamp(0.1, (wait_cap - now).max(0.1)))
            } else if prior.first_proved_at.is_none()
                && hold(&self.state).seats.iter().any(|(other, held)| other != seat && held.contains_key("hang") && !self.proving.contains_key(other))
            {
                Some(0.2_f64.min((wait_cap - now).max(0.1)))
            } else {
                None
            };
            if let Some(wait_s) = wait_s {
                self.proving.insert(seat.to_owned(), Proving {
                    since,
                    seen: prior.seen,
                    proved_at: Some(now),
                    first_proved_at: Some(first_proved),
                    working: false,
                    told: prior.told,
                });
                return Answer::Retry {
                    why: format!("{seat} waits for another firing hang proof"),
                    after: fleetd_infra::time::safe_duration_secs(wait_s),
                };
            }
        }
        // A hung process finishes no helper: listed on purpose, never waited for; its next start names them from files (duty/start.rs).
        let cut = self.duty.helpers_running_with_census(&record, &census).map_or_else(|| "an unknown number of".to_owned(), |n| n.to_string());
        let mut before: Vec<(i32, u64)> = census.rows.iter()
            .filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat))
            .map(|r| (r.pid, r.starttime))
            .collect();
        if !before.contains(&(pid as i32, born)) {
            before.push((pid as i32, born));
        }
        let intent_args = if text("session").is_some() {
            vec![seat.to_owned()]
        } else {
            vec![seat.to_owned(), "--session".to_owned(), session.clone()]
        };
        let (duty, seat_owned, wall) = (Arc::clone(&self.duty), seat.to_owned(), self.bind.wall.clone());
        let (tell, resume, who) = (self.bind.tell.clone(), self.bind.resume.clone(), self.keeper(seat));
        let limits = (self.settings.hang.cpu_share, self.settings.hang.min_sleeps_per_s);
        let left = Arc::new(Mutex::new(Left::Running));
        let came = Arc::clone(&left);
        let mut evidence_kept = kept.filter(|(process, _)| *process == (pid, born)).map(|(_, path)| path);
        let (owed_key, owed_hung) = (key.clone(), hung.clone());
        let door_record = record.clone();
        let act = move || {
            let seat = seat_owned.as_str();
            let records_dir = duty.state_root().join("seats");
            // A program that turns out to work is left without a word; anything else that stops the end is told.
            let works = std::cell::Cell::new(false);
            let ended = duty.hold_relaunch(seat, "seat-health (hung)").map_err(|holder| format!("a restart {holder} asked is under way")).and_then(|_held| {
                // Verify the full proof BEFORE gdb ptraces the process, so a resumed process is never frozen.
                let before_evidence = hangrestart::look(&proc, pid, born, &transcript, wall_at(wall.as_ref(), SystemTime::now()))?;
                if let Some(why) = hangrestart::moved(&prior.seen, &before_evidence, limits.0, limits.1) {
                    works.set(true);
                    return Err(why);
                }
                let evidence = match evidence_kept.clone() {
                    Some(path) => path,
                    None => hangrestart::keep_evidence(&duty.state_root().join("hang-evidence"), seat, &proc, &before_evidence, at)?,
                };
                evidence_kept = Some(evidence.clone());
                let still_after_evidence = || {
                    let last = hangrestart::look(&proc, pid, born, &transcript, wall_at(wall.as_ref(), SystemTime::now()))?;
                    hangrestart::moved_after_evidence(&prior.seen, &before_evidence, &last, limits.1).map_or(Ok(()), |why| {
                        works.set(true);
                        Err(why)
                    })
                };
                let commands = hangrestart::describe_below(&before_evidence.below);
                let owed = hangrestart::Owed {
                    at: wall_at(wall.as_ref(), SystemTime::now()),
                    old: (pid as i32, born),
                    server: std::process::id(),
                    who: who.clone(),
                    key: owed_key.clone(),
                    hung: owed_hung.clone(),
                    tail: format!("{cut} helpers were cut{commands}. Evidence: {}", evidence.display()),
                };
                if let Err(why) = hangrestart::owe(duty.state_root(), seat, Some(&owed)) {
                    crate::wake::relaunch::append_log(&records_dir, seat, &format!("seat-health: the row about its restart is not kept ({why}); if this fleetd stops now, the keeper is not told"));
                }
                // Write the relaunch intent before ending the hung process so a server replacement between
                // end_one and resume never leaves the seat down (wake::relaunch::replay_lost).
                let intent = crate::wake::relaunch::write_intent(
                    &records_dir,
                    seat,
                    &intent_args,
                    "seat-health (hung)",
                    true,
                    &crate::wake::relaunch::current_resident(duty.proc_root()),
                ).ok();
                let was = crate::duty::door_ending(duty.as_ref(), seat, &door_record, "seat-health (hung)");
                if let Err(why) = crate::relaunchstop::end_one(&proc, pid as i32, born, &still_after_evidence) {
                    // Its process runs on, so the record that stood before stands again.
                    crate::duty::door_kept(duty.as_ref(), seat, was);
                    if let Some(p) = &intent { let _ = std::fs::remove_file(p); }
                    let _ = hangrestart::owe(duty.state_root(), seat, None);
                    return Err(why);
                }
                let ended_at = wall_at(wall.as_ref(), SystemTime::now());
                let note_err = hangrestart::note_restart(duty.state_root(), seat, ended_at).err();
                crate::wake::relaunch::append_log(&records_dir, seat, &format!("seat-health: ended hung pid {pid}; evidence {}", evidence.display()));
                Ok((owed, note_err, intent))
            });
            let text = match ended {
                Err(why) => {
                    if !works.get() {
                        send(tell.as_ref(), who, &format!("{key}/late"), &format!("{hung} and was NOT restarted yet: {why}; fleet looks again while its sensor fires."));
                    }
                    *hold(&came) = Left::Aborted(evidence_kept);
                    return;
                }
                Ok((owed, note_err, intent)) => {
                    let note = note_err.map_or_else(String::new, |e| format!(" (restart record not saved: {e})"));
                    let resumed = match resume.as_ref() {
                        None => Err("no resume is bound here".to_owned()),
                        Some(r) => {
                            if let Some(p) = &intent {
                                let opening = crate::wake::relaunch::Opening {
                                    at: crate::record::now_epoch(),
                                    session: Some(session.clone()),
                                    before: before.clone(),
                                    carried: false,
                                    typed_turn: None,
                                    release_commit: crate::duty::settings::launch_release_commit(duty.global(), seat),
                                };
                                if let Err(why) = crate::wake::relaunch::stamp_opening(p, &opening) {
                                    crate::wake::relaunch::append_log(&records_dir, seat, &format!("its intent does not say that its new window opens ({why}); if this fleetd stops now, the next one may open a second"));
                                }
                            }
                            r(seat)
                        }
                    };
                    if let Some(p) = &intent { let _ = std::fs::remove_file(p); }
                    match resumed {
                        Ok(_) => format!("{}{note}", owed.row(&clock_hm(wall_at(wall.as_ref(), SystemTime::now())))),
                        Err(why) => format!("{hung} and its process was ended, but it did NOT start again: {why}. Run `fleet seat resume {seat}`. {}{note}", owed.tail),
                    }
                }
            };
            send(tell.as_ref(), who, &key, &text);
            let _ = hangrestart::owe(duty.state_root(), seat, None);
            *hold(&came) = Left::Over;
        };
        match std::thread::Builder::new().name("hang-restart".into()).spawn(act) {
            Ok(_) => {
                self.acts.insert(seat.to_owned(), Act { since, pid, born, left });
                Answer::Retry { why: format!("{seat} is proven hung: its end and resume started"), after }
            }
            Err(e) => Answer::Done(format!("{seat} is proven hung and nothing was ended: no thread for it ({e})")),
        }
    }

    /// THE QUESTION IS FLEET'S TO ANSWER FIRST while `autoswitch.account_copy_auto_send` is on: how long after its
    /// first sight the page waits for the pass, two of its 300 s periods, so that a pass that is dead or skips never
    /// keeps it silent. None: off, no wait.
    fn pass_answers_s(&self) -> Option<f64> {
        const AUTOSWITCH_EVERY_S: f64 = 300.0;
        let hs = crate::duty::DutyHostSettings { global: self.duty.global(), state_root: self.duty.state_root() };
        let on = crate::host::Settings::get(&hs, crate::harnesskeys::ACCOUNT_COPY_KEY).is_ok_and(|on| on == true);
        on.then_some(2.0 * AUTOSWITCH_EVERY_S)
    }

    fn pass_state(&self) -> PathBuf {
        self.duty.global().join(".state").join("autoswitch.json")
    }

    /// The owner's phone page for `seat`, whose lead and front are itself or nobody: the autoswitch pass's own words and title.
    fn phone_owner(&self, seat: &str) -> Result<(), String> {
        let (title, body) = accountpage::phone_alarm_target(seat, false);
        let phone = self.bind.phone.as_ref().ok_or("no phone door is bound here")?;
        phone(&title, &body).map(|_| ())
    }

    /// What a pane at Claude Code's account question needs pressed, when `reading` or the pane's own rows say it stands at one
    /// (crate::accountpage), and which question that is. The autoswitch pass proves whose the conversation is; this sensor does
    /// not, and says so.
    fn account_question_press(&self, seat: &str, reading: &str) -> Option<(String, Value)> {
        let (last_rows, pages) = account_pages(&self.duty);
        let record = self.duty.register().get_map(seat).ok().flatten().unwrap_or_default();
        let shown = self.bind.pane.as_ref().and_then(|p| p(seat, &record, false).0).and_then(|tail| accountpage::read(&tail, last_rows, &pages));
        let (copy, go_on) = pages.pick_texts(shown.as_ref().map(|q| q.email.as_str()))?;
        let choice = match &shown {
            Some(q) if q.page == accountpage::Page::Confirm => format!("\"{go_on}\" (it copies the session to {})", q.email),
            Some(_) => format!("\"{copy}\", then \"{go_on}\""),
            None => match pages.reading_page(reading)? {
                accountpage::Page::Confirm => format!("\"{go_on}\""),
                accountpage::Page::Choose => format!("\"{copy}\", then \"{go_on}\""),
            },
        };
        let (first_at, _) = pages.cursor_starts();
        let id = accountpage::question_id(&record, shown.as_ref().map(|q| q.email.as_str()));
        Some((format!("A person decides; the exact choice its pane needs to go on: {choice}. Move the cursor there before Enter: the first page starts on \"{first_at}\". \
Choose it only if this conversation may be shared with that account; this sensor did not check that (.state/autoswitch.log says why fleet did not press it)."), id))
    }

    /// The same row to the seat that fronts the owner (`console.voice_front_lead`), beside the rescuer or lead: a lead
    /// can be the stopped seat itself, or not see it. Nothing when none is named, or it is the stopped seat or already
    /// told.
    fn deliver_front(&self, b: &Breach, seat: &str, text: impl FnOnce(&str) -> String) -> String {
        let hs = crate::duty::DutyHostSettings { global: self.duty.global(), state_root: self.duty.state_root() };
        let front = crate::host::Settings::text(&hs, accountpage::FRONT_KEY).unwrap_or_default();
        let route = self.route(seat);
        let Some(front) = accountpage::front_target(&front, seat, route.0.first().map(|(who, _)| who.as_str())) else {
            return String::new();
        };
        if let Some(why) = self.bind.blocked.as_ref().and_then(|blocked| blocked(front)) {
            return format!("; {} @{front} {why}", accountpage::FRONT_KEY);
        }
        match self.bind.tell.as_ref().map_or(Err("no chat door is bound here".to_owned()), |t| t(front, &put_to(front, seat, text(accountpage::FRONT_KEY)), &format!("bones/{}/front", b.id))) {
            Ok(()) => format!("; paged @{front} ({})", accountpage::FRONT_KEY),
            Err(err) => format!("; page undelivered to @{front} ({}): {err}", accountpage::FRONT_KEY),
        }
    }
}

/// Mount the `seat-health` projection, its Tick, its page subscription and its remedy on `bones`, all duty 2's: the
/// projection first, so a `fleet q seat-health` before the Tick's first pass answers from an empty fold.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, mut bind: Bindings) -> Result<(), String> {
    let settings = Settings::read(bones, &duty, &bind);
    let state = Arc::new(Mutex::new(SeatHealthState::default()));
    let pane_cache = bind.pane.is_none().then(|| HealthPaneCache::new(Arc::clone(&duty), settings.pane_tail_lines));
    let crash = Arc::new(Mutex::new(CrashWatch::default()));
    let asked = Arc::new(Mutex::new(None));
    let fold = bind.api_fold.clone().unwrap_or_else(|| {
        Arc::new(Mutex::new(ApiFold::new(duty.global(), settings.window_s, settings.checkpoint_every_s)))
    });
    let (hosts, lines, wall) = (Arc::clone(&duty), settings.pane_tail_lines, bind.wall.clone());
    bind.pane.get_or_insert_with(|| Arc::new(move |_seat: &str, record: &Map<String, Value>, fresh: bool| {
        hosts.pane_tail(record, lines, wall_at(wall.as_ref(), SystemTime::now()), fresh)
    }));
    let programs = Arc::clone(&duty);
    bind.blocked.get_or_insert_with(|| Arc::new(move |name: &str| match programs.programs(&[name.to_owned()]).remove(name) {
        Some(Ok(word)) if word == crate::state::RUNNING => None,
        Some(Ok(word)) if word == crate::state::NOT_RUNNING => Some("has no running process".to_owned()),
        _ => Some("has no confirmed running process".to_owned()),
    }));
    let resumer = Arc::clone(&duty);
    bind.resume.get_or_insert_with(|| Arc::new(move |seat: &str| resumer.boot_resume_as_kernel(seat)));
    let typer = Arc::clone(&duty);
    bind.waker.get_or_insert_with(|| Arc::new(move |seat: &str, line: &str, key: &str, now: f64| typer.resume_wall_turn(seat, line, key, now)));
    bones.project(PROJECTION, DUTY, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: false,
        doc: DOC.to_owned(),
        body: Box::new(Projection { state: Arc::clone(&state), crash: Arc::clone(&crash), wall: bind.wall.clone() }),
    })?;
    duty.hold_health(Held { state: Arc::clone(&state), crash: Arc::clone(&crash), asked: Arc::clone(&asked), fold: Some(Arc::clone(&fold)), wall: bind.wall.clone(), chosen: Mutex::default(), choosing: Mutex::default() });
    let pager = Mutex::new(Pager {
        state: Arc::clone(&state),
        fold: Arc::clone(&fold),
        duty: Arc::clone(&duty),
        settings: settings.clone(),
        live: bones.live(),
        bind: bind.clone(),
        continued: BTreeMap::new(),
        walled_told: BTreeSet::new(),
        api_held: BTreeMap::new(),
        proving: BTreeMap::new(),
        acts: BTreeMap::new(),
    });
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| hold(&pager).page(b)))?;
    bones.mount(SUB, Mount {
        inputs: vec![Input::Job(TICK.into())],
        due_in: None,
        at_start: false,
        doc: "each firing seat-health episode opens seat-health/<seat>/<sensor>@<since> on the seat".to_owned(),
        body: Box::new(Page { state: Arc::clone(&state), opener: bones.opener(), wall: bind.wall.clone() }),
    })?;
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "every seat's seat-health sensors, each `bones.seathealth.look_s`".to_owned(),
        body: Box::new(Tick {
            owner_names: crate::wake::rest::owner_names(duty.global()),
            duty,
            fold,
            state,
            settings,
            settings_gen: 1,
            last_live_settings: None,
            last_file_settings: None,
            pane_settings_cache: BTreeMap::new(),
            open_rows_cache: None,
            bind,
            pane: PaneWatch::default(),
            hang: HangWatch::default(),
            write: WriteWatch::default(),
            doubled: BTreeMap::new(),
            misplaced: None,
            rested_look: BTreeMap::new(),
            read_cache: HealthReadCache::default(),
            pane_cache,
            crash,
            orca_since: None,
            orca_started_at: None,
            asked,
        }),
    })
}

/// THE MASS-CRASH ROW: K seats first read Crashed inside the window raise it once; K-1 do not; seats already
/// Crashed when the watch began never count; it falls when its seats come back and rises again on a new crash.
#[cfg(test)]
mod crash_watch_tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn k_seats_crashing_together_raise_one_row_and_k_minus_one_raise_none() {
        let (k, window) = (3, 300.0);
        let mut quiet = CrashWatch::default();
        assert_eq!(quiet.observe(&set(&[]), &BTreeSet::new(), true, 0.0, k, window, None), None);
        assert_eq!(quiet.observe(&set(&["a", "b"]), &BTreeSet::new(), true, 60.0, k, window, None), None, "K-1 crashed seats raise nothing");
        assert!(quiet.lines().is_empty());

        let mut watch = CrashWatch::default();
        assert_eq!(watch.observe(&set(&[]), &BTreeSet::new(), true, 0.0, k, window, None), None);
        let rose = watch.observe(&set(&["a", "b", "c"]), &BTreeSet::new(), true, 60.0, k, window, None).expect("K crashed seats raise the row");
        assert_eq!(rose, (60.0, set(&["a", "b", "c"])));
        assert!(watch.lines()[0].contains("MASS CRASH: 3 seat(s)"), "{:?}", watch.lines());
        assert_eq!(watch.observe(&set(&["a", "b", "c"]), &BTreeSet::new(), true, 120.0, k, window, None), None, "risen once, never again while it is up");
        assert_eq!(watch.observe(&set(&["c"]), &BTreeSet::new(), true, 180.0, k, window, None), None);
        assert!(watch.lines()[0].contains("1 still Crashed"), "{:?}", watch.lines());
        assert_eq!(watch.observe(&set(&[]), &BTreeSet::new(), true, 240.0, k, window, None), None);
        assert!(watch.lines().is_empty(), "every seat back: the row falls");
        assert!(watch.observe(&set(&["a", "b", "d"]), &BTreeSet::new(), true, 900.0, k, window, None).is_some(), "a new crash rises again");
    }

    /// NEON 87AADD43 #3: two seats dead before the watch began, a pass whose census is incomplete (the tick then observes
    /// nothing) or whose verdicts do not read, then the same two read dead again: no rise.
    #[test]
    fn an_unread_pass_between_two_reads_of_the_same_dead_seats_raises_nothing() {
        let none = BTreeSet::new();
        let mut watch = CrashWatch::default();
        assert_eq!(watch.observe(&set(&["a", "b"]), &none, true, 0.0, 2, 300.0, None), None, "dead before the watch: no onset");
        // An incomplete census reads neither seat dead (its verdicts are unproved), and observes nothing.
        assert_eq!(watch.observe(&none, &none, false, 60.0, 2, 300.0, None), None);
        assert_eq!(watch.observe(&set(&["a", "b"]), &none, true, 120.0, 2, 300.0, None), None, "complete, incomplete, complete: no rise");
        // A pass whose verdicts for both did not read keeps their onsets.
        assert_eq!(watch.observe(&none, &set(&["a", "b"]), true, 180.0, 2, 300.0, None), None);
        assert_eq!(watch.observe(&set(&["a", "b"]), &none, true, 240.0, 2, 300.0, None), None, "an unread pass is no crash");
        // Without the unread set the same sequence was the false rise neon measured.
        let mut forgetful = CrashWatch::default();
        assert_eq!(forgetful.observe(&set(&["a", "b"]), &none, true, 0.0, 2, 300.0, None), None);
        assert_eq!(forgetful.observe(&none, &none, true, 60.0, 2, 300.0, None), None);
        assert!(forgetful.observe(&set(&["a", "b"]), &none, true, 120.0, 2, 300.0, None).is_some(), "the shape the guard exists for");
    }

    /// NEON HOLD 13-12 #4: a second wave that crashes while the row is up (the waker's settle: the first wave still reads
    /// Crashed) joins the row and is raised to the waker, even one seat; it read nothing until the first wave came back.
    #[test]
    fn a_second_wave_while_the_row_is_up_joins_it_and_is_raised() {
        let none = BTreeSet::new();
        let mut watch = CrashWatch::default();
        assert_eq!(watch.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert!(watch.observe(&set(&["a", "b", "c"]), &none, true, 60.0, 3, 300.0, None).is_some(), "the first wave rises");
        let joined = watch.observe(&set(&["a", "b", "c", "d", "e"]), &none, true, 120.0, 3, 300.0, None);
        assert_eq!(joined, Some((120.0, set(&["d", "e"]))), "the second wave joins the row and reaches the waker");
        assert!(watch.lines()[0].contains("MASS CRASH: 5 seat(s)"), "{:?}", watch.lines());
        assert_eq!(watch.observe(&set(&["a", "b", "c", "d", "e"]), &none, true, 180.0, 3, 300.0, None), None, "each wave is raised once");
        assert_eq!(watch.observe(&set(&["a", "b", "c", "d", "e", "f"]), &none, true, 240.0, 3, 300.0, None), Some((240.0, set(&["f"]))), "one more seat joins too");
    }

    #[test]
    fn past_the_episodes_window_a_single_crash_does_not_join_and_a_new_mass_crash_opens_its_own() {
        let none = BTreeSet::new();
        let mut watch = CrashWatch::default();
        assert_eq!(watch.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert_eq!(watch.observe(&set(&["a", "b", "c"]), &none, true, 60.0, 3, 300.0, None), Some((60.0, set(&["a", "b", "c"]))));
        assert_eq!(watch.observe(&set(&["a", "b", "c", "d"]), &none, true, 120.0, 3, 300.0, None), Some((120.0, set(&["d"]))));
        // a, b, d recover; c stays Crashed past the episode's window.
        assert_eq!(watch.observe(&set(&["c"]), &none, true, 180.0, 3, 300.0, None), None);
        // Past the window, one unrelated seat crashing must NOT join the stale episode or bypass mass_crash_min.
        assert_eq!(watch.observe(&set(&["c", "x"]), &none, true, 600.0, 3, 300.0, None), None, "one seat crashing past the window is no mass crash");
        // A genuine new mass crash (>= min) past the window opens a new episode without re-counting stale c.
        assert_eq!(watch.observe(&set(&["c", "x", "y", "z"]), &none, true, 660.0, 3, 300.0, None), Some((600.0, set(&["x", "y", "z"]))), "new mass crash past the old window rises");
        assert!(watch.lines()[0].contains("MASS CRASH: 3 seat(s)"), "{:?}", watch.lines());

        // Waves that joined inside the window must not double-fire once the clock steps past the episode's window end.
        let mut no_repeat = CrashWatch::default();
        assert_eq!(no_repeat.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert!(no_repeat.observe(&set(&["a", "b", "c"]), &none, true, 60.0, 3, 300.0, None).is_some());
        assert_eq!(no_repeat.observe(&set(&["a", "b", "c", "d", "e"]), &none, true, 120.0, 3, 300.0, None), Some((120.0, set(&["d", "e"]))));
        assert_eq!(no_repeat.observe(&set(&["a", "b", "c", "d", "e", "f"]), &none, true, 240.0, 3, 300.0, None), Some((240.0, set(&["f"]))));
        assert_eq!(no_repeat.observe(&set(&["a", "b", "c", "d", "e", "f"]), &none, true, 361.0, 3, 300.0, None), None, "already-raised waves must not re-fire after window end");

        // An early lone crash whose onset pulled `since` earlier must not truncate the join window after the episode rises.
        let mut late_rise = CrashWatch::default();
        assert_eq!(late_rise.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert_eq!(late_rise.observe(&set(&["a"]), &none, true, 10.0, 3, 300.0, None), None);
        assert_eq!(late_rise.observe(&set(&["a", "b", "c"]), &none, true, 300.0, 3, 300.0, None), Some((10.0, set(&["a", "b", "c"]))));
        assert_eq!(late_rise.observe(&set(&["a", "b", "c", "d"]), &none, true, 330.0, 3, 300.0, None), Some((330.0, set(&["d"]))), "second wave 30s after rise joins");
    }

    #[test]
    fn seats_already_crashed_at_the_first_pass_and_crashes_spread_past_the_window_count_toward_none() {
        let mut restarted = CrashWatch::default();
        assert_eq!(restarted.observe(&set(&["a", "b", "c"]), &BTreeSet::new(), true, 0.0, 3, 300.0, None), None, "a restarted fleetd is no crash");
        assert_eq!(restarted.observe(&set(&["a", "b", "c", "d"]), &BTreeSet::new(), true, 60.0, 3, 300.0, None), None, "one new crash beside old ones");

        let mut spread = CrashWatch::default();
        assert_eq!(spread.observe(&set(&[]), &BTreeSet::new(), true, 0.0, 3, 300.0, None), None);
        assert_eq!(spread.observe(&set(&["a"]), &BTreeSet::new(), true, 10.0, 3, 300.0, None), None);
        assert_eq!(spread.observe(&set(&["a", "b"]), &BTreeSet::new(), true, 400.0, 3, 300.0, None), None);
        assert_eq!(spread.observe(&set(&["a", "b", "c"]), &BTreeSet::new(), true, 800.0, 3, 300.0, None), None, "three crashes 400 s apart are not one crash");
        assert_eq!(CrashWatch::default().observe(&set(&["a", "b", "c"]), &BTreeSet::new(), true, 0.0, 0, 300.0, None), None, "0 turns the read off");
    }

    // danger: reached-people: a seat killed by an Orca restart stays dead when runtime.json rewrites in place, crashes land off-tick, or an old episode still has a stale seat.
    #[test]
    fn orca_start_raises_below_min_across_timing_edges_and_stale_episodes() {
        let none = BTreeSet::new();
        // (1) In-place File::create + set_modified keeps (dev, ino) identical while moving mtime/ctime.
        let dir = std::env::temp_dir().join(format!("g5-orca-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rt = dir.join("orca-runtime.json");
        let f = std::fs::File::create(&rt).unwrap();
        f.set_modified(SystemTime::now() - std::time::Duration::from_secs(7200)).unwrap();
        let rt_s = rt.to_string_lossy().into_owned();
        let mut seen = None;
        assert!(!orca_started(&rt_s, &mut seen), "first sight seeds stamp");
        assert!(!orca_started(&rt_s, &mut seen), "unchanged file does not fire");
        let f2 = std::fs::File::create(&rt).unwrap();
        f2.set_modified(SystemTime::now()).unwrap();
        assert!(orca_started(&rt_s, &mut seen), "in-place rewrite with new mtime must fire");
        assert!(!orca_started(&rt_s, &mut seen), "second look at same stamp stays quiet");
        let _ = std::fs::remove_dir_all(&dir);

        // (2a) Crash arrives a tick AFTER Orca wrote runtime.json (or after an incomplete census pass).
        let mut after = CrashWatch::default();
        assert_eq!(after.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert_eq!(after.observe(&set(&[]), &none, true, 100.0, 3, 300.0, Some((100.0, 15.0))), None);
        assert_eq!(after.observe(&set(&["a"]), &none, false, 101.0, 3, 300.0, Some((100.0, 15.0))), None);
        assert_eq!(after.observe(&set(&["a"]), &none, true, 103.0, 3, 300.0, Some((100.0, 15.0))), Some((103.0, set(&["a"]))));
        // Recovers and later crashes again without a new Orca start: must NOT re-raise for the same Orca start.
        assert_eq!(after.observe(&set(&[]), &none, true, 110.0, 3, 300.0, Some((100.0, 15.0))), None);
        assert_eq!(after.observe(&set(&["a"]), &none, true, 120.0, 3, 300.0, Some((100.0, 15.0))), None);

        // (2b) Crash arrives 2s BEFORE Orca wrote runtime.json, while an unrelated crash 100s earlier stays silent.
        let mut before = CrashWatch::default();
        assert_eq!(before.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert_eq!(before.observe(&set(&["old"]), &none, true, 50.0, 3, 300.0, None), None);
        assert_eq!(before.observe(&set(&["old", "a"]), &none, true, 198.0, 3, 300.0, None), None);
        assert_eq!(before.observe(&set(&["old", "a"]), &none, true, 200.0, 3, 300.0, Some((200.0, 15.0))), Some((198.0, set(&["a"]))));

        // (3) Prior episode past its window with stale seat "c" still Crashed: a later Orca start raises fresh "x" alone.
        let mut stale = CrashWatch::default();
        assert_eq!(stale.observe(&set(&[]), &none, true, 0.0, 3, 300.0, None), None);
        assert_eq!(stale.observe(&set(&["a", "b", "c"]), &none, true, 60.0, 3, 300.0, None), Some((60.0, set(&["a", "b", "c"]))));
        assert_eq!(stale.observe(&set(&["c"]), &none, true, 180.0, 3, 300.0, None), None);
        assert_eq!(stale.observe(&set(&["c", "x"]), &none, true, 600.0, 3, 300.0, Some((600.0, 15.0))), Some((600.0, set(&["x"]))));
    }
}

#[cfg(test)]
mod two_windows_tests {
    use super::*;

    // danger: reached-people: a seat running twice and nobody told until a person sees it.
    #[test]
    fn a_seat_in_two_windows_is_told_to_its_lead_once() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-two-windows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"bones.seathealth.look_s": 1}"#).unwrap();
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let Value::Object(mut record) = json!({"seat": "two-seat", "harness": "vendor-cli", "cli": "devin", "handle": "pane-b"}) else { unreachable!() };
        crate::record::put_map(&reg, "two-seat", &mut record).unwrap();
        let window = |pid: i32, pane: &str| crate::census::Row {
            pid, ppid: 1, starttime: 50, comm: "devin".into(), kind: crate::census::Kind::Vendor, cli: "vendor",
            seat: Some("two-seat".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None,
            session_shared: false, harness_pid: None, cwd: None, pane: Some(pane.into()), leader: Some(pid), parent_pid: None,
            headless: false, child: false,
        };
        let mut census = crate::census::Census::default();
        census.rows.extend([window(888, "pane-a"), window(889, "pane-b")]);
        census.by_seat.insert("two-seat".into(), vec![888, 889]);
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        let tx = Mutex::new(tx);
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::new(SeatsDuty::new(&root, &root, None)), Bindings {
            pane: Some(Arc::new(|_seat, _r, _fresh| (None, Some("no screen here".to_owned())))),
            census: Some(Arc::new(move || census.clone())),
            blocked: Some(Arc::new(|_| None)),
            leads: Some(Arc::new(|_, _| vec![("the-lead".to_owned(), "its lead".to_owned())])),
            tell: Some(Arc::new(move |to: &str, text: &str, _key: &str| { let _ = hold(&tx).send((to.to_owned(), text.to_owned())); Ok(()) })),
            ..Bindings::default()
        }).unwrap();
        let told = rx.recv_timeout(Duration::from_secs(20));
        // Looks go on each second while both windows stand, and add no second row.
        let again = rx.recv_timeout(Duration::from_secs(4));
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        let (to, text) = told.expect("two live windows of one seat were told to nobody");
        assert_eq!(to, "the-lead");
        for says in ["[ACT] @the-lead: two-seat is broken", "pid 888 in pane pane-a", "pid 889 in pane pane-b", "its record names pane-b", "Fleet closed nothing"] {
            assert!(text.contains(says), "{says}: {text}");
        }
        assert!(again.is_err(), "told twice: {again:?}");
    }
}

#[cfg(test)]
mod healthtick_zero_clone_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn healthtick_pane_sensor_indexes_5000_borrowed_rows_without_cloning() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-healthtick-5k-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        for seat in ["owed-seat", "free-seat"] {
            let mut rec = Map::new();
            rec.insert("seat".into(), json!(seat));
            rec.insert("harness".into(), json!("claude"));
            crate::record::put_map(&reg, seat, &mut rec).unwrap();
        }
        let mut raw: BTreeMap<String, Arc<Map<String, Value>>> = BTreeMap::new();
        for i in 0..4_950usize {
            let Value::Object(m) = json!({"id": format!("task/closed-{i:04}"), "status": "closed"}) else { unreachable!() };
            raw.insert(format!("task/closed-{i:04}"), Arc::new(m));
        }
        for i in 0..50usize {
            let val = if i == 0 {
                json!({"id": "task/open-00", "status": "open", "refs": ["claimed:owed-seat"]})
            } else {
                json!({"id": format!("task/open-{i:02}"), "status": "open", "project": "alpha"})
            };
            let Value::Object(m) = val else { unreachable!() };
            let id = m["id"].as_str().unwrap().to_owned();
            raw.insert(id, Arc::new(m));
        }
        let shared = Arc::new(raw);
        let rows_arg = Arc::clone(&shared);
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        mount(&bones, duty, Bindings {
            pane: Some(Arc::new(|_seat, _r, _fresh| (Some("API Error: 400 {\"type\":\"error\"}".to_owned()), None))),
            tasks: Some(Arc::new(move || Ok(Arc::clone(&rows_arg)))),
            census: Some(Arc::new(crate::census::Census::default)),
            blocked: Some(Arc::new(|_| None)),
            ..Bindings::default()
        }).unwrap();
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl Body for FenceBody {
            fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
                let _ = self.0.send(());
                Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("healthtick-zero-clone-fence", DUTY, Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(TICK).is_none_or(|j| j.runs < 1) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "seat-health tick never ran");
            bones.ask("q:healthtick-zero-clone-fence").unwrap();
            frx.recv_timeout(left).expect("seat-health fence timed out");
        }
        let out = bones.cli(&["q".to_owned(), PROJECTION.to_owned()]).lines.join("\n");
        assert!(out.contains("owed-seat"), "owed-seat must fire on error screen: {out}");
        assert!(!out.contains("free-seat"), "free-seat has no owed rows and must not fire: {out}");
        assert_eq!(Arc::strong_count(&shared), 2, "tick must drop its transient Arc clone immediately");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn tick_handles_huge_look_s_without_duration_overflow_panic() {
        let root = std::env::temp_dir().join(format!("g5-w2-healthtick-dur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"bones.seathealth.enabled": false, "bones.seathealth.look_s": 1e30}"#,
        )
        .unwrap();
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        mount(&bones, duty, Bindings::default()).unwrap();
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl Body for FenceBody {
            fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
                let _ = self.0.send(());
                Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("healthtick-w2-fence", DUTY, Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bones.job(TICK).is_none_or(|j| j.runs < 1) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "seat-health tick never ran");
            bones.ask("q:healthtick-w2-fence").unwrap();
            frx.recv_timeout(left).expect("seat-health fence timed out");
        }
        let last = bones.job(TICK).and_then(|j| j.last).expect("tick ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            matches!(last.outcome, Outcome::Unchanged),
            "tick must not panic on huge look_s; got {:?}",
            last.outcome
        );
    }
}

#[cfg(test)]
mod account_question_page_tests {
    use super::*;

    /// TOOTH: Claude Code's account question, held still on a seat's pane past a minute, fires the pane sensor on the
    /// settings a fresh install reads (no settings file), so the seat-health page goes to its rescuer or lead within a
    /// minute and one sensor look. At five minutes the person at the pane answered it by hand before any page went.
    #[test]
    fn the_account_question_held_past_a_minute_fires_on_fresh_install_settings() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-account-question-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let bones = Bones::start(&root).unwrap();
        let duty = SeatsDuty::new(&root, &root, None);
        let pane = Settings::read(&bones, &duty, &Bindings::default()).pane;
        let screen = crate::cliprompt::tests::CLAUDE_ACCOUNT;
        let mut watch = crate::health::PaneWatch::default();
        let mut look = || (Some(screen.to_owned()), None);
        let mut owed = || (Some(true), None);
        let first = crate::health::pane_reading(&mut watch, "seat-x", 1000.0, &pane, &mut look, &mut owed, None, None);
        assert_eq!(first.firing, Some(false), "the question's first look starts the stretch: {first:?}");
        assert!(first.reading.as_deref().is_some_and(|r| r.contains("This session belongs to another account")),
            "the shipped table names the account question: {first:?}");
        let past = crate::health::pane_reading(&mut watch, "seat-x", 1061.0, &pane, &mut look, &mut owed, None, None);
        assert_eq!(past.firing, Some(true), "a pane on the account question past a minute fires: {past:?}");
        assert_eq!(past.since, Some(1000.0), "the episode opened at the first look: {past:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// THE WORKING PANE READ AS NO PROMPT. A narrow Devin pane draws no composer, no spinner and no grammar row the
/// pane reader knows, and a seat waiting on its subagent writes nothing to it for more than 10 minutes, so
/// "byte-identical and no prompt" read stuck. The seat's own hooks say whether a turn is running; a pane that only
/// fails to show its prompt is never paged while they do.
#[cfg(test)]
mod working_pane_tests {
    use super::*;

    #[test]
    fn the_sensor_switched_on_after_the_start_looks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = std::env::temp_dir().join(format!("healthtick-live-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let write = |on: bool| {
            std::fs::write(root.join("settings.json.new"), json!({"bones.seathealth.look_s": 1, "bones.seathealth.enabled": on}).to_string()).unwrap();
            std::fs::rename(root.join("settings.json.new"), root.join("settings.json")).unwrap();
        };
        write(false);
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let wall: WallFn = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            1000.0
        });
        mount(&bones, duty, Bindings { wall: Some(wall), ..Bindings::default() }).unwrap();
        bones.ask(TICK).unwrap();
        write(true);
        for _ in 0..600 {
            if reads.load(Ordering::SeqCst) > 0 { break; }
            std::thread::park_timeout(Duration::from_millis(25));
        }
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(reads.load(Ordering::SeqCst) > 0, "the sensor stayed off after the write");
    }

    const DEVIN_NARROW_SCREEN: &str = "[... 28\n(3\nrunning)\n↓\n";
    /// The same pane's output stream at that minute: its tool lines wrapped to 8-column fragments, no composer row.
    const DEVIN_NARROW_STREAM: &str = concat!(
        " ✓ bash…\n", " ✓ Hook…\n", " ✗ cd /…\n", " ✗ bash…\n", " ✓ Read…\n", " ✓ bash…\n", " ✓ Suba…\n", " ✓ Ran …\n", " ✓ Ran8…\n",
    );

    #[cfg(target_os = "linux")]
    fn hang_row(pid: i32, starttime: u64, seat: &str, sess: &str, pane: &str) -> crate::census::Row {
        crate::census::Row {
            pid, ppid: 1, starttime, comm: "claude".into(), kind: crate::census::Kind::Vendor, cli: "claude",
            seat: Some(seat.into()), home: None, session: Some(sess.into()), session_via: Some("harness"), attribution: "env", family_env: None,
            session_shared: false, harness_pid: None, cwd: None, pane: Some(pane.into()), leader: Some(pid), parent_pid: None,
            headless: false, child: false,
        }
    }

    /// A Tick over `root` whose pane is `tail` and whose seat owes one claimed row.
    // danger: lost-data: a program that works is ended, or a hung one stands until a person looks.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_hung_toy_agent_is_restarted_once_and_a_working_one_never() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let root = std::env::temp_dir().join(format!("g5-healthtick-hang-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("home/projects/p")).unwrap();
        std::fs::write(root.join("home/projects/p/made-up-session.jsonl"), "{}\n").unwrap();
        let helpers = root.join("home/projects/p/made-up-session/subagents");
        std::fs::create_dir_all(&helpers).unwrap();
        for id in ["b1111111111111111", "c2222222222222222"] {
            std::fs::write(helpers.join(format!("agent-{id}.meta.json")), r#"{"agentType": "builder", "description": "a lane", "model": "m-1"}"#).unwrap();
            std::fs::write(helpers.join(format!("agent-{id}.jsonl")), format!("{}\n", json!({"type": "user", "timestamp": crate::record::epoch_ts(crate::record::now_epoch()).unwrap(), "message": {"content": "THE BRIEF"}}))).unwrap();
        }
        std::fs::write(root.join("settings.json"), r#"{"bones.seathealth.look_s": 1}"#).unwrap();
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let Value::Object(mut record) = json!({"seat": "toy-seat", "harness": "claude", "handle": "pane-a", "session": "made-up-session", "config_home": root.join("home")}) else { unreachable!() };
        crate::record::put_map(&reg, "toy-seat", &mut record).unwrap();
        let spawn = |script: &str| std::process::Command::new("/bin/sh").args(["-c", script]).stdin(std::process::Stdio::null()).process_group(0).spawn().unwrap();
        let running: Arc<Mutex<i32>> = Arc::default();
        let (seen, proc) = (Arc::clone(&running), crate::census::RealProc::default());
        let census = move || {
            use crate::census::ProcFs;
            let pid = *hold(&seen);
            let mut census = crate::census::Census::default();
            if let Ok(Some(stat)) = proc.stat(pid) {
                census.rows.push(hang_row(pid, stat.starttime, "toy-seat", "made-up-session", "pane-a"));
                census.by_seat.insert("toy-seat".into(), vec![pid]);
            }
            census
        };
        let (tx, told) = std::sync::mpsc::channel::<String>();
        let (rtx, resumed) = std::sync::mpsc::channel::<String>();
        let (tx, rtx) = (Mutex::new(tx), Mutex::new(rtx));
        let mut first = spawn("sleep 300 & while :; do :; done");
        *hold(&running) = first.id() as i32;
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::new(SeatsDuty::new(&root, &root, None)), Bindings {
            pane: Some(Arc::new(|_seat, _r, _fresh| (None, Some("no screen here".to_owned())))),
            census: Some(Arc::new(census)),
            blocked: Some(Arc::new(|_| None)),
            hang_confirm_s: Some(1.0),
            hang_proof_s: Some(2.0),
            hang_cpu_share: Some(0.3), hang_min_sleeps_per_s: Some(30.0),
            hang_min_age_s: Some(0.0),
            leads: Some(Arc::new(|_, _| vec![("the-keeper".to_owned(), "its keeper".to_owned())])),
            tell: Some(Arc::new(move |_to: &str, text: &str, _key: &str| { let _ = hold(&tx).send(text.to_owned()); Ok(()) })),
            resume: Some(Arc::new(move |seat: &str| { let _ = hold(&rtx).send(seat.to_owned()); Ok(String::new()) })),
            ..Bindings::default()
        }).unwrap();
        let wait = Duration::from_secs(60);
        let restarted = told.recv_timeout(wait);
        let ended = first.try_wait().unwrap();
        // The resumed one hangs again, inside the hour.
        let mut second = spawn("while :; do :; done");
        *hold(&running) = second.id() as i32;
        let again = told.recv_timeout(wait);
        let second_alive = second.try_wait().unwrap().is_none();
        // Its record of a restart gone, one that spins and writes is looked at through a whole proof and left alone.
        std::fs::remove_file(root.join(".state/hang-restarts.json")).unwrap();
        let mut busy = spawn("while :; do echo >/dev/null; done");
        *hold(&running) = busy.id() as i32;
        let _ = fleetd_infra::proc::signal_group(second.id() as i32, fleetd_infra::proc::SIGKILL);
        crate::testwait::until("the working one is looked at through a proof", || {
            bones.held_obligations().into_iter().any(|(id, h)| id.contains("/hang@") && h.result.as_deref().is_some_and(|r| r.contains("its own io counters moved")))
        });
        let works: Vec<String> = told.try_iter().collect();
        let busy_alive = busy.try_wait().unwrap().is_none();
        bones.stop();
        for child in [&mut first, &mut second, &mut busy] {
            let _ = fleetd_infra::proc::signal_group(child.id() as i32, fleetd_infra::proc::SIGKILL);
            let _ = child.wait();
        }
        let evidence = std::fs::read_dir(root.join("hang-evidence")).map_or(0, |d| d.count());
        let door = crate::helperdoor::read(&root.join("seats"), "toy-seat").expect("the hung end wrote no door for its helpers");
        let named: Vec<&str> = door.helpers.iter().map(|h| h.id.as_str()).collect();
        let turn = crate::helperdoor::first_turn(&door, &root.join("seats")).expect("the door says nothing of its helpers");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(named, ["b1111111111111111", "c2222222222222222"], "{door:?}");
        for id in named { assert!(turn.contains(id), "{id} is not carried into the start: {turn}"); }
        let restarted = restarted.expect("a hung toy agent was told to nobody");
        for says in ["@toy-seat hung at ", ", restarted ", " helpers were cut", "command", "sleep"] {
            assert!(restarted.contains(says), "{says}: {restarted}");
        }
        assert_eq!(ended.and_then(|s| s.signal()), Some(fleetd_infra::proc::SIGTERM), "{restarted}");
        assert_eq!(resumed.try_iter().collect::<Vec<_>>(), ["toy-seat"]);
        assert_eq!(evidence, 1);
        let again = again.expect("a second hang was told to nobody");
        assert!(again.contains("NOT restarted: fleet restarted it as hung at") && second_alive, "{again}");
        assert!(works.is_empty() && busy_alive, "a program that works was never hung and gets no row: {works:?}");
    }

    // danger: lost-data: a young program loading a huge conversation is killed, a working wakeup still stamps the 1h lockout or runs gdb, or a retry notice drops the final restart notice via reused chat dedup key.
    #[cfg(target_os = "linux")]
    #[test]
    fn hang_restart_age_guard_dedup_keys_and_no_premature_note() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-hang-guards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("home/projects/p")).unwrap();
        std::fs::write(root.join("home/projects/p/s-1.jsonl"), "{}\n").unwrap();
        std::fs::write(proc.join("stat"), "cpu 0 0 0\nbtime 1000\n").unwrap();
        let write_proc = |pid: i32, born: u64, ticks: u64, io_bytes: u64| {
            let p = proc.join(pid.to_string());
            std::fs::create_dir_all(p.join(format!("task/{pid}"))).unwrap();
            let stat = format!("{pid} (claude) R 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {born} 0 0\n");
            std::fs::write(p.join("stat"), &stat).unwrap();
            std::fs::write(p.join(format!("task/{pid}/stat")), &stat).unwrap();
            std::fs::write(p.join(format!("task/{pid}/status")), "voluntary_ctxt_switches:\t0\n").unwrap();
            std::fs::write(p.join(format!("task/{pid}/children")), "").unwrap();
            std::fs::write(p.join("io"), format!("rchar: {io_bytes}\nwchar: 0\n")).unwrap();
        };
        let pid = 424242;
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let Value::Object(mut rec) = json!({"seat": "toy-seat", "harness": "claude", "handle": "pane-a", "session": "s-1", "config_home": root.join("home")}) else { unreachable!() };
        crate::record::put_map(&reg, "toy-seat", &mut rec).unwrap();
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        let now_cell = Arc::new(Mutex::new(2000.0_f64));
        let born_cell = Arc::new(Mutex::new(95_000_u64));
        let flip_io_on_call = Arc::new(Mutex::new(0usize));
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        let tx = Mutex::new(tx);
        let proc_w = proc.clone();
        let now_w = Arc::clone(&now_cell);
        let flip_w = Arc::clone(&flip_io_on_call);
        let born_c = Arc::clone(&born_cell);
        let mut pager = Pager {
            state: Arc::new(Mutex::new(SeatHealthState::default())),
            fold: Arc::new(Mutex::new(ApiFold::new(duty.global(), 1800.0, 300.0))),
            settings: Settings::read(&bones, &duty, &Bindings::default()),
            live: bones.live(),
            duty: Arc::clone(&duty),
            bind: Bindings {
                proc: Some(proc.clone()),
                wall: Some(Arc::new(move || {
                    let mut left = hold(&flip_w);
                    if *left == 1 {
                        *left = 0;
                        let _ = std::fs::write(proc_w.join(format!("{pid}/io")), "rchar: 9999\nwchar: 0\n");
                    } else if *left > 1 {
                        *left -= 1;
                    }
                    *hold(&now_w)
                })),
                census: Some(Arc::new(move || {
                    let mut c = crate::census::Census::default();
                    c.rows.push(hang_row(pid, *hold(&born_c), "toy-seat", "s-1", "pane-a"));
                    c.by_seat.insert("toy-seat".into(), vec![pid]);
                    c
                })),
                leads: Some(Arc::new(|_, _| vec![("the-keeper".to_owned(), "its keeper".to_owned())])),
                tell: Some(Arc::new(move |_to: &str, text: &str, key: &str| {
                    let _ = hold(&tx).send((key.to_owned(), text.to_owned()));
                    Ok(())
                })),
                ..Bindings::default()
            },
            continued: BTreeMap::new(),
            walled_told: BTreeSet::new(),
            api_held: BTreeMap::new(),
            proving: BTreeMap::new(),
            acts: BTreeMap::new(),
        };
        let args = json!({"seat": "toy-seat", "sensor": "hang", "since": 1_990_000_000_i64});
        let breach = Breach { id: "br-1", owner: "toy-seat", args: &args, why: "hang" };

        let wait = Duration::from_secs(60);
        // 1) Young process (started at 1000 + 950 = 1950, age 50s < default minimum age 600s), its proof held, is
        //    refused and NOT ended.
        write_proc(pid, 95_000, 100, 10);
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));
        assert!(rx.try_recv().is_err(), "nothing is told before the proof holds");
        *hold(&now_cell) = 2001.0 + pager.settings.hang_restart.proof_s;
        write_proc(pid, 95_000, 100 + (100.0 * (1.0 + pager.settings.hang_restart.proof_s)) as u64, 10);
        let _ = pager.hung(&breach, "toy-seat", 1_990_000_000);
        let (_, young_msg) = rx.recv_timeout(wait).expect("young refusal told");
        assert!(young_msg.contains("NOT restarted:") && young_msg.contains("minimum process age"), "{young_msg}");
        assert_eq!(hangrestart::last_restart(&root, "toy-seat").unwrap(), None);

        // 2) Old process (started at 1010, age 990s >= 600s): it moves once, then passes proof but wakes right before
        //    keep_evidence/end_one: a program that works, so no row, NO note_restart, NO hang-evidence file, and no end.
        *hold(&now_cell) = 2000.0;
        *hold(&born_cell) = 1_000;
        write_proc(pid, 1_000, 100, 10);
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));
        *hold(&now_cell) = 2065.0;
        write_proc(pid, 1_000, 6_600, 200);
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));

        *hold(&now_cell) = 2130.0;
        write_proc(pid, 1_000, 13_100, 200);
        // Call 1 is at the top of hung(); call 2 is inside the worker thread right before pre-evidence look().
        *hold(&flip_io_on_call) = 2;
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));
        crate::testwait::until("the end gives up", || matches!(*hold(&pager.acts["toy-seat"].left), Left::Aborted(None)));
        assert!(rx.try_recv().is_err(), "a program that works gets no row");
        assert_eq!(hangrestart::last_restart(&root, "toy-seat").unwrap(), None, "aborted hang must never stamp .state/hang-restarts.json");
        let evidence = std::fs::read_dir(root.join("hang-evidence")).map_or(0, |d| d.count());
        assert_eq!(evidence, 0, "keep_evidence must not run when pre-evidence still() sees the process moved");

        // 3) Found at work, then its process ends: still no row.
        *hold(&now_cell) = 2200.0;
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));
        *hold(&now_cell) = 2265.0;
        write_proc(pid, 1_000, 19_600, 300);
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Retry { .. }));
        std::fs::remove_dir_all(proc.join(pid.to_string())).unwrap();
        assert!(matches!(pager.hung(&breach, "toy-seat", 1_990_000_000), Answer::Done(_)));
        assert!(rx.try_recv().is_err(), "one that works and then ends was never hung");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: a hung agent beside a hard worker is never rescued if raw sensors block it, or two proven hangs stop retrying.
    #[cfg(target_os = "linux")]
    #[test]
    fn hung_beside_hard_worker_is_rescued_while_two_proven_hung_retry_once_told() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use crate::census::{Census, ProcFs, RealProc};
        use fleetd_bones::kernel::State;
        struct Env(Option<Bones>, Vec<std::process::Child>, PathBuf);
        impl Drop for Env {
            fn drop(&mut self) {
                if let Some(b) = self.0.take() { b.stop(); }
                for c in &mut self.1 { let _ = fleetd_infra::proc::signal_group(c.id() as i32, fleetd_infra::proc::SIGKILL); let _ = c.wait(); }
                let _ = std::fs::remove_dir_all(&self.2);
            }
        }
        let plant = |tag: &str, specs: &[(&str, &str)]| {
            let root = std::env::temp_dir().join(format!("g5-15180-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("seats")).unwrap();
            std::fs::write(root.join("settings.json"), r#"{"bones.seathealth.look_s":1}"#).unwrap();
            let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
            let (mut procs, mut pids) = (Vec::new(), Vec::new());
            for (i, (seat, cmd)) in specs.iter().enumerate() {
                let (sess, home) = (format!("s-{seat}"), root.join(format!("h-{seat}")));
                std::fs::create_dir_all(home.join("projects/p")).unwrap();
                std::fs::write(home.join(format!("projects/p/{sess}.jsonl")), "{}\n").unwrap();
                let Value::Object(mut r) = json!({"seat":seat,"harness":"claude","handle":format!("p-{i}"),"session":sess,"config_home":home}) else { unreachable!() };
                crate::record::put_map(&reg, seat, &mut r).unwrap();
                let c = std::process::Command::new("/bin/sh").args(["-c", cmd]).stdin(std::process::Stdio::null()).process_group(0).spawn().unwrap();
                pids.push(((*seat).to_owned(), sess, c.id() as i32));
                procs.push(c);
            }
            let ((tx, told), (rtx, resumed), bones) = (std::sync::mpsc::channel(), std::sync::mpsc::channel(), Bones::start(&root).unwrap());
            let (tx, rtx) = (Mutex::new(tx), Mutex::new(rtx));
            mount(&bones, Arc::new(SeatsDuty::new(&root, &root, None)), Bindings {
                pane: Some(Arc::new(|_, _, _| (None, Some("no screen".into())))),
                census: Some(Arc::new(move || {
                    let (p, mut c) = (RealProc::default(), Census::default());
                    for (i, (s, sess, pid)) in pids.iter().enumerate() {
                        if let Ok(Some(st)) = p.stat(*pid) { c.rows.push(hang_row(*pid, st.starttime, s, sess, &format!("p-{i}"))); c.by_seat.insert(s.clone(), vec![*pid]); }
                    }
                    c
                })),
                blocked: Some(Arc::new(|_| None)),
                leads: Some(Arc::new(|_, _| vec![("keeper".into(), "keeper".into())])),
                tell: Some(Arc::new(move |_, t, _| { let _ = hold(&tx).send(t.to_owned()); Ok(()) })),
                resume: Some(Arc::new(move |s| { let _ = hold(&rtx).send(s.to_owned()); Ok(String::new()) })),
                hang_confirm_s: Some(1.0),
                hang_proof_s: Some(2.0),
                hang_cpu_share: Some(0.3), hang_min_sleeps_per_s: Some(30.0),
                hang_min_age_s: Some(0.0),
                ..Bindings::default()
            }).unwrap();
            (Env(Some(bones), procs, root), told, resumed)
        };
        let (spin, work, wait) = ("while :; do :; done", "while :; do echo >/dev/null; done", Duration::from_secs(60));
        // Arm 1: hung + hard worker, both sensors firing -> hung ended & resumed, worker untouched.
        let (mut e1, told, resumed) = plant("w", &[("hung-a", spin), ("hard-b", work)]);
        let hm = told.recv_timeout(wait).expect("the rescue is told");
        assert!(hm.contains("@hung-a") && hm.contains(", restarted "), "{hm}");
        crate::testwait::until("the worker is looked at", || {
            e1.0.as_ref().unwrap().held_obligations().into_iter().any(|(_, h)| h.owner == "hard-b" && h.result.as_deref().is_some_and(|r| r.contains("its own io counters moved")))
        });
        assert!(told.try_iter().next().is_none(), "the worker was never hung");
        assert_eq!(e1.1[0].try_wait().unwrap().and_then(|s| s.signal()), Some(fleetd_infra::proc::SIGTERM));
        assert!(e1.1[1].try_wait().unwrap().is_none() && resumed.try_iter().collect::<Vec<_>>() == ["hung-a"]);
        drop(e1);
        // Arm 2: two proven hung at once -> none ended, one row naming both, looked at again (Retry).
        let (mut e2, told, resumed) = plant("2", &[("hung-a", spin), ("hung-b", spin)]);
        let both = told.recv_timeout(wait).expect("two-hung");
        assert!(both.contains("@hung-a and @hung-b hung at") && both.contains("NOT restarted: they hung at the same time"), "{both}");
        let obs = |b: &Bones| b.held_obligations().into_iter().filter(|(id, _)| id.contains("/hang@")).map(|(_, h)| (h.owner.clone(), h)).collect::<BTreeMap<_, _>>();
        let (b, mut first) = (e2.0.as_ref().unwrap(), BTreeMap::new());
        crate::testwait::until("retry open", || {
            let m = obs(b);
            if !["hung-a", "hung-b"].iter().all(|s| m.get(*s).is_some_and(|h| { assert_ne!(h.state, State::Breached, "{h:?}"); h.state == State::Open && h.result.as_deref().is_some_and(|r| r.contains("hung at the same time")) })) { return false; }
            first = m.into_iter().map(|(k, h)| (k, h.deadline)).collect();
            true
        });
        crate::testwait::until("looked again", || {
            let m = obs(b);
            ["hung-a", "hung-b"].iter().all(|s| m.get(*s).is_some_and(|h| h.state == State::Open && h.deadline > first[*s]))
        });
        assert_eq!(told.try_iter().collect::<Vec<_>>(), Vec::<String>::new(), "told of the pair once");
        assert_eq!(resumed.try_iter().collect::<Vec<_>>(), Vec::<String>::new(), "neither of the pair is resumed");
        assert!(e2.1.iter_mut().all(|c| c.try_wait().unwrap().is_none()), "neither of the pair is ended");
    }

    /// danger: reached-people: an end that gives up after its evidence is the last look anybody takes at a hung agent. It is
    /// proven again and then restarted, with the evidence it had; and a row a stopped server left unsent is sent once.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_abort_after_the_evidence_is_proven_again_and_restarted() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use crate::census::{Census, ProcFs, RealProc};
        let root = std::env::temp_dir().join(format!("g5-15233-abort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("home/projects/p")).unwrap();
        let transcript = root.join("home/projects/p/s-1.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let Value::Object(mut rec) = json!({"seat": "toy-seat", "harness": "claude", "handle": "pane-a", "session": "s-1", "config_home": root.join("home")}) else { unreachable!() };
        crate::record::put_map(&reg, "toy-seat", &mut rec).unwrap();
        let mut toy = std::process::Command::new("/bin/sh").args(["-c", "while :; do :; done"]).stdin(std::process::Stdio::null()).process_group(0).spawn().unwrap();
        let pid = toy.id() as i32;
        let born = RealProc::default().stat(pid).unwrap().unwrap().starttime;
        let census = move || {
            let mut c = Census::default();
            c.rows.push(hang_row(pid, born, "toy-seat", "s-1", "pane-a"));
            c.by_seat.insert("toy-seat".into(), vec![pid]);
            c
        };
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        let (tx, told) = std::sync::mpsc::channel::<String>();
        let tx = Mutex::new(tx);
        let tell: Tell = Arc::new(move |_: &str, text: &str, _: &str| { let _ = hold(&tx).send(text.to_owned()); Ok(()) });
        // Once the evidence stands, the conversation is written, one time: the look after the evidence gives up.
        let (evidence, written) = (root.join("hang-evidence"), Mutex::new(false));
        let (evidence_w, transcript_w) = (evidence.clone(), transcript.clone());
        let mut settings = Settings::read(&bones, &duty, &Bindings::default());
        settings.hang_restart = HangRestart { enabled: true, proof_s: 1.0, again_s: 3600.0, person_s: 120.0, min_age_s: 0.0 };
        settings.hang.cpu_share = 0.1;
        let mut pager = Pager {
            state: Arc::new(Mutex::new(SeatHealthState::default())),
            fold: Arc::new(Mutex::new(ApiFold::new(duty.global(), 1800.0, 300.0))),
            settings,
            live: bones.live(),
            duty,
            bind: Bindings {
                wall: Some(Arc::new(move || {
                    let mut done = hold(&written);
                    if !*done && std::fs::read_dir(&evidence_w).is_ok_and(|d| d.count() > 0) {
                        *done = true;
                        let _ = std::fs::write(&transcript_w, "{}\n{}\n");
                    }
                    fleetd_infra::time::now_epoch()
                })),
                census: Some(Arc::new(census)),
                leads: Some(Arc::new(|_, _| vec![("the-keeper".to_owned(), "its keeper".to_owned())])),
                tell: Some(Arc::clone(&tell)),
                resume: Some(Arc::new(|_| Ok(String::new()))),
                ..Bindings::default()
            },
            continued: BTreeMap::new(),
            walled_told: BTreeSet::new(),
            api_held: BTreeMap::new(),
            proving: BTreeMap::new(),
            acts: BTreeMap::new(),
        };
        let args = json!({"seat": "toy-seat", "sensor": "hang", "since": 1_990_000_000_i64});
        let breach = Breach { id: "br-1", owner: "toy-seat", args: &args, why: "hang" };
        let mut gave_up = false;
        crate::testwait::until("the toy is ended", || {
            let _ = pager.hung(&breach, "toy-seat", 1_990_000_000);
            gave_up |= pager.acts.get("toy-seat").is_some_and(|a| matches!(*hold(&a.left), Left::Aborted(Some(_))));
            toy.try_wait().unwrap().is_some()
        });
        let said = told.recv_timeout(Duration::from_secs(60)).expect("the rescue is told");
        assert!(gave_up && said.contains(", restarted ") && said.contains("helpers were cut"), "{gave_up} {said}");
        assert_eq!(toy.try_wait().unwrap().and_then(|s| s.signal()), Some(fleetd_infra::proc::SIGTERM));
        assert_eq!(std::fs::read_dir(&evidence).unwrap().count(), 1, "one debugger for one hang");
        crate::testwait::until("its row is settled", || hangrestart::owed(&root).is_empty());

        // A server stopped between the end and the start: the next one, the agent back, sends the row once.
        let (bones_t, mut tick) = tick_over(&root, "");
        let owed = hangrestart::Owed { at: fleetd_infra::time::now_epoch(), old: (1, 1), server: 0, who: Some("the-keeper".into()), key: "bones/br-1".into(), hung: "[fleet seat-health] @toy-seat hung at 1:00".into(), tail: "0 helpers were cut. Evidence: e".into() };
        hangrestart::owe(tick.duty.state_root(), "toy-seat", Some(&owed)).unwrap();
        tick.bind.tell = Some(tell);
        tick.bind.census = Some(Arc::new(Census::default));
        tick.tell_owed(fleetd_infra::time::now_epoch());
        assert!(told.try_recv().is_err(), "nobody is back yet");
        tick.bind.census = Some(Arc::new(census));
        tick.tell_owed(fleetd_infra::time::now_epoch());
        tick.tell_owed(fleetd_infra::time::now_epoch());
        let rows: Vec<String> = told.try_iter().collect();
        assert!(rows.len() == 1 && rows[0].starts_with("[fleet seat-health] @toy-seat hung at 1:00, restarted ") && rows[0].ends_with("0 helpers were cut. Evidence: e"), "{rows:?}");
        bones_t.stop();
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    // danger: reached-people: a hung agent whose fleetd is replaced between end_one and resume is left down, or cut mid-open starts twice.
    #[test]
    fn hang_restart_writes_relaunch_intent_and_stamps_opening_for_replay_lost() {
        use std::os::unix::process::CommandExt;
        use crate::census::{Census, ProcFs, RealProc};
        use crate::wake::relaunch::{begun_elsewhere, replay_lost, valid_relaunch_args, PENDING};
        struct Clean(Option<Bones>, Vec<std::process::Child>, PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                if let Some(b) = self.0.take() { b.stop(); }
                for c in &mut self.1 { let _ = fleetd_infra::proc::signal_group(c.id() as i32, fleetd_infra::proc::SIGKILL); let _ = c.wait(); }
                let _ = std::fs::remove_dir_all(&self.2);
            }
        }
        struct Seen { path: PathBuf, doc: Value, blocked: Option<String> }
        let root = std::env::temp_dir().join(format!("g5-15180-intent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (seats, home) = (root.join("seats"), root.join("h-hung"));
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::create_dir_all(home.join("projects/p")).unwrap();
        std::fs::write(home.join("projects/p/s-hung.jsonl"), "{}\n").unwrap();
        std::fs::write(root.join("settings.json"), r#"{"bones.seathealth.look_s":1}"#).unwrap();
        let reg = crate::record::Register::new(seats.clone(), seats.clone()).with_global_dir(root.clone());
        let Value::Object(mut rec) = json!({"seat":"hung-cut","harness":"claude","handle":"pane-old","session":"s-hung","config_home":home}) else { unreachable!() };
        crate::record::put_map(&reg, "hung-cut", &mut rec).unwrap();
        let child = std::process::Command::new("/bin/sh").args(["-c", "while :; do :; done"]).stdin(std::process::Stdio::null()).process_group(0).spawn().unwrap();
        let (old_pid, old_born) = (child.id() as i32, RealProc::default().stat(child.id() as i32).unwrap().unwrap().starttime);
        let ((tx, told), cap, bones) = (std::sync::mpsc::channel::<String>(), Arc::new(Mutex::new(None::<Seen>)), Bones::start(&root).unwrap());
        let (tx, cap_w, seats_w) = (Mutex::new(tx), Arc::clone(&cap), seats.clone());
        mount(&bones, Arc::new(SeatsDuty::new(&root, &root, None)), Bindings {
            pane: Some(Arc::new(|_, _, _| (None, Some("no screen".into())))),
            census: Some(Arc::new(move || {
                let mut c = Census::default();
                if let Ok(Some(st)) = RealProc::default().stat(old_pid) { c.rows.push(hang_row(old_pid, st.starttime, "hung-cut", "s-hung", "pane-old")); c.by_seat.insert("hung-cut".into(), vec![old_pid]); }
                c
            })),
            blocked: Some(Arc::new(|_| None)),
            leads: Some(Arc::new(|_, _| vec![("keeper".into(), "keeper".into())])),
            tell: Some(Arc::new(move |_, t, _| { let _ = hold(&tx).send(t.to_owned()); Ok(()) })),
            resume: Some(Arc::new(move |s| {
                let Some(path) = std::fs::read_dir(&seats_w).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(PENDING)) else { return Err("no intent on disk".into()); };
                let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                *hold(&cap_w) = Some(Seen { path, doc, blocked: begun_elsewhere(&seats_w, s, Path::new("/proc")) });
                Ok(String::new())
            })),
            hang_confirm_s: Some(1.0),
            hang_proof_s: Some(2.0),
            hang_cpu_share: Some(0.3), hang_min_sleeps_per_s: Some(30.0),
            hang_min_age_s: Some(0.0),
            ..Bindings::default()
        }).unwrap();
        let _clean = Clean(Some(bones), vec![child], root.clone());
        let notice = told.recv_timeout(Duration::from_secs(60)).expect("hang restart notice");
        assert!(notice.contains("@hung-cut") && notice.contains(", restarted "), "{notice}");
        let Seen { path: intent, doc, blocked } = hold(&cap).take().expect("intent captured during resume");
        let args: Vec<String> = doc["args"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
        assert!(!intent.exists() && blocked.is_none() && valid_relaunch_args("hung-cut", &args), "{doc}");
        assert_eq!((doc["seat"].as_str(), doc["by"].as_str(), doc["opening"]["session"].as_str()), (Some("hung-cut"), Some("seat-health (hung)"), Some("s-hung")));
        assert!(doc["opening"]["before"].as_array().unwrap().contains(&json!([old_pid, old_born])), "{doc}");

        let fake_proc = root.join("fake-proc");
        std::fs::create_dir_all(&fake_proc).unwrap();
        let dead = json!({"pid": 2_147_480_000_i64, "born": 1});
        // 1) Replaced between end_one and stamp_opening/resume: replay_lost brings seat back immediately.
        let mut pre = doc.clone();
        pre.as_object_mut().unwrap().remove("opening");
        pre["resident"] = dead.clone();
        std::fs::write(&intent, pre.to_string()).unwrap();
        let mut replayed = Vec::new();
        replay_lost(&seats, &reg, &fake_proc, Census::default, |_, _, _, _| None, |s, a| { replayed.push((s.to_owned(), a.to_vec())); Ok(String::new()) });
        assert_eq!(replayed, vec![("hung-cut".into(), args.clone())]);
        assert!(!intent.exists());

        // 2) Replaced after stamp_opening: awaited holds starts, opened window adopts, expired replays once.
        let mut mid = doc;
        mid["resident"] = dead;
        std::fs::write(&intent, mid.to_string()).unwrap();
        assert!(begun_elsewhere(&seats, "hung-cut", &fake_proc).is_some());
        replayed.clear();
        replay_lost(&seats, &reg, &fake_proc, Census::default, |_, _, _, _| None, |s, a| { replayed.push((s.to_owned(), a.to_vec())); Ok(String::new()) });
        assert!(replayed.is_empty() && intent.exists());
        std::fs::create_dir_all(fake_proc.join("2444")).unwrap();
        std::fs::write(fake_proc.join("2444/stat"), format!("2444 (claude) S 1 {}70 0 0", "0 ".repeat(17))).unwrap();
        let said = replay_lost(&seats, &reg, &fake_proc, || { let mut c = Census::default(); c.rows.push(hang_row(2444, 70, "hung-cut", "s-hung", "pane-new")); c.by_seat.insert("hung-cut".into(), vec![2444]); c }, |s, _, o, c| crate::wake::rebind::opened_window(c, &fake_proc, s, o).map(|(h, p)| format!("handle={h}, pid {}", p.pid)), |s, a| { replayed.push((s.to_owned(), a.to_vec())); Ok(String::new()) });
        assert!(replayed.is_empty() && !intent.exists() && said.iter().any(|l| l.contains("handle=pane-new, pid 2444")), "{said:?}");
        mid["opening"]["at"] = json!(mid["opening"]["at"].as_f64().unwrap() - 61.0);
        std::fs::write(&intent, mid.to_string()).unwrap();
        let said = replay_lost(&seats, &reg, &fake_proc, Census::default, |_, _, _, _| None, |s, a| { replayed.push((s.to_owned(), a.to_vec())); Ok(String::new()) });
        assert_eq!(replayed, vec![("hung-cut".into(), args)]);
        assert!(!intent.exists() && said.iter().any(|l| l.contains("did not show within 60 s")), "{said:?}");
    }

    fn tick_over(root: &Path, tail: &'static str) -> (Bones, Tick) {
        let bones = Bones::start(root).unwrap();
        let duty = Arc::new(SeatsDuty::new(root, root, None));
        let settings = Settings::read(&bones, &duty, &Bindings::default());
        let Value::Object(row) = json!({"id": "task/open-00", "status": "open", "refs": ["claimed:devin-seat"]}) else { unreachable!() };
        let rows: Arc<BTreeMap<String, Arc<Map<String, Value>>>> = Arc::new([("task/open-00".to_owned(), Arc::new(row))].into_iter().collect());
        let bind = Bindings {
            pane: Some(Arc::new(move |_seat, _r, _fresh| (Some(tail.to_owned()), None))),
            tasks: Some(Arc::new(move || Ok(Arc::clone(&rows)))),
            ..Bindings::default()
        };
        let fold = bind.api_fold.clone().unwrap_or_else(|| {
        Arc::new(Mutex::new(ApiFold::new(duty.global(), settings.window_s, settings.checkpoint_every_s)))
    });
        let tick = Tick {
            owner_names: crate::wake::rest::owner_names(duty.global()),
            duty, fold, state: Arc::new(Mutex::new(SeatHealthState::default())), settings, settings_gen: 1,
            last_live_settings: None, last_file_settings: None, pane_settings_cache: BTreeMap::new(), open_rows_cache: None, bind,
            pane: PaneWatch::default(), hang: HangWatch::default(), write: WriteWatch::default(), doubled: BTreeMap::new(), misplaced: None, rested_look: BTreeMap::new(),
            read_cache: HealthReadCache::default(), pane_cache: None, crash: Arc::new(Mutex::new(CrashWatch::default())), orca_since: None, orca_started_at: None,
            asked: Arc::default(),
        };
        (bones, tick)
    }

    /// Every pane event a look each minute for half an hour gives, the seat's hook record written before each look by
    /// `hooks(now)` (None: no record).
    fn looks(name: &str, tail: &'static str, hooks: &dyn Fn(f64) -> Option<Value>) -> Vec<Map<String, Value>> {
        let root = std::env::temp_dir().join(format!("g5-healthtick-working-pane-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let (bones, mut tick) = tick_over(&root, tail);
        let Value::Object(record) = json!({"seat": "devin-seat", "harness": "vendor-cli", "cli": "devin", "session": "made-up-session"}) else { unreachable!() };
        let counters = crate::gather::counters_path(&root, "made-up-session");
        let mut out = Vec::new();
        for i in 0..=30 {
            let now = 1000.0 + 60.0 * f64::from(i);
            if let Some(c) = hooks(now) {
                std::fs::create_dir_all(counters.parent().unwrap()).unwrap();
                std::fs::write(&counters, c.to_string()).unwrap();
            }
            out.extend(tick.pane("devin-seat", &record, now, &mut Pass::default()));
        }
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        out
    }

    fn fired(events: &[Map<String, Value>]) -> Vec<String> {
        events.iter().filter(|e| e.get("firing") == Some(&json!(true)))
            .map(|e| e.get("reading").and_then(Value::as_str).unwrap_or("").to_owned()).collect()
    }

    /// TOOTH: a working Devin pane, mid-turn with a subagent running, whose own hooks date a call seconds ago, is never
    /// paged "its pane shows no prompt", read from its screen or from its stream; the same pane with no hook record, or a
    /// record quiet past `HOOK_RECENT_DEFAULT_S` (300 s), still pages as it does today, and a pane at its idle composer reads as before.
    #[test]
    fn a_working_pane_whose_hooks_are_live_is_never_paged_as_showing_no_prompt() {
        let live = |now: f64| Some(json!({"turn-open": 1, "turn-opened-at": 500.0, "turn-ended-at": 400.0, "call-at": now - 2.0}));
        for (name, tail) in [("screen", DEVIN_NARROW_SCREEN), ("stream", DEVIN_NARROW_STREAM)] {
            let events = looks(&format!("live-{name}"), tail, &live);
            assert!(!events.is_empty(), "the pane sensor read the {name} pane: {events:?}");
            assert_eq!(fired(&events), Vec::<String>::new(), "a {name} pane whose seat's hooks are live is never paged");
            let none = looks(&format!("none-{name}"), tail, &|_| None);
            assert!(fired(&none).iter().any(|r| r.contains("its pane shows no prompt")), "no hook record: the still {name} pane still pages: {none:?}");
            let quiet = looks(&format!("quiet-{name}"), tail, &|_| Some(json!({"turn-open": 1, "turn-opened-at": 500.0, "turn-ended-at": 400.0, "call-at": 600.0})));
            assert!(fired(&quiet).iter().any(|r| r.contains("its pane shows no prompt")), "hooks quiet past HOOK_RECENT_DEFAULT_S: the {name} pane still pages: {quiet:?}");
        }
        let subagents = |now: f64| Some(json!({"turn-open": 0, "turn-opened-at": now - 900.0, "call-at": now - 310.0, "turn-ended-at": now - 300.0, "helper-call-at": now - 28.0}));
        assert_eq!(fired(&looks("subagents", DEVIN_NARROW_STREAM, &subagents)), Vec::<String>::new(), "subagent calls after the turn end are a turn running: never paged");
        // One turn end, before the looks began: a turn that ends after them wins over the screen.
        let ended = |_: f64| Some(json!({"turn-open": 0, "turn-opened-at": 300.0, "call-at": 890.0, "turn-ended-at": 900.0, "helper-call-at": 600.0}));
        assert!(fired(&looks("ended", DEVIN_NARROW_STREAM, &ended)).iter().any(|r| r.contains("its pane shows no prompt")), "a turn end with no work after it: the still pane still pages");
        // A spinner whose counter stands still is the same inference from a still pane: working while the hooks are live.
        let spinner = "doing work\n✻ Pondering… (4m 32s · ↓ 114.0k tokens)\n";
        assert_eq!(fired(&looks("live-spinner", spinner, &live)), Vec::<String>::new(), "a still spinner over live hooks is never paged");
        assert!(fired(&looks("none-spinner", spinner, &|_| None)).iter().any(|r| r.contains("its spinner has not moved")), "a still spinner with no hook record still pages");
        let idle = "────────────────────\n❭ Ask Devin to build features, fix bugs, or work on your code\n────────────────────\nSWE-2 Flash High · bypass\n";
        let at_prompt = looks("idle", idle, &|_| None);
        assert!(!at_prompt.is_empty() && fired(&at_prompt).is_empty(), "a pane at its idle composer reads as before: {at_prompt:?}");
    }

    // danger: refusal: a relaunch advised for a seat that is finishing turns cuts it and its helpers.
    /// A turn that ended before it, or in an API error, clears nothing; and a pane that stays dead after its last turn
    /// end is still called, one stretch later.
    #[test]
    fn a_turn_that_ended_after_the_look_began_wins_over_any_screen() {
        const DEAD: &str = "work output\nsome output that stopped\n";
        let clock = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        // Whether each look fired, the looks `minutes` before `clock`, over a transcript whose one reply ended at `ended`.
        let looks = |name: &str, ended: f64, error: bool, minutes: &[f64]| {
            let root = std::env::temp_dir().join(format!("g5-healthtick-turn-wins-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("seats")).unwrap();
            std::fs::create_dir_all(root.join("cfg/projects/p")).unwrap();
            let line = json!({"type": "assistant", "isApiErrorMessage": error, "timestamp": crate::pytext::epoch_ts(ended), "message": {"stop_reason": "end_turn"}});
            std::fs::write(root.join("cfg/projects/p/made-up-session.jsonl"), format!("{line}\n")).unwrap();
            let (bones, mut tick) = tick_over(&root, DEAD);
            let Value::Object(record) = json!({"seat": "devin-seat", "harness": "claude-native", "session": "made-up-session", "config_home": root.join("cfg")}) else { unreachable!() };
            let out: Vec<bool> = minutes.iter().map(|m| {
                let event = tick.pane("devin-seat", &record, clock - 60.0 * m, &mut Pass::default()).expect("the pane sensor read");
                event["firing"] == json!(true)
            }).collect();
            bones.stop();
            let _ = std::fs::remove_dir_all(&root);
            out
        };
        assert_eq!(looks("after", clock - 300.0, false, &[11.0, 0.0]), [false, false], "a turn ended inside the stretch: not broken");
        assert_eq!(looks("before", clock - 900.0, false, &[11.0, 0.0]), [false, true], "a turn ended before the look began clears nothing");
        assert_eq!(looks("api-error", clock - 300.0, true, &[11.0, 0.0]), [false, true], "a turn that ended in an API error is no proof");
        assert_eq!(looks("dies-after", clock - 1500.0, false, &[31.0, 20.0, 9.0, -2.0]), [false, false, false, true], "a pane dead since its last turn end is called, one stretch later");
    }

    // danger: refusal: a relaunch advised for a seat that is finishing turns cuts it and its helpers.
    /// The turn end their hooks dated wins over the screen; none dated, one before the look began or an API error
    /// clears nothing; a box left half drawn is told after its stretch unless a turn ended in between.
    #[test]
    fn a_turn_end_the_hooks_dated_wins_over_the_screen_for_every_family() {
        const NEON: &str = ", 286 tokensr 6s";
        const DEVIN: &str = "[... 28\n(3\nrunning)\n\u{2193}\n";
        let bar: &'static str = Box::leak(format!("work output\n{} lead-seat \u{2500}\n", "\u{2500}".repeat(60)).into_boxed_str());
        // Each look, the second a stretch after the first, over a hook record written between them.
        let looks = |name: &str, cli: &str, tail: &'static str, hooks: Option<Value>| {
            let root = std::env::temp_dir().join(format!("g5-healthtick-hook-wins-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("seats")).unwrap();
            let (bones, mut tick) = tick_over(&root, tail);
            let Value::Object(record) = json!({"seat": "devin-seat", "harness": "vendor-cli", "cli": cli, "session": "made-up-session", "config_home": root.join("cfg")}) else { unreachable!() };
            let counters = crate::gather::counters_path(&root, "made-up-session");
            let out: Vec<bool> = [10_000.0, 10_660.0].iter().map(|now| {
                if let Some(hooks) = hooks.as_ref().filter(|_| *now > 10_000.0) {
                    std::fs::create_dir_all(counters.parent().unwrap()).unwrap();
                    std::fs::write(&counters, hooks.to_string()).unwrap();
                }
                tick.pane("devin-seat", &record, *now, &mut Pass::default()).is_some_and(|event| event["firing"] == json!(true))
            }).collect();
            bones.stop();
            let _ = std::fs::remove_dir_all(&root);
            out
        };
        let ended = |at: f64| Some(json!({"turn-calls": 147, "call-at": at - 3.0, "call-edges": 2, "turn-ended-at": at}));
        let cases = [("neon", "agy", NEON), ("devin", "devin", DEVIN), ("bar", "claude", bar)];
        let paged: Vec<&str> = cases.iter().filter(|(name, cli, tail)| looks(&format!("{name}-after"), cli, tail, ended(10_300.0)) != [false, false]).map(|case| case.0).collect();
        assert_eq!(paged, Vec::<&str>::new(), "a turn ended inside the stretch: none is broken");
        for (name, cli, tail) in cases {
            assert_eq!(looks(&format!("{name}-none"), cli, tail, None), [false, true], "{name}: an unknown turn end clears nothing");
            assert_eq!(looks(&format!("{name}-before"), cli, tail, ended(9_000.0)), [false, true], "{name}: a turn ended before the look began");
            let error = Some(json!({"turn-ended-at": 10_300.0, "turn-ended-error": "server_error"}));
            assert_eq!(looks(&format!("{name}-error"), cli, tail, error), [false, true], "{name}: an API error is no finished turn");
        }
    }

    // danger: reached-people: a seat that stands still and is told to nobody loses every row owed to it.
    /// The seat's own state decides: at rest with a waiter, or in a turn, it is not paged and the reading says so; with
    /// no waiter, with a turn nobody closed, or under a CLI's page, it is.
    #[test]
    fn a_drawn_over_screen_pages_only_a_seat_its_own_state_does_not_clear() {
        const STREAM: &str = ", 286 tokensr 6s";
        const FOOTER: &str = "> ,jh,kj lkj lj\n────────────────────────────────────────\n  ● [07:23:01] bash call.sh 'fleet chat wait' running\n────────────────────────────────────────\n                    Gemini Neon · high · 1 task(s) · /tasks\n";
        const PAGE: &str = "Settings\n  Theme\n  enter to confirm · esc to cancel\n";
        let clock = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let ended = json!({"turn-opened-at": clock - 250.0, "call-at": clock - 220.0, "turn-ended-at": clock - 210.0});
        let open = json!({"turn-ended-at": clock - 9000.0, "turn-opened-at": clock - 8000.0, "call-at": clock - 7000.0, "helper-call-at": clock - 100.0});
        // The last pane event after `minutes` on one screen: (firing, reading). `turn`: None, or a turn the seat state calls
        // Working, with (true) or without (false) a live tool process under the seat's own.
        let stood_for = |minutes: f64, name: &str, tail: &'static str, hooks: &Value, waits: bool, turn: Option<bool>| {
            let root = std::env::temp_dir().join(format!("g5-healthtick-drawn-over-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("seats")).unwrap();
            std::fs::create_dir_all(root.join("proc")).unwrap();
            std::fs::write(root.join("settings.json"), json!({}).to_string()).unwrap();
            let (bones, mut tick) = tick_over(&root, tail);
            tick.settings.pane.pane_min_s = 120.0;
            tick.bind.proc = Some(root.join("proc"));
            tick.bind.census = Some(Arc::new(move || {
                let mut census = crate::census::Census::default();
                census.by_seat.insert("devin-seat".to_owned(), vec![4242]);
                if waits { census.waiters.insert("devin-seat".to_owned(), vec![4243]); }
                census
            }));
            let Value::Object(mut record) = json!({"seat": "devin-seat", "harness": "vendor-cli", "cli": "agy", "family": "gemini-agy", "session": "made-up-session", "ts": "2026-12-23T01:10:52Z"}) else { unreachable!() };
            for (pid, child) in [(4242, "4300"), (4300, "")] {
                if turn != Some(true) { break; }
                let dir = root.join(format!("proc/{pid}"));
                std::fs::create_dir_all(dir.join(format!("task/{pid}"))).unwrap();
                std::fs::write(dir.join(format!("task/{pid}/children")), child).unwrap();
                std::fs::write(dir.join("cmdline"), if child.is_empty() { "bash\0-c\0source /x/shell-snapshots/snapshot-bash-1.sh && make\0" } else { "agy\0" }).unwrap();
            }
            if turn.is_some() {
                std::fs::create_dir_all(root.join("driver")).unwrap();
                std::fs::write(root.join("driver/state.json"), json!({"dispatch": true, "row": "task/1"}).to_string()).unwrap();
                record.insert("driver_state".into(), json!(root.join("driver")));
            }
            crate::record::put_map(&tick.duty.register(), "devin-seat", &mut record).unwrap();
            let counters = crate::gather::counters_path(&root, "made-up-session");
            std::fs::create_dir_all(counters.parent().unwrap()).unwrap();
            std::fs::write(&counters, hooks.to_string()).unwrap();
            tick.pane("devin-seat", &record, clock - 60.0 * minutes, &mut Pass::default());
            let last = tick.pane("devin-seat", &record, clock, &mut Pass::default()).expect("the pane sensor read");
            let state = tick.duty.verdict_with("devin-seat", &tick.bind.census.clone().unwrap()(), &root.join("proc")).map(|(v, _)| format!("{}: {}", v.state, v.reason));
            bones.stop();
            let _ = std::fs::remove_dir_all(&root);
            (last["firing"] == json!(true), format!("{} [seat state {state:?}]", last["reading"].as_str().unwrap_or("")))
        };
        let stood = |name: &str, tail: &'static str, hooks: &Value, waits: bool, turn: Option<bool>| stood_for(3.0, name, tail, hooks, waits, turn);
        const SPINNER: &str = "✻ Pondering… (4m 32s · ↓ 114.0k tokens)\n                    Gemini Neon · high\n";
        for (name, tail) in [("stream", STREAM), ("footer", FOOTER), ("spinner", SPINNER)] {
            let (firing, said) = stood(&format!("drawn-turn-{name}"), tail, &open, true, Some(false));
            assert!(firing && said.contains("[seat state Ok(\"Working"), "{name}, Working with no sign off the screen is called at pane_min_s: {said}");
            let (firing, said) = stood_for(21.0, &format!("hung-tool-{name}"), tail, &open, true, Some(true));
            assert!(firing, "{name}, one tool past seats.turn_stall_s is called: {said}");
        }
        for (name, tail) in [("stream", STREAM), ("footer", FOOTER)] {
            let (firing, said) = stood(&format!("rest-{name}"), tail, &ended, true, None);
            assert!(!firing && said.contains("drawn over, it rests between turns") && said.contains("pid 4243"), "{name}, at rest with its waiter: {said}");
            let (firing, said) = stood(&format!("turn-{name}"), tail, &open, true, Some(true));
            assert!(!firing && said.contains("drawn over, its turn is running (a live tool process"), "{name}, in a turn: {said}");
            let (firing, said) = stood(&format!("deaf-{name}"), tail, &ended, false, None);
            assert!(firing && said.contains("its pane shows no prompt"), "{name}, no waiter: nothing wakes it, so it is called: {said}");
            let (firing, said) = stood(&format!("hung-{name}"), tail, &open, true, None);
            assert!(firing && said.contains("its pane shows no prompt"), "{name}, a turn that opened and went silent is called, waiter or not: {said}");
        }
        let (firing, said) = stood("page", PAGE, &ended, true, None);
        assert!(firing && said.contains("esc to cancel"), "under a CLI's page a row is not taken: {said}");
        for (name, tail, says) in [
            ("exit-heading", "Background work is running\nThe following will stop when you\nexit: ↓\n", "blocked at a CLI prompt"),
            ("exit-row", "The following will stop when you\nexit: ↓\n", "its pane shows no prompt: exit: ↓"),
        ] {
            let (firing, said) = stood(name, tail, &ended, true, None);
            assert!(firing && said.contains(says), "{name}: a seat at its exit dialog is called: {said}");
        }
        let (firing, said) = stood("error", "API Error: 400 invalid_request_error\n", &ended, true, None);
        assert!(firing && said.contains("api error"), "an error screen is seen, not inferred: {said}");
    }

    // danger: login: without seat-health recording and firing on agy sign-in refusals, a signed-out agy seat sits silent with no page.
    #[test]
    fn agy_refused_sign_in_is_recorded_and_fires_needs_a_sign_in_within_one_tick() {
        const PANE_OAUTH: &str = "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com/o/oauth2/auth?state=secret\n\nWaiting for authentication (timeout 60s)...\nOr, paste the authorization code here and press Enter:\n";
        let root = std::env::temp_dir().join(format!("g5-healthtick-agy-signin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();

        // Path A: pane refusal with ZERO rows owed fires immediately on the first tick and writes agy-sign-in.json.
        let (bones, mut tick) = tick_over(&root, PANE_OAUTH);
        tick.bind.tasks = Some(Arc::new(|| Ok(Arc::new(BTreeMap::new()))));
        let Value::Object(mut rec) = json!({
            "seat": "seat-agy",
            "harness": "vendor-cli",
            "family": "gemini-agy",
            "agent_cmd": "env HOME=/h/agy-homes/acct2 /opt/bin/agy --dangerously-skip-permissions",
            "session": "sess-agy-1",
            "started_at": 1000.0
        }) else { unreachable!() };
        crate::record::put_map(&tick.duty.register(), "seat-agy", &mut rec).unwrap();
        let duty = Arc::clone(&tick.duty);
        let mut fact_pass = duty.fact_pass();
        let evs = tick.read_seat("seat-agy", &rec, None, true, 1200.0, &mut Pass::default(), &mut fact_pass);
        let pane_ev = evs.iter().find(|e| e["sensor"] == "pane").expect("pane event");
        assert_eq!(pane_ev["firing"], json!(true), "pane refusal must fire on first tick: {pane_ev:?}");
        let reading = pane_ev["reading"].as_str().unwrap_or("");
        assert!(reading.starts_with("needs a sign-in: "), "must read needs a sign-in: {reading}");
        assert!(!reading.contains("state=secret"), "OAuth URL must be stripped: {reading}");
        assert!(crate::health::agy_signin_path(&root).is_file(), "must record refusal in agy-sign-in.json");
        bones.stop();

        // Path B: agy-usage.json refusal (from `agy usage --json` failing) fires api sensor with "needs a sign-in"
        // even when the pane is idle/clean, and records it to agy-sign-in.json.
        let _ = std::fs::remove_file(crate::health::agy_signin_path(&root));
        std::fs::write(root.join(".state/agy-usage.json"), json!({
            "v": 1, "at": 1300.0, "bucket": "gemini-weekly", "source": "orca", "active_account_id": "id-1",
            "accounts": [
                {"name": "acct1", "account_id": "id-1", "ambient": true, "remaining": 0.4, "read_at": 1300.0, "why": null},
                {"name": "acct2", "account_id": "id-2", "ambient": false, "read_at": 1200.0, "why": "Orca last read it 2.0h ago; its registered home acct2 did not read (agy usage --json exited 1: Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.)"}
            ]
        }).to_string()).unwrap();
        let (bones2, mut tick2) = tick_over(&root, "────────────────────────────────\n> \n────────────────────────────────\n? for shortcuts\n");
        tick2.bind.tasks = Some(Arc::new(|| Ok(Arc::new(BTreeMap::new()))));
        let duty2 = Arc::clone(&tick2.duty);
        let mut fact_pass2 = duty2.fact_pass();
        let evs2 = tick2.read_seat("seat-agy", &rec, None, true, 1360.0, &mut Pass::default(), &mut fact_pass2);
        let api_ev = evs2.iter().find(|e| e["sensor"] == "api").expect("api event");
        assert_eq!(api_ev["firing"], json!(true), "agy-usage refusal must fire api sensor: {api_ev:?}");
        assert!(api_ev["reading"].as_str().unwrap_or("").contains("needs a sign-in: Error: Please sign in to view account usage"), "{api_ev:?}");
        assert!(crate::health::agy_signin_path(&root).is_file(), "agy-usage refusal must be recorded in agy-sign-in.json");

        // Recovery: a finished turn newer than the refusal clears both the sensor and agy-sign-in.json.
        let counters = crate::gather::counters_path(&root, "sess-agy-1");
        std::fs::create_dir_all(counters.parent().unwrap()).unwrap();
        std::fs::write(&counters, json!({"turn-ended-at": 1400.0}).to_string()).unwrap();
        let evs3 = tick2.read_seat("seat-agy", &rec, None, true, 1420.0, &mut Pass::default(), &mut fact_pass2);
        let api_ev3 = evs3.iter().find(|e| e["sensor"] == "api").expect("api event after recovery");
        assert_eq!(api_ev3["firing"], json!(false), "recovery turn must clear firing: {api_ev3:?}");
        assert!(crate::health::active_agy_signin_refusal(&root, &root, "seat-agy", &rec, 1 << 20).is_none());
        bones2.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn api_event_carries_route_watched_and_hook_call_at() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-api-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let (bones, mut tick) = tick_over(&root, "idle\n");
        // proxywatch watches a route of watched-seat only (the fleet-demoxc-qwen-2 shape: absent means unwatched).
        std::fs::write(root.join(".state/proxywatch.json"), json!({
            "ts": 2000.0,
            "upstream": {"qwen4": {"seats": {"watched-seat": {"state": "OK"}}}}
        }).to_string()).unwrap();
        // The seat's own hook record dates a call 5 s ago.
        let counters = crate::gather::counters_path(&root, "sess-api-1");
        std::fs::create_dir_all(counters.parent().unwrap()).unwrap();
        std::fs::write(&counters, json!({"call-at": 1995.0}).to_string()).unwrap();
        let Value::Object(record) = json!({"seat": "api-seat", "harness": "vendor-cli", "cli": "devin", "session": "sess-api-1"}) else { unreachable!() };
        let now = 2000.0;
        let unwatched = tick.api("unwatched-seat", &record, now, false).expect("api event for an unwatched seat");
        assert_eq!(unwatched["route_watched"], json!(false), "{unwatched:?}");
        assert_eq!(unwatched["hook_call_at"], json!(1995.0), "{unwatched:?}");
        let watched = tick.api("watched-seat", &record, now, false).expect("api event for a watched seat");
        assert_eq!(watched["route_watched"], json!(true), "{watched:?}");
        assert_eq!(watched["hook_call_at"], json!(1995.0), "{watched:?}");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pass_caches_preserve_live_expiry_and_screen_transitions() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-cache-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join(".state/seat-rest")).unwrap();
        std::fs::create_dir_all(root.join("freeze")).unwrap();
        let rest_dir = crate::lifecycle::rest_dir(&root);
        let owners = vec!["owner-a".to_owned()];
        let rec = Map::new();

        // 1. Stat-cached rest & freeze holds still expire immediately at live `now` without file changes.
        std::fs::write(
            rest_dir.join("s-rest.json"),
            json!({"v": 1, "seat": "s-rest", "by": "owner-a", "role": "owner", "at": 100.0, "until": 200.0, "ended": null, "because": "nap"}).to_string(),
        ).unwrap();
        let freeze_file = crate::lifecycle::freeze_path(&root, "freeze", "s-frz");
        std::fs::create_dir_all(freeze_file.parent().unwrap()).unwrap();
        std::fs::write(
            &freeze_file,
            json!({"seat": "s-frz", "until": 250.0}).to_string(),
        ).unwrap();
        let mut cache = HealthReadCache::default();
        let now_wall = fleetd_infra::time::now_epoch() + 10.0;
        let (r_open, _) = cache.seat_hold_cached(&root, &rest_dir, "s-rest", &rec, "freeze", &owners, 150.0, now_wall);
        assert!(r_open.unwrap().is_some(), "rest open before until");
        let (r_due, _) = cache.seat_hold_cached(&root, &rest_dir, "s-rest", &rec, "freeze", &owners, 200.0, now_wall);
        assert!(r_due.unwrap().is_none(), "rest must expire immediately at live now");
        let (f_open, _) = cache.seat_hold_cached(&root, &rest_dir, "s-frz", &rec, "freeze", &owners, 200.0, now_wall);
        assert!(f_open.unwrap().is_some(), "freeze open before until");
        let (f_due, _) = cache.seat_hold_cached(&root, &rest_dir, "s-frz", &rec, "freeze", &owners, 250.0, now_wall);
        assert!(f_due.unwrap().is_none(), "freeze must expire immediately at live now");

        // 2. Memoized screen_cache still advances stuck timer on unchanged screens, and RestedLook reacts on tail change.
        let tail_cell = Arc::new(Mutex::new("stuck output
no prompt here
".to_owned()));
        let tail_r = Arc::clone(&tail_cell);
        let (bones, mut tick) = tick_over(&root, "unused");
        tick.bind.pane = Some(Arc::new(move |_s, _r, _f| (Some(tail_r.lock().unwrap().clone()), None)));
        let Value::Object(seat_rec) = json!({"seat": "devin-seat", "harness": "claude-native", "handle": "p1", "project": "fleet"}) else { unreachable!() };
        let mut pass = Pass::default();
        let e1 = tick.pane("devin-seat", &seat_rec, 1000.0, &mut pass).expect("first look");
        assert_eq!(e1["firing"], json!(false));
        assert!(tick.pane.screen_cache.contains_key("devin-seat"), "screen_cache populated");
        let e2 = tick.pane("devin-seat", &seat_rec, 1700.0, &mut pass).expect("past pane_min_s");
        assert_eq!(e2["firing"], json!(true), "unchanged cached screen must still fire past pane_min_s");

        // RestedLook delegates screen memoization to PaneWatch::screen_cache and updates immediately when tail changes.
        tick.pane.screen_cache.remove("devin-seat");
        let h1 = tick.rested("devin-seat", "nap", &seat_rec, 2000.0, &pass);
        assert_eq!(h1.iter().find(|e| e["sensor"] == "pane").unwrap()["live"], json!(false));
        assert!(tick.pane.screen_cache.contains_key("devin-seat"), "rested must memoize via screen_cache");
        let h2 = tick.rested("devin-seat", "nap", &seat_rec, 2100.0, &pass);
        assert_eq!(h2.iter().find(|e| e["sensor"] == "pane").unwrap()["live"], json!(false));
        *tail_cell.lock().unwrap() = "────────────────\n❯ \n────────────────\n".to_owned();
        let h3 = tick.rested("devin-seat", "nap", &seat_rec, 2200.0, &pass);
        assert_eq!(h3.iter().find(|e| e["sensor"] == "pane").unwrap()["live"], json!(true), "changed tail must update rested live");

        // 3. open_rows_cache filters closed rows, reuses on unchanged Arc, and tracks new Arc updates.
        let mk_rows = |status: &str| {
            let mut m = BTreeMap::new();
            let Value::Object(open) = json!({"id": "t/1", "status": status, "owner": "devin-seat", "refs": []}) else { unreachable!() };
            let Value::Object(closed) = json!({"id": "t/2", "status": "closed", "owner": "devin-seat", "refs": []}) else { unreachable!() };
            m.insert("t/1".to_owned(), Arc::new(open));
            m.insert("t/2".to_owned(), Arc::new(closed));
            Arc::new(m)
        };
        let rows_cell = Arc::new(Mutex::new(mk_rows("open")));
        let rc = Arc::clone(&rows_cell);
        tick.bind.tasks = Some(Arc::new(move || Ok(Arc::clone(&rc.lock().unwrap()))));
        assert!(owed_index_cached(&tick.bind, &mut tick.open_rows_cache, 2200.0).unwrap().owes("devin-seat"));
        assert_eq!(tick.open_rows_cache.as_ref().unwrap().1.len(), 1, "closed rows filtered out");
        *rows_cell.lock().unwrap() = mk_rows("closed");
        assert!(!owed_index_cached(&tick.bind, &mut tick.open_rows_cache, 2260.0).unwrap().owes("devin-seat"));

        // 4. FolderPassCache agrees with uncached pane_belongs_elsewhere.
        let mut fc = crate::duty::FolderPassCache::default();
        assert_eq!(
            tick.duty.pane_belongs_elsewhere("devin-seat", &seat_rec, "/tmp/other"),
            tick.duty.pane_belongs_elsewhere_pass("devin-seat", &seat_rec, "/tmp/other", &mut fc),
        );
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lazy_orca_waiting_skips_when_no_unknown_pane_and_queries_once_when_unknown() {
        let root = std::env::temp_dir().join(format!("g5-healthtick-lazy-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let wait_calls = Arc::new(AtomicUsize::new(0));
        let wc = Arc::clone(&wait_calls);
        let tail_cell = Arc::new(Mutex::new("────────────────────────────────\n❯ \n────────────────────────────────\n".to_owned()));
        let tr = Arc::clone(&tail_cell);
        let clock = Arc::new(Mutex::new(1000.0_f64));
        let clk = Arc::clone(&clock);

        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, Some(root.join("chat"))));
        for (seat, handle) in [("seat-a", "h1"), ("seat-b", "h2")] {
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude-native", "handle": handle, "pane_host": "orca"}) else { unreachable!() };
            crate::record::put_map(&duty.register(), seat, &mut rec).unwrap();
        }
        // Three whose window does not read: on a computer that answers it runs no tmux, on one not reached, and one here.
        let ssh = root.join("ssh");
        std::fs::write(&ssh, "#!/bin/sh\n[ \"$7\" = answers ] && { echo 'no server running on /tmp/tmux' >&2; exit 1; }\necho 'ssh: connect to host: Connection timed out' >&2\nexit 255\n").unwrap();
        std::fs::set_permissions(&ssh, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700)).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_census_ssh": ssh}).to_string()).unwrap();
        for (seat, host, node) in [("away-gone", "tmux@answers", "answers"), ("away-unsure", "tmux@silent", "silent"), ("here-runs", "orca", "hub")] {
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude-native", "handle": seat, "pane_host": host, "node": node}) else { unreachable!() };
            crate::record::put_map(&duty.register(), seat, &mut rec).unwrap();
        }
        let bind = Bindings {
            wall: Some(Arc::new(move || *clk.lock().unwrap())),
            pane: Some(Arc::new(move |seat, _r, _f| if seat.starts_with("seat-") { (Some(tr.lock().unwrap().clone()), None) } else { (None, Some("no answer".to_owned())) })),
            waiting: Some(Arc::new(move || {
                wc.fetch_add(1, Ordering::SeqCst);
                let mut m = BTreeMap::new();
                m.insert("h1".to_owned(), crate::host::Waiting { words: "Approve tool?".to_owned(), since: 100.0 });
                m.insert("h2".to_owned(), crate::host::Waiting { words: "Approve tool 2?".to_owned(), since: 100.0 });
                Some(m)
            })),
            tasks: Some(Arc::new(|| Ok(Arc::new(BTreeMap::new())))),
            census: Some(Arc::new(|| {
                let mut c = crate::census::Census::default();
                for (pid, seat, handle) in [(1001, "seat-a", "h1"), (1002, "seat-b", "h2"), (1003, "here-runs", "here-runs")] {
                    c.rows.push(crate::census::Row {
                        pid, ppid: 1, starttime: 1000, comm: "claude".into(), kind: crate::census::Kind::Anthropic,
                        cli: "claude", seat: Some(seat.to_owned()), home: None, attribution: "env", session: None,
                        session_via: None, family_env: None, session_shared: false, harness_pid: None, cwd: None,
                        pane: Some(handle.to_owned()), leader: None, parent_pid: None, headless: false, child: false,
                    });
                    c.by_seat.insert(seat.to_owned(), vec![pid]);
                }
                c
            })),
            ..Default::default()
        };
        mount(&bones, Arc::clone(&duty), bind).unwrap();
        let wait_runs = |want: u64| {
            crate::testwait::until("seat-health run", || bones.job(TICK).is_some_and(|j| j.runs >= want));
        };

        // Pass 1 (at_start): both seats at known idle composer -> `waiting` must NOT be queried.
        wait_runs(1);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 0, "waiting() must be skipped when no seat has an unknown screen");
        let mut unread = duty.pane_questions().expect("pane_questions read").unread;
        unread.sort();
        assert_eq!(unread, ["away-unsure", "here-runs"], "a window its computer says it has not is not named; one not reached, or of a running program, is");

        // Pass 2: both seats show an unknown page -> `waiting` must be queried ONCE for both seats.
        *clock.lock().unwrap() = 1070.0;
        *tail_cell.lock().unwrap() = "Unrecognized vendor modal screen\nno prompt here\n".to_owned();
        let before = bones.job(TICK).unwrap().runs;
        bones.ask(TICK).unwrap();
        wait_runs(before + 1);
        assert_eq!(wait_calls.load(Ordering::SeqCst), 1, "waiting() must be queried once across multiple unknown seats");
        let asked = duty.pane_questions().expect("pane_questions read");
        assert_eq!(asked.waiting.len(), 2, "both unknown seats must receive Orca waiting questions: {asked:?}");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hang_and_wall_door_rollback_switches_read_from_settings() {
        let root = std::env::temp_dir().join(format!("healthtick-switches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = SeatsDuty::new(&root, &root, None);
        let defaults = fleetd_bones::settings::Settings::defaults();
        let s_def = Settings::of(&defaults, &duty, &Bindings::default());
        assert!(s_def.hang.enabled && s_def.hang_restart.enabled && s_def.wall_door);

        let mut off = serde_json::Map::new();
        off.insert("seats.hang_detect.enabled".into(), json!(false));
        off.insert("seats.hang_restart.enabled".into(), json!(false));
        off.insert(crate::walldoor::ENABLED_KEY.into(), json!(false));
        let off_settings = fleetd_bones::settings::Settings::from_values(off).unwrap();
        let s_off = Settings::of(&off_settings, &duty, &Bindings::default());
        assert!(!s_off.hang.enabled && !s_off.hang_restart.enabled && !s_off.wall_door);
        let _ = std::fs::remove_dir_all(&root);
    }
}
