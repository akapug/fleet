//! Duty 10: planner, capacity, creds, quota.
//!
//! The capacity model has ONE resolver (`capacity::Inputs::resolve`): a seat's subagent limit and the source that said it.
//! Every surface renders that same pair: `fleet capacity set` (what the door now enforces), `fleet capacity board` (each
//! seat's authorized cap) and the spawn door's facts (`facts`, read by the kept TS rule subagent_cap.ts from the resident's
//! held reading, `resident`; the front wires them into duty 6's rule host with `Planner::facts`). A reading that could
//! not measure is UNKNOWN with its reason, never a number.

#![deny(unsafe_code)]
// The common capacity record's pool rows are one json! each (publisher::kernel), past the default macro depth.
#![recursion_limit = "256"]

#[path = "cost/agentcost.rs"]
mod agentcost;
pub use agentcost::stated_kind;
#[path = "cost/helperresults.rs"]
mod helperresults;
#[path = "cost/transcriptrow.rs"]
mod transcriptrow;
pub mod accounts;
#[path = "meters/apicredit.rs"]
pub mod apicredit;
#[path = "meters/agymeter.rs"]
pub mod agymeter;
pub mod autoswitch;
#[path = "accounts/credhomes.rs"]
pub mod credhomes;
pub mod board;
#[path = "board/budget.rs"]
mod board_budget;
#[path = "board/build.rs"]
mod board_build;
#[path = "board/hookless.rs"]
mod board_hookless;
#[path = "board/lines.rs"]
mod board_lines;
#[path = "board/load.rs"]
mod board_load;
#[path = "board/pools.rs"]
mod board_pools;
#[path = "board/serve.rs"]
mod board_serve;
#[path = "board/startable.rs"]
mod board_startable;
pub mod burn;
pub mod capacity;
#[path = "capacity/capexpiry.rs"]
pub(crate) mod capexpiry;
pub mod census;
#[path = "census/agy.rs"]
mod census_agy;
#[path = "census/knobs.rs"]
mod census_knobs;
#[path = "census/readers.rs"]
mod census_readers;
#[path = "census/shells.rs"]
mod census_shells;
#[path = "census/state.rs"]
mod census_state;
#[path = "census/tail.rs"]
mod census_tail;
#[path = "census/transcripts.rs"]
mod census_transcripts;
#[path = "census/walk.rs"]
mod census_walk;
#[path = "capacity/ceilings.rs"]
pub mod ceilings;
#[path = "capacity/capverbs.rs"]
pub mod capverbs;
pub mod clock;
#[path = "codex/codexbudget.rs"]
pub mod codexbudget;
#[path = "codex/codexautoreset.rs"]
pub mod codexautoreset;
#[path = "codex/codexreset.rs"]
pub mod codexreset;
#[path = "cost/contextcost.rs"]
pub mod contextcost;
#[path = "codex/codexstore.rs"]
pub mod codexstore;
#[path = "codex/codexverbs.rs"]
pub mod codexverbs;
pub mod creds;
pub(crate) use fleetd_seats::devinlive as devin;
#[path = "door/doorb.rs"]
pub mod doorb;
#[path = "door/facts.rs"]
pub mod facts;
pub mod gz;
mod key429;
#[path = "plan/lend.rs"]
pub mod lend;
#[path = "capacity/hubroof.rs"]
pub mod hubroof;
#[path = "capacity/familyboard.rs"]
pub mod familyboard;
#[path = "meters/keyspend.rs"]
mod keyspend;
#[path = "meters/keybudget.rs"]
pub mod keybudget;
#[path = "capacity/lanes.rs"]
pub mod lanes;
#[path = "meters/localmeter.rs"]
pub mod localmeter;
pub mod meters;
pub mod looptest;
pub mod modes;
#[path = "modes/agy.rs"]
mod modes_agy;
#[path = "modes/burn.rs"]
mod modes_burn;
#[path = "modes/free.rs"]
mod modes_free;
#[path = "modes/judge.rs"]
mod modes_judge;
#[path = "modes/members.rs"]
mod modes_members;
#[path = "modes/multiplier.rs"]
mod modes_multiplier;
#[path = "modes/sense.rs"]
mod modes_sense;
#[path = "modes/spend.rs"]
mod modes_spend;
#[path = "modes/table.rs"]
mod modes_table;
#[path = "modes/weekly.rs"]
mod modes_weekly;
#[path = "meters/moneyread.rs"]
pub mod moneyread;
#[path = "meters/orcaread.rs"]
pub mod orcaread;
#[path = "meters/offboard.rs"]
pub mod offboard;
#[path = "proxy/offpeak.rs"]
pub mod offpeak;
pub mod plan;
pub mod planlead;
#[path = "planlead/match.rs"]
mod planlead_match;
#[path = "planlead/morning_note.rs"]
mod planlead_morning_note;
#[path = "planlead/rows.rs"]
mod planlead_rows;
#[path = "planlead/starved.rs"]
mod planlead_starved;
#[path = "planlead/state.rs"]
mod planlead_state;
#[path = "planlead/tail.rs"]
mod planlead_tail;
#[path = "planlead/tick.rs"]
mod planlead_tick;
pub mod pools;
#[path = "proxy/proxywall.rs"]
pub mod proxywall;
#[path = "proxy/proxydrift.rs"]
pub mod proxydrift;
#[path = "proxy/proxymgmt.rs"]
pub mod proxymgmt;
#[path = "proxy/proxyquota.rs"]
mod proxyquota;
#[path = "proxy/proxywatch.rs"]
mod proxywatch;
mod modetell;
mod probe;
pub mod publisher;
#[path = "door/reading.rs"]
pub mod reading;
#[path = "capacity/machinewait.rs"]
mod machinewait;
#[path = "door/resident.rs"]
pub mod resident;
#[path = "pools/rooms.rs"]
pub mod rooms;
#[path = "plan/rowmove.rs"]
pub mod rowmove;
pub mod seatlive;
#[path = "settings/settingends.rs"]
pub(crate) mod settingends;
pub mod settings;
#[path = "capacity/stated.rs"]
pub mod stated;
#[path = "proxy/proxy429.rs"]
pub mod proxy429;
#[path = "meters/tokencost.rs"]
pub mod tokencost;
#[path = "meters/usagefold.rs"]
pub mod usagefold;
#[path = "meters/statusreading.rs"]
pub mod statusreading;
#[path = "meters/usageread.rs"]
pub mod usageread;
#[path = "capacity/width.rs"]
pub mod width;
#[path = "meters/vendorread.rs"]
pub mod vendorread;
#[path = "meters/golimits.rs"]
pub mod golimits;
#[path = "meters/goallowance.rs"]
pub mod goallowance;
#[path = "capacity/words.rs"]
pub mod words;
#[path = "capacity/standby.rs"]
pub mod standby;

use fleetd_infra::duty::{Call, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A fact this duty answers for another duty's reader: the fact's args (a seat, the census's `enough`) and the call's
/// payload in, the fact's JSON out.
pub type FactReader = Arc<dyn Fn(&Value, &Value) -> Result<Value, String> + Send + Sync>;

/// The lane ledger's read for another duty's verb (`fleet q lanes`): a session payload in, `census::Census::lanes`'s
/// document out (`{live, rows?, shells?, why?, shells_why?}`). Bound by the front's composition (`duties_at`), because duty
/// 8 may not depend on this crate.
pub type LanesReader = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// Each subagent's running verdict for another duty's reader (duty 8's lane-end census): a session payload and the
/// reading's clock in, `census::Census::running`'s {agent id: running, None when its tail did not read} out, or UNKNOWN.
/// Bound by the front's composition for the same reason as [`LanesReader`].
pub type RunningReader =
    Arc<dyn Fn(&Value, f64) -> Result<std::collections::BTreeMap<String, Option<bool>>, String> + Send + Sync>;

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "planner, capacity, creds, quota";

pub const VERBS: &[&str] = &[
    "accounts", "accounts names", "accounts short", "accounts store",
    "autoswitch", "burn", "capacity", "codex capacity", "codex list", "codex pool", "codex pooled", "codex unpool", "creds",
    "offpeak", "q context-cost", "q cost", "q family-lanes", "q width",
    "plan", "q compat fleet plan",
];

/// One push to the owner's phone: `(body, kind, source, title) -> accepted` (duty 14's notifier, bound by the front).
pub type Push = Arc<dyn Fn(&str, &str, &str, &str) -> bool + Send + Sync>;
/// One room row as fleet's `proxywatch` sender: `(room, text, key)`, where the room takes a key once (the front binds duty 9's
/// chat store).
pub type NoticePost = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// The other duties' readers and doors this duty's clock bodies use (the front's composition binds them).
#[derive(Clone, Default)]
pub struct Seams {
    /// {claude session id: seat} (duty 2's register and live census).
    pub sessions: Option<agentcost::Sessions>,
    /// The escalation seat for work no seat holds.
    pub lead: Option<agentcost::Lead>,
    /// One keyed row to a seat (duty 9, from duty 5's `bones` sender).
    pub tell: Option<agentcost::Tell>,
    /// One push to the owner's phone (duty 14, `fleet notify push`).
    pub push: Option<Push>,
    /// One room row for the Codex reset's notices.
    pub notice_post: Option<NoticePost>,
    pub tasks: Option<width::Tasks>,
    /// Duty 8's read for the lead's hourly row: a project's authored lead (the queued rows and the custody receipts it
    /// also reads are the board's sources, `board::Sources::pull` and `digest`, which `fleet plan` reads too).
    pub lead_of: Option<planlead::LeadOf>,
    /// The measured checkout's trunk, read for the paths the lead's hourly row's offered rows cite.
    pub trunk: Option<planlead::Trunk>,
    /// Duty 8's handoff door, by which the lead's tick moves a ready row to a seat with room.
    pub hand: Option<rowmove::Hand>,
    pub forgotten: Option<planlead::Forgotten>,
}

/// Duty 10 on the front's seam, serving one state root, with its resident reading.
pub struct Planner {
    state_root: PathBuf,
    resident: Arc<resident::Resident>,
    /// Other duties' readers the board reads (seat verdicts, the task fold), bound by the front's composition.
    sources: board::Sources,
    settings: Option<Arc<fleetd_store::SettingsDuty>>,
    memos: seatlive::Clock,
    /// Whom the memo writer tells of a published count that differs from the living helpers, bound with `bodies`' doors.
    red: seatlive::Red,
    plan: plan::Plan,
    /// Coalesced autoswitch refusal-kick controller: duty 6 hands it served refusal events.
    kicker: Arc<autoswitch::Kicker>,
    agentcost: Arc<std::sync::Mutex<agentcost::Reading>>,
    contextcost: std::sync::Mutex<contextcost::Reading>,
    /// The width sensor, once kept on duty 5's clock (`keep_width`): its `width.notes` fact reads through it.
    width: std::sync::OnceLock<Arc<width::Width>>,
    usage_fold: Arc<std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, usagefold::MinutesFold)>>>,
    go_fold: Arc<goallowance::FoldSlot>,
    board_budget: board::Budget,
    burn_fold: std::sync::Mutex<burn::NativeFold>,
    /// Dedicated off-clock Codex budget/runway/seat-burn worker configuration and handle.
    codex_budget_live: bool,
    codex_budget_home: Option<PathBuf>,
    codex_budget: std::sync::Mutex<Option<codexbudget::Worker>>,
}

impl Planner {
    /// Start the duty with no other duty's reader bound: its resident reading is held before this returns.
    pub fn new(state_root: &Path) -> Planner {
        Planner::with(state_root, board::Sources::default())
    }

    /// Start the duty over the other duties' readers (the front's composition, `fleetd_front::duties_at`): the board's
    /// verdicts and task fold, and the process census the resident asks from round 0.
    pub fn with(state_root: &Path, sources: board::Sources) -> Planner {
        let resident = Arc::new(resident::Resident::start_full(state_root, sources.program.clone(), sources.live.clone()));
        if let Some(helpers) = sources.helpers.clone() {
            resident.count_helpers(helpers);
        }
        let red = seatlive::Red::default();
        let memos = seatlive::Clock::start(seatlive::SeatLive::new(seatlive::Wired {
            resident: Arc::clone(&resident),
            root: state_root.to_path_buf(),
            rows: sources.rows.clone(),
            chat_dir: sources.chat_dir.clone(),
            sessions_dir: sources.sessions_dir.clone(),
            red: Arc::clone(&red),
            tasks: sources.tasks.clone(),
            lands: sources.lands.clone(),
        }));
        let planner = Planner {
            state_root: state_root.to_path_buf(),
            resident,
            sources,
            settings: None,
            memos,
            red,
            plan: plan::Plan::default(),
            kicker: Arc::new(autoswitch::Kicker::new()),
            agentcost: Arc::new(std::sync::Mutex::new(agentcost::Reading::new(state_root))),
            contextcost: std::sync::Mutex::new(contextcost::Reading::new(state_root)),
            width: std::sync::OnceLock::new(),
            usage_fold: Arc::new(std::sync::Mutex::new(None)),
            go_fold: Arc::new(std::sync::Mutex::new(None)),
            board_budget: board::Budget::default(),
            burn_fold: std::sync::Mutex::new(burn::NativeFold::default()),
            codex_budget_live: false,
            codex_budget_home: None,
            codex_budget: std::sync::Mutex::new(None),
        };
        planner.set_board_budget_s(board::BOARD_BUDGET_S);
        planner.set_board_fresh_s(board::BOARD_FRESH_S);
        planner
    }

    /// Use the front's settings product, including its authored project registry, for scoped cap writes.
    pub fn with_settings(mut self, settings: Arc<fleetd_store::SettingsDuty>) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Test-only override for the board wait budget (default 8 s).
    pub fn set_board_budget_s(&self, secs: f64) {
        self.board_budget.set_budget_s(secs);
    }

    /// Test-only override for the board fresh-cache window (default 30 s; 0 reads every call).
    pub fn set_board_fresh_s(&self, secs: f64) {
        self.board_budget.set_fresh_s(secs);
    }

    /// Configure the dedicated off-clock Codex budget worker, started on `Duty::serving` when `live` is true.
    pub fn with_codex_budget(mut self, live: bool, user_home: Option<PathBuf>) -> Self {
        self.codex_budget_live = live;
        self.codex_budget_home = user_home;
        self
    }

    /// One seat's hook event, after its answer (duty 6's observer, bound by the front's composition): the memo writer
    /// takes it on its own thread.
    pub fn note(&self, n: seatlive::Note) {
        self.memos.note(n);
    }

    /// One served hook event (duty 6's event observer, bound by the front's composition): kicks one autoswitch pass on a
    /// weekly-limit refusal without blocking the hook call.
    pub fn note_event(&self, event: &str, payload: &Map<String, Value>) {
        // A front that binds no seat doors has no switch to kick (the live front always binds them).
        if let Some(seams) = self.sources.autoswitch.clone() {
            self.kicker.on_hook_event(&self.state_root, seams, event, payload);
        }
    }

    /// The resident reading the door's facts come from.
    pub fn resident(&self) -> &resident::Resident {
        &self.resident
    }

    pub fn bodies(&self, seams: Seams) -> Vec<(&'static str, fleetd_bones::clock::Mount)> {
        use fleetd_bones::clock::Mount;
        let root = &self.state_root;
        if let (Some(lead), Some(tell)) = (seams.lead.clone(), seams.tell.clone()) {
            let _ = self.red.set((lead, tell));
        }
        let seats_resident = Arc::clone(&self.resident);
        let seats_read: planlead::Seats = Arc::new(move |now: f64| {
            let held = seats_resident.held();
            crate::reading::picker_room(&held.inputs, &held.room, now)
        });
        vec![
            (agentcost::PASS_ID, Mount {
                inputs: Vec::new(),
                due_in: Some(agentcost::Pass::first(root)),
                at_start: false,
                doc: agentcost::PASS_DOC.to_owned(),
                body: Box::new(agentcost::Pass::new(root, Arc::clone(&self.agentcost))),
            }),
            (agentcost::SENSOR_ID, Mount {
                inputs: Vec::new(),
                due_in: Some(agentcost::Sensor::first(root)),
                at_start: false,
                doc: agentcost::SENSOR_DOC.to_owned(),
                body: Box::new(agentcost::Sensor::new(root, Arc::clone(&self.agentcost), seams.sessions.clone(), seams.lead.clone(), seams.tell.clone())),
            }),
            (probe::PASS_ID, Mount {
                inputs: Vec::new(),
                due_in: Some(probe::Pass::every(root)),
                at_start: false,
                doc: probe::PASS_DOC.to_owned(),
                body: Box::new(probe::Pass::new(root, capexpiry::Doors { tell: seams.tell.clone(), push: seams.push.clone(), lead: seams.lead.clone(), fab: Some(fleetd_infra::fabhome::for_global(root)) }, self.sources.rows.clone())),
            }),
            (modetell::PASS_ID, Mount {
                inputs: vec![fleetd_bones::clock::Input::File(root.join(crate::settings::OVERRIDES))],
                due_in: None,
                at_start: true,
                doc: modetell::PASS_DOC.to_owned(),
                body: Box::new(modetell::Pass::new(root, seams.tell.clone())),
            }),
            (planlead::PASS_ID, Mount {
                inputs: vec![
                    fleetd_bones::clock::Input::Event(fleetd_tasks::resident::after::FREED.into()),
                    fleetd_bones::clock::Input::Event(fleetd_tasks::close_proposal::PUBLISHED.into()),
                ],
                due_in: None,
                at_start: true,
                doc: planlead::PASS_DOC.to_owned(),
                body: Box::new(planlead::Tick::new(root, planlead::Reads {
                    pull: self.sources.pull.clone(),
                    digest: self.sources.digest.clone(),
                    lead_of: seams.lead_of,
                    tell: seams.tell.clone(),
                    rows: self.sources.tasks.clone(),
                    seats: Some(seats_read),
                    trunk: seams.trunk.clone(),
                    fill: self.sources.fill.clone(),
                    hand: seams.hand.clone(),
                    makers: self.sources.makers.clone(),
                    full_rows: self.sources.full_rows.clone(),
                    lands: self.sources.lands.clone(),
                    carried: self.sources.carried.clone(),
                    forgotten: seams.forgotten.clone(),
                })),
            }),
            (key429::alarm::PASS_ID, Mount {
                inputs: Vec::new(),
                due_in: Some(key429::alarm::Pass::first(root)),
                at_start: false,
                doc: key429::alarm::PASS_DOC.to_owned(),
                body: Box::new(key429::alarm::Pass::new(root, seams.tell.clone(), seams.push.clone())),
            }),
            (publisher::PASS_ID, Mount {
                inputs: publisher::Pass::inputs(root),
                due_in: Some(publisher::Pass::first(root)),
                at_start: false,
                doc: publisher::PASS_DOC.to_owned(),
                body: Box::new(publisher::Pass::new(root)),
            }),
            (proxywatch::PASS_ID, Mount {
                inputs: Vec::new(),
                due_in: Some(proxywatch::Pass::first_delay(root)),
                at_start: false,
                doc: proxywatch::PASS_DOC.to_owned(),
                body: Box::new(proxywatch::Pass::new(root, self.sources.program.clone())
                    .with_notice_doors(seams.push.clone(), seams.notice_post.clone())),
            }),
            (usagefold::FACTS_PASS_ID, Mount {
                inputs: usagefold::FactsPass::inputs(root),
                due_in: Some(usagefold::FactsPass::first(root)),
                at_start: false,
                doc: usagefold::FACTS_PASS_DOC.to_owned(),
                body: Box::new(usagefold::FactsPass::new(root, self.sources.clone(), Arc::clone(&self.usage_fold), Arc::clone(&self.go_fold))),
            }),
        ]
    }

    /// Each seat's waiting work at `now`, from the mounted width's last pass ([`width::Width::waiting`]).
    pub fn waiting(&self, now: f64) -> Option<std::collections::BTreeMap<String, fleetd_bones::lanecap_sample::SeatWaiting>> {
        self.width.get()?.waiting(now)
    }

    /// The width sensor, with its producer already running inside duty 8's idle-seat tick. Mounts the remedies, the
    /// projection and the subscriptions, and keeps the sensor for `width.notes`.
    pub fn keep_width(&self, bones: &fleetd_bones::Bones, width: Arc<width::Width>) -> Result<(), String> {
        width::mount_parts(bones, &width, false)?;
        self.width.set(width).map_err(|_| "the width sensor is mounted already".to_string())
    }

    /// The lane ledger's read for one session (`census::Census::lanes`), for a duty whose verb prints the lane board:
    /// the SAME census `subagents.live` counts, so two instruments over one table never disagree. The front's composition
    /// binds this closure into duty 8 (duty 8 may not depend on this crate: planner->bones, hooks->tasks is a cycle).
    pub fn lanes_reader(&self) -> crate::LanesReader {
        let resident = Arc::clone(&self.resident);
        Arc::new(move |payload: &Value| resident.lanes(payload))
    }

    pub fn plan_owner(&self, args: &[String]) -> fleetd_infra::duty::CliAnswer {
        let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
        self.plan.owner(&self.state_root, &self.sources, args, now)
    }

    /// Each subagent's running verdict from the same census (`census::Census::running`), for duty 8's lane-end tick: its
    /// cursors are this census's, so the tick reads only what its sessions appended since the last read.
    pub fn running_reader(&self) -> crate::RunningReader {
        let resident = Arc::clone(&self.resident);
        Arc::new(move |payload: &Value, now: f64| resident.running(payload, now))
    }

    /// Whose helper a pid found in a room is, for the doors that refuse an occupied room (`Tasks::with_pid_namer`).
    pub fn pid_namer(&self) -> fleetd_tasks::PidNamer {
        let resident = Arc::clone(&self.resident);
        let state_dir = self.state_root.join(".state");
        Arc::new(move |asker, pid, room| {
            let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
            resident.name_pid(&state_dir, asker, pid, room, now)
        })
    }

    /// The door's facts, by name, for duty 6's rule host (wired by the front's composition): each reads the held reading.
    /// `width.notes` reads the mounted width sensor (none mounted: no clause).
    pub fn facts(&self) -> Vec<(String, FactReader)> {
        let mut out: Vec<(String, FactReader)> = facts::NAMES
            .iter()
            .map(|&name| {
                let r = Arc::clone(&self.resident);
                let reader: FactReader = Arc::new(move |args: &Value, payload: &Value| {
                    if name == facts::CAPACITY_LINE {
                        if let Some(wall) = args.get("wall") {
                            let px = r.seat_px(args);
                            return Ok(Value::from(reading::line_with_wall(args, wall.as_str(), px)));
                        }
                    }
                    if name == facts::READ {
                        return r.fact_for_capacity_note(args, payload);
                    }
                    r.fact(name, args, payload)
                        .unwrap_or_else(|| Err(format!("{name}: no such duty 10 fact")))
                });
                (name.to_string(), reader)
            })
            .collect();
        let held = self.width.get().cloned();
        let notes: FactReader = Arc::new(move |args: &Value, _payload: &Value| {
            let now = UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            Ok(Value::from(held.as_ref().map(|w| w.notes(args.as_str().unwrap_or_default(), now)).unwrap_or_default()))
        });
        out.push((width::NOTES_FACT.to_string(), notes));
        let held = self.width.get().cloned();
        let room: FactReader = Arc::new(move |args: &Value, _: &Value| {
            let now = UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            Ok(held.as_ref().map_or(Value::Null, |w| w.room(args.as_str().unwrap_or_default(), now)))
        });
        out.push((width::ROOM_FACT.to_string(), room));
        let held = self.width.get().cloned();
        let owing: FactReader = Arc::new(move |_: &Value, _: &Value| {
            let now = UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
            Ok(Value::from(held.as_ref().map(|w| w.owing(now)).unwrap_or_default()))
        });
        out.push((width::OWING_FACT.to_string(), owing));
        out
    }
}

impl Duty for Planner {

    fn number(&self) -> u8 {
        10
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        VERBS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let now = UtcTimestamp::now()
            .ok_or_else(|| Refusal::with("internal_error", "the wall clock reads no UTC instant"))?
            .as_unix_f64();
        let verb = Verb {
            state_root: &self.state_root,
            caller: Caller::of(call),
            stdin: call.stdin(),
            now,
            sources: &self.sources,
            deadline: Some(call.deadline),
        };
        let words = call.words();
        let answer = match words.first().map(String::as_str) {
            Some("accounts") => accounts::serve(&verb, &words[1..]),
            Some("autoswitch") => {
                let answer = autoswitch::serve(&verb, &words[1..]);
                if let Some(seams) = self.sources.autoswitch.clone().filter(|_| stated_or_set(call.request)) {
                    self.kicker.watch_wall(&self.state_root, seams.clone());
                    self.kicker.follow_pass(&self.state_root, seams, autoswitch::FOLLOW_PASS);
                }
                answer
            }
            Some("burn") => burn::serve(&verb, &words[1..], &self.burn_fold),
            Some("capacity") if words.len() == 1 || words.get(1).map(String::as_str) == Some("board") => {
                board::serve_held(
                    &verb,
                    if words.len() > 2 { &words[2..] } else { &[] },
                    Some(Arc::clone(&self.usage_fold)),
                    Some(Arc::clone(&self.go_fold)),
                    Some(&self.board_budget),
                )
            }
            Some("capacity") => capverbs::serve_in(&verb, &words[1..], self.settings.as_deref().map(|s| (s, call))),
            Some("codex") => codexverbs::serve(&verb, &words[1..]),
            Some("creds") => creds::serve_in(&verb, &words[1..], Some(&*self.usage_fold)),
            Some("offpeak") => offpeak::verb(&self.state_root, &words[1..]),
            Some("plan") => self.plan.compat(&self.state_root, &self.sources, &words[1..], now),
            Some("q") if words.get(1..4).is_some_and(|w| w == ["compat", "fleet", "plan"]) => {
                self.plan.compat(&self.state_root, &self.sources, &words[4..], now)
            }
            Some("q") if words.get(1).map(String::as_str) == Some("width") => match self.width.get() {
                Some(w) => fleetd_infra::duty::CliAnswer::out(0, w.lines(&words[2..], now)),
                None => fleetd_infra::duty::CliAnswer::refuse(1, "fleet q width: the width sensor is not mounted on this front; nothing was read".into()),
            },
            Some("q") if words.get(1).map(String::as_str) == Some("cost") => {
                agentcost::serve_bounded(&self.agentcost, &self.state_root, &words[2..], now)
            }
            Some("q") if words.get(1).map(String::as_str) == Some("context-cost") => {
                self.contextcost.lock().unwrap_or_else(|p| p.into_inner()).lines(&words[2..], now)
            }
            Some("q") if words.get(1).map(String::as_str) == Some("family-lanes") => {
                familyboard::serve(&verb, &self.resident.held(), &words[2..])
            }
            _ => return Err(Refusal::new("unsupported_operation")),
        };
        // This duty's own write moves the door at once, before its answer is read.
        if is_set(call.request) {
            self.resident.refresh();
        }
        Ok(answer.to_value())
    }

    fn serving(&self) {
        if !self.codex_budget_live {
            return;
        }
        let mut held = self.codex_budget.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            match codexbudget::Worker::start(
                self.state_root.clone(),
                self.codex_budget_home.clone(),
                Arc::new(codexbudget::fetch_curl),
            ) {
                Ok(worker) => *held = Some(worker),
                Err(e) => eprintln!("fleetd: codexbudget: worker did not start ({e})"),
            }
        }
    }

    fn stop(&self) {
        autoswitch::join_passes(&self.state_root, std::time::Duration::from_secs(30));
        if let Some(mut worker) = self.codex_budget.lock().unwrap_or_else(|e| e.into_inner()).take() {
            worker.stop();
        }
        self.kicker.stop();
        self.memos.stop();
        self.resident.stop();
    }

    /// `fleet capacity set` writes the settings; `fleet capacity stated add|paste` writes the stated-usage ledger. Every
    /// other verb of this duty reads.
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(stated_or_set as Writes)
    }
}

/// Whether a `cli.run` request is `fleet capacity set`: the write that moves the door.
fn is_set(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("capacity") && matches!(words.get(1).map(String::as_str), Some("set" | "probe"))
}

/// The classifier: whether a `cli.run` request is `fleet capacity set` or `fleet capacity stated add|paste` (the two
/// writes of this duty). `stated` alone, and `stated --json`, only read.
fn stated_or_set(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    // `fleet offpeak --apply` rewrites the gated seat proxy configs (offpeakverb.py `apply_pass`); every other spelling reads.
    if words.first().map(String::as_str) == Some("offpeak") {
        return words.iter().any(|w| w == "--apply");
    }
    // `fleet autoswitch` switches, retargets, moves and posts unless it is a dry run or asks for help.
    if words.first().map(String::as_str) == Some("autoswitch") {
        return !words.iter().any(|w| ["--dry-run", "-h", "--help", "help"].contains(&w.as_str()));
    }
    if words.first().map(String::as_str) != Some("capacity") {
        return false;
    }
    match words.get(1).map(String::as_str) {
        Some("set") => true,
        // `fleet capacity probe` writes the cap words its rules rule, unless it is a dry run.
        Some("probe") => !words.iter().any(|w| w == "--dry"),
        Some("stated") => matches!(words.get(2).map(String::as_str), Some("add" | "paste")),
        _ => false,
    }
}

/// One verb call as this duty's bodies read it: the state root this server serves, the proved caller, the call's stdin
/// (a verb that takes a body, e.g. `capacity stated paste`), and now.
pub struct Verb<'a> {
    pub state_root: &'a Path,
    pub caller: Caller,
    pub stdin: Option<&'a str>,
    pub now: f64,
    pub sources: &'a board::Sources,
    pub deadline: Option<std::time::Instant>,
}

#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub principal: String,
    /// The seat the key proves, by name (fleetd_infra Call::seat), never the identity store's seat_id.
    pub seat: Option<String>,
    pub name: Option<String>,
    pub capabilities: Vec<String>,
}

impl Caller {
    /// The caller a call's identity row names.
    pub fn of(call: &Call<'_>) -> Caller {
        let text = |k: &str| call.caller_text(k).map(str::to_owned);
        Caller {
            principal: text("principal_id").unwrap_or_default(),
            seat: call.seat().map(str::to_owned),
            name: text("name"),
            capabilities: call
                .caller
                .and_then(|c| c.get("capabilities"))
                .and_then(Value::as_array)
                .map(|caps| {
                    caps.iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    pub fn holds(&self, capability: &str) -> bool {
        !capability.is_empty() && self.capabilities.iter().any(|c| c == capability)
    }

    /// The name a ledger row records as `who`: the seat, else the key's name, else its principal.
    pub fn who(&self) -> &str {
        self.seat
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or(&self.principal)
    }
}

#[cfg(test)]
mod caller_seat_tests {
    use super::*;

    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    fn caller_of(row: &Value) -> Caller {
        let req = Map::new();
        Caller::of(&Call { op: WORDS_OP, request: &req, caller: Some(row), roster: &Nobody, deadline: std::time::Instant::now() })
    }

    /// The identity store keys a seat by a fresh id beside its name (fleetd-seats identity/store/write.rs): the caller's
    /// seat (capverbs' own-seat check) and the `who` a ledger row records are its name, never its seat_id.
    #[test]
    fn a_caller_s_seat_is_its_name_never_its_seat_id() {
        let seated = caller_of(&serde_json::json!({"principal_id": "p-a", "seat_id": "4b1d9e0c2f7a4e3b", "name": "fr"}));
        assert_eq!((seated.seat.as_deref(), seated.who()), (Some("fr"), "fr"));
        let unit = caller_of(&serde_json::json!({"principal_id": "p-u", "seat_id": null, "name": "unit-key"}));
        assert_eq!((unit.seat.as_deref(), unit.who()), (None, "unit-key"));
    }
}

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
// The one-shot loopback listener for wire tests (rust/testsupport/loopback.rs).
#[cfg(test)]
#[path = "../../../testsupport/loopback.rs"]
mod loopback;

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
