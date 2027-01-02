//! Duty 2 on the front's seam (`fleetd_infra::duty`): the `fleet seat …` verbs this crate can serve today, and the
//! classifier the words router uses to tell a write from a read.
//!
//! ## Only the verbs whose answer this crate fully determines
//!
//! ## Withheld, and why (never faked)
//!
//! A words call the router does not hand here (anything under `fleet seat` other than these verbs) is answered by
//! the front as `not_implemented` naming duty 2, because no claimed verb begins it — that is the honest answer for a
//! verb this crate does not serve yet.

#[path = "../start/args.rs"]
pub mod start_args;
pub mod adopt;
#[path = "../start/env.rs"]
pub mod start_env;
/// The writable copy a launch loads in place of a plugin folder inside a sealed release (start_env stays a pure read).
#[path = "../start/plugin_copy.rs"]
pub mod plugin_copy;
#[path = "../start/launch_flags.rs"]
pub mod launch_flags;
#[path = "../start/permission.rs"]
pub mod start_permission;
#[path = "../model.rs"]
pub mod model;
#[path = "../seatreads.rs"]
mod seatreads;
#[path = "../restorelaunch.rs"]
pub(crate) mod restorelaunch;
#[path = "cuts.rs"]
pub mod cuts;
#[path = "../nodedoor.rs"]
mod nodedoor;
#[path = "../seatset.rs"]
pub(crate) mod seatset;
#[path = "../handoff.rs"]
pub(crate) mod handoff;

#[path = "../duty.rs"]
mod runtime_seam;

mod addfill;
pub use addfill::agent_programs;
mod enrolment;
mod best;
mod chart;
mod settled;
mod composers;
mod desk;
mod downup;
mod expertwake;
mod ownrecord;
mod silentdrop;
mod folding;
mod guestdoor;
mod turndoor;
mod identity_admin;
mod key_renew;
mod lifecycle;
mod observations;
mod pane_typing;
mod presence;
mod legacy_projects;
pub(crate) use legacy_projects::allow_who;
mod rehome;
mod restart_copy;
mod noderelaunch;
mod relaunch;
// The hung remedy of seat-health (crate::healthtick) ends a process no queue holds; it still writes the door its start
// reads, through these two and no wider opening of the module.
pub(crate) use relaunch::{door_ending, door_kept};
mod roster;
mod sessions_resume;
// `fleet watch`: the verb's exec and `fleetd watch`, the process it execs (main.rs).
pub mod watch;
pub(crate) mod seattable;
pub(crate) mod settings;
mod start;
pub(crate) use start::{folder_gone, FolderPassCache};
pub use start::{off_own_account, signed_in_home, Stands};
mod teams;
mod tiergroup;
mod waitingnote;
mod wall;
mod windows;
mod who;
pub use who::{Now, Resolved, SeatNow};

pub(crate) use fleetd_infra::argv::asks_help;
use fleetd_infra::filecache::FileStamp;
use crate::identity::store::scope;
use crate::identity::{self, FaceError, FacesRead};
use std::sync::Arc;
use crate::record::{self, Register};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use enrolment::seat_add;
#[cfg(test)]
use folding::switch_resume;
pub use guestdoor::{is_guest, STARTED as GUEST_STARTED};
pub use turndoor::RUNS as TURN_RUNS;
pub(crate) use guestdoor::{gate_node, elsewhere, guest_of, SESSIONS_KEY as GUEST_SESSIONS_KEY};
pub use folding::{HostOf, seat_fold_undo_on};
pub use composers::seat_composers_on;
pub use desk::converge_desks;
pub use downup::{seat_down_on, seat_up_on};
use folding::{handoff_recover, seat_autocompact, seat_fold, seat_fold_undo};
pub use identity_admin::may_act_on_seat;
use identity_admin::{add_may_act, key_names, may_act, seat_identity_status, seat_key, seat_key_as, seat_promote};
mod pane_press;
pub use pane_press::{pressed_line, Press, PressDone, PressRefused};
pub(crate) use identity_admin::{may_promote, name_gain, require_manage};
pub use lifecycle::{AfterRest, OwnReads, OwnTimers, RestEndOutcome, RestEnded, ROWS_TO_DEFAULT, ROWS_TO_KEY, SUPERVISE_FLAGS};
use lifecycle::{
    BEACONLESS_GRACE_DEFAULT_S, end_seat_pane, live_panes_from_host, seat_archive, seat_close, seat_freeze, seat_helpers, seat_rebind, seat_rest, seat_rerender, seat_state, seat_stop, seat_supervise, seat_thaw, skills_verb
};
#[cfg(test)]
use observations::fact_pane;
pub use observations::{BeaconFacts, BeaconFactsPass, VerdictPass, apply_interrupted_tail};
pub use start::claude_harness;
use observations::{SeatView, holder_liveness_facts_with_proc, launch_tree_root, named_seat_facts, views};
pub use settings::{fabd_follows, live_estate_root, live_release_commit};
pub use pane_typing::{
    AnswerKey, FENCE_DIR, FENCE_SPENT, FenceWindow, FenceWrite, Fenced, PaneBinding, PaneSight, HOLDS_TEXT, TYPE_BUDGET_S, caller_seat, controls, holds_text_fallback, process_of, may_answer, seat_pastes, seat_prompt_answer, seat_type_as, seat_type_first, seat_type_past_rest, seat_type_on, type_as, type_line_for
};
pub use pane_typing::FENCE_PRESENT;
use pane_typing::{DrainHolds, DrainRest, DutyHolds, seat_gate, seat_type, seat_type_line, type_line};
pub(crate) use presence::face_rules;
use presence::{agentmint_on_add, agentmint_plan_on_add, face, seat_agent_mint, seat_mood};
use rehome::{seat_rehome, seat_rename};
use relaunch::{
    RELAUNCH_USAGE, RelaunchAnswer, answer_by_deadline, arm_prompt_answer, arm_typed_turn, between_turns, build_relaunch_start, first_turn_plan, queue_relaunch, seat_relaunch
};
use roster::{
    ROSTER_QUIET_DEFAULT_S, catalog, live_sets, seat_list, seat_names, seat_sessions, seat_status, seat_where, seats_list_op, shape_of
};
pub use settings::{account_question_off, role_trait_rows, converge_harness_keys, harness_drift, converge_hook_homes, converge_seat_config, pane_census, take_orca_hooks};
pub(crate) use observations::{FactPass, is_remote_node, proven_ended};
pub use expertwake::{open_for_alarm, sleep_ended_experts, OPEN_UNTIL};
pub(crate) use settings::{DutyHostSettings, FileSettings, TimedHostSettings, expert_knobs, fleet_setting, own_setting, read_settings_cached, read_settings_map, shipped_defaults, start_settings_map};
pub(crate) use settings::hook_settings;
use settings::{
    fab_setting, pane_host_setting, positive_int_val, read_setting, read_settings_file, seat_env_words, setting_words, setting_words_of
};
pub(crate) use settings::skills_hub_dir;
pub use start::{
    ALREADY_LIVE, FIRST_TURN_LINES, RESTART_FIRST_TURN_DEFAULT, SPAWN_FIRST_TURN_DEFAULT, HelperTarget, SeatEffort, owed_session_title, resolve_seat_effort, start_writes,
    launch_headless_helper, READING_ROW, HeadlessHelper, HeadlessSnapshot, headless_helper_alive, headless_helper_owners, headless_helpers, headless_helpers_of,
    ROW_INELIGIBLE_NOT_STARTING, SEAT_HELD_NOT_STARTING, helper_agent_id, helper_claim_args, helper_lane, helper_row, helper_worked, helper_brought, project_repo_from_global, room_changed_at, room_changed_at_kept
};
pub(crate) use start::{GuideRender, project_mcp, render_guide_with};
pub use start::{project_key_from_global, TRUST_STOP};
pub use chart::plain as right_in_plain_words;
use start::{
    DutyRecipeSettings, HomePrep, StartAsker, StartMode, StartReq, account_at_start, build_start, catalog_record, confirm_and_record, fab_home, homeless_claude, into_its_pane, isolated_seat_refusal, paid_start_refusal, pane_quota_line, placed, prepare_home, published_session, registry_json, seat_recipe, seat_start_verb, standing_card, start_role
};
/// The end `fleet stop` gives one agent: `fleet seat stop`'s own, with no row for whoever opened it, as a start is owed.
pub(crate) fn end_for_stop(duty: &SeatsDuty, seat: &str, record: &serde_json::Map<String, serde_json::Value>) -> Result<Option<Vec<String>>, String> {
    end_seat_pane(duty, seat, record, "stop", &|| Ok(()), true)
}

pub use teams::{leads, project_lead, team_of_record, wish_of_seat, LeadLookup};
pub(crate) use teams::{role_told, wish_of_record};
pub(crate) use teams::authored_teams;
use teams::{team_read, Beyond};
use identity_admin::require_act;
pub(crate) use wall::wall_rest;
#[cfg(test)]
use wall::forget_gone_seats;
use windows::seat_window;
pub use windows::window_said;

/// The `cli.run` verbs this duty answers: the exact ledger verb strings (words after `fleet`) whose rows name duty 2
/// (`ledger/rows.jsonl`, `current_duty: "02-seats-sessions"`). The words router gives a call to the plugged duty whose
/// claimed verb its words begin with, longest first.
const SURFACE_PROC_CACHE_CAP: usize = 512;
const SURFACE_CFG_CACHE_CAP: usize = 256;

type SurfaceProcKey = (PathBuf, i64, u64, Vec<String>);

struct CachedProcSurface {
    key: SurfaceProcKey,
    env_shas: Vec<String>,
    cmd_shas: Vec<String>,
}

static SURFACE_PROC_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedProcSurface>>> =
    std::sync::OnceLock::new();

fn surface_proc_cache() -> &'static std::sync::Mutex<Vec<CachedProcSurface>> {
    SURFACE_PROC_CACHE.get_or_init(|| {
        std::sync::Mutex::new(Vec::new())
    })
}

fn cached_proc_release_shas(
    proc_root: &Path,
    pid: i64,
    starttime: u64,
    prefixes: &[String],
    max_bytes: u64,
) -> (Vec<String>, Vec<String>) {
    let key: SurfaceProcKey = (proc_root.to_path_buf(), pid, starttime, prefixes.to_vec());
    if let Ok(held) = surface_proc_cache().lock() {
        if let Some(hit) = held.iter().find(|e| e.key == key) {
            return (hit.env_shas.clone(), hit.cmd_shas.clone());
        }
    }
    let dir = proc_root.join(pid.to_string());
    let env_read = fleetd_infra::fs::read_head(&dir.join("environ"), max_bytes).ok();
    let cmd_read = fleetd_infra::fs::read_head(&dir.join("cmdline"), max_bytes).ok();
    let env_shas: Vec<String> = env_read
        .as_deref()
        .map(|b| crate::record::releases_named(b, prefixes).into_iter().collect())
        .unwrap_or_default();
    let cmd_shas: Vec<String> = cmd_read
        .as_deref()
        .map(|b| crate::record::releases_named(b, prefixes).into_iter().collect())
        .unwrap_or_default();
    if env_read.is_some() || cmd_read.is_some() {
        if let Ok(mut held) = surface_proc_cache().lock() {
            let surface = CachedProcSurface { key, env_shas: env_shas.clone(), cmd_shas: cmd_shas.clone() };
            fleetd_infra::filecache::hold_newest(&mut held, SURFACE_PROC_CACHE_CAP, surface, |a, b| (&a.key.0, &a.key.1, &a.key.3) == (&b.key.0, &b.key.1, &b.key.3));
        }
    }
    (env_shas, cmd_shas)
}

type SurfaceCfgKey = (PathBuf, Vec<String>);

struct CachedCfgSurface {
    key: SurfaceCfgKey,
    stamp: FileStamp,
    shas: Vec<String>,
}

static SURFACE_CFG_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedCfgSurface>>> =
    std::sync::OnceLock::new();

fn surface_cfg_cache() -> &'static std::sync::Mutex<Vec<CachedCfgSurface>> {
    SURFACE_CFG_CACHE.get_or_init(|| {
        std::sync::Mutex::new(Vec::new())
    })
}

fn cached_cfg_release_shas(path: &Path, prefixes: &[String], max_bytes: u64) -> Vec<String> {
    let key: SurfaceCfgKey = (path.to_path_buf(), prefixes.to_vec());
    let pre_stamp = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Some(FileStamp::from_meta(&m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut held) = surface_cfg_cache().lock() {
                held.retain(|e| e.key.0 != path);
            }
            return Vec::new();
        }
        _ => None,
    };
    if let Some(stamp) = pre_stamp {
        if let Ok(held) = surface_cfg_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.key == key && e.stamp == stamp) {
                return hit.shas.clone();
            }
        }
    }
    let Ok(bytes) = fleetd_infra::fs::read_head(path, max_bytes) else {
        if let Ok(mut held) = surface_cfg_cache().lock() {
            held.retain(|e| e.key.0 != path);
        }
        return Vec::new();
    };
    let shas: Vec<String> = crate::record::releases_named(&bytes, prefixes)
        .into_iter()
        .collect();
    if let Some(stamp) = pre_stamp {
        let still_same = std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_file() && FileStamp::from_meta(&m) == stamp);
        if still_same {
            if let Ok(mut held) = surface_cfg_cache().lock() {
                fleetd_infra::filecache::hold_newest(&mut held, SURFACE_CFG_CACHE_CAP, CachedCfgSurface {
                    key,
                    stamp,
                    shas: shas.clone(),
                }, |a, b| a.key == b.key);
            }
        }
    }
    shas
}

pub const LIST_OP: &str = "seats.list";

pub const VERBS: &[&str] = &[
    "identity free-slots",
    "seat", "seat add", "seat catalog", "seat check", "seat face", "seat list", "seat where", "seat who", "seat state", "seat names",
    "seat recipe", "seat launch", "seat spawn", "seat resume", "seat rest",
    "seat rebind", "seat supervise", "seat window", "handoff", "handoff recover", "sessions", "sessions resume",
    "seat relaunch", "seat model", "seat set", "seat stop", "handoff write",
    "expert", "session experts",
    "session", "session ls",
    "team", "team set",
    "skills",
    // `fleet watch`: a row of duty 2's map (ledger/duty2.jsonl); the verb answers an exec of `fleetd watch` in the
    // caller's terminal.
    "watch",
];
const HELP: [&str; 2] = ["--help", "-h"];

const HANDOFF_USAGE: &str = "usage: fleet handoff check [--hook-json] [--session S]\n       fleet handoff write [--project P] [--session S]   (stdin: DONE/REMAINING/NEXT prose)\n       fleet handoff recover <sid> [--seam N]   (default: the newest non-empty pre-compaction span; N is cv's 1-based seam)";
const CATALOG_USAGE: &str = "usage: fleet seat catalog [--json]";
const NAMES_USAGE: &str = "usage: fleet seat names [--check] [--json]";
pub type CensusFn = std::sync::Arc<dyn Fn(&Path) -> crate::census::Census + Send + Sync>;
/// One pane list: its rows, and each live pane's lasting key by handle.
pub(crate) type KeyedPanes = (Vec<crate::wake::rebind::PaneInfo>, BTreeMap<String, String>);
pub type PanesFn = std::sync::Arc<dyn Fn() -> Result<Vec<crate::wake::rebind::PaneInfo>, String> + Send + Sync>;
pub type DefaultGrantsFn = std::sync::Arc<dyn Fn() -> identity::DefaultsRead + Send + Sync>;
pub type CapacityFoldFn = std::sync::Arc<dyn Fn() -> (Vec<String>, Option<String>) + Send + Sync>;

/// The route ops duty 2 answers: [`LIST_OP`] (`seats.list`, the roster read op), the identity ops on the store
/// (`seatauth.py` `build` and `Gate.handlers` `identity.stats`) and `team.read`'s staging-gate refusals.
/// `session.open` is retired and answers `not_implemented` (crate::identity::STORE_GATED).
pub const OPS: &[&str] = &[LIST_OP, "identity.add", "identity.grant", "identity.reconcile", "identity.revoke", "identity.stats", "team.read", restorelaunch::OP, scope::ISSUE, scope::RETIRE, crate::optional_programs::PROGRAMS_LIST_OP];

type BoundRecord = (String, Map<String, Value>);

type SharedRecords = BTreeMap<String, Arc<Map<String, Value>>>;

/// One stack look, including registered names whose records failed to read. No lifetime beyond this pass.
pub struct StackSeats {
    pub rows: BTreeMap<String, Vec<Value>>,
    pub records: SharedRecords,
    pub registered: BTreeSet<String>,
    pub census: crate::census::Census,
}

/// One seat as [`SeatsDuty::seat_reads`] reads it: its record, verdict and facts, or why they did not read.
pub struct SeatReading {
    pub seat: String,
    pub read: Result<(Map<String, Value>, crate::state::Verdict, crate::state::Facts), String>,
}
pub type ProxyEnsureFn = std::sync::Arc<dyn Fn(&Map<String, Value>) -> Result<PathBuf, String> + Send + Sync>;
/// [`crate::home::ProxyPlanner`], held.
pub type ProxyPlanFn = std::sync::Arc<dyn Fn(&Map<String, Value>, &dyn Fn(String) -> String) -> Result<Vec<String>, String> + Send + Sync>;
/// Whether the secret of this name reads now, or why not; never its value.
pub type SecretReadsFn = std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
pub type QuotaRunFn = std::sync::Arc<dyn Fn(&[String]) -> Result<(), String> + Send + Sync>;
pub type GrantsCardFn = std::sync::Arc<dyn Fn(&Path, &BTreeMap<String, Value>, &str) -> String + Send + Sync>;
/// In-place refresh of a seat's published compaction carry files after `fleet seat settled add|set|drop`
/// (`fleetd_hooks::powercompact::refresh_head_for_seat`), bound by the front (`with_settled_refresh`).
pub type SettledRefreshFn = std::sync::Arc<dyn Fn(&Path, &BTreeMap<String, Value>, &str, Option<&str>) + Send + Sync>;
pub type LearnFn = std::sync::Arc<dyn Fn(Option<&std::collections::BTreeSet<String>>, &[String]) -> CliAnswer + Send + Sync>;

/// The helpers of a seat that ended on a usage limit now over, as one sentence, and the act that records them told once the
/// line carrying it reached the seat.
pub struct HelpersOwed {
    pub words: String,
    pub told: Box<dyn FnOnce() + Send>,
}
/// `(seat, its record)` -> [`HelpersOwed`], None when there are none. The front binds it (`bind_helpers`): the reader is the
/// account switch's (fleetd-planner autoswitch/helpers.rs), which sits above this crate.
pub type HelpersFn = std::sync::Arc<dyn Fn(&str, &Map<String, Value>) -> Option<HelpersOwed> + Send + Sync>;

pub use silentdrop::{seat_silent_drop_on, DropPoster};
pub type SeatCheckFn = std::sync::Arc<dyn Fn(&str) -> Value + Send + Sync>;
/// The late-bound cell a `seat check` reader arrives in: the front binds it after the console is built, and every
/// sibling shares the one binding.
type SeatCheckCell = std::sync::Arc<std::sync::OnceLock<SeatCheckFn>>;

type SeedReadsCell = std::sync::Arc<std::sync::OnceLock<(crate::experts::SeedRowReader, crate::experts::SeedTaskReader)>>;

type ExpertChatCell = std::sync::Arc<std::sync::OnceLock<(crate::experts::ExpertAskPoster, crate::experts::ExpertReplyReader)>>;

/// The seat's open task rows: `seat -> its open rows`, native and routed alike, or why they did not read.
pub type OpenRowsFn = std::sync::Arc<dyn Fn(&str) -> Result<Vec<serde_json::Value>, String> + Send + Sync>;
/// A message that waits for a seat's answer: when it was written, and whether the seat had read it. `room`: None for its DM.
pub struct WaitingAsk {
    pub id: String,
    pub room: Option<String>,
    pub from: String,
    pub at: i64,
    pub seen: bool,
}
/// The messages that wait for a seat's answer, from duty 9's record, which sits above this crate: a restart's first turn
/// names them in `{waiting}`.
pub type WaitingAsksFn = std::sync::Arc<dyn Fn(&str) -> Result<Vec<WaitingAsk>, String> + Send + Sync>;
/// What came of a line of Fleet's own that the inbox wait of a seat was asked to bring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handed {
    /// The wait showed it, or wrote it into the inbox of a turn that runs.
    Shown,
    /// No such wait lives, or it did not bring it: the line is typed.
    NoWait,
    /// The wait lives and another line is on its way through it: this one goes later.
    Behind(String),
}
/// Gives `(seat, line)` to the wait Fleet's own hook holds for the seat, in duty 9, which sits above this crate.
pub type WaitDoor = std::sync::Arc<dyn Fn(&str, &str) -> Handed + Send + Sync>;
/// The cards the console's On You page shows as needing the owner now, or why they did not read. The front binds the page's own reader ([`waitingnote`] counts them).
pub type WaitingRead = std::sync::Arc<dyn Fn() -> Result<Vec<WaitingCard>, String> + Send + Sync>;
/// One waiting card: (the page's project of it, the seat that asked).
pub type WaitingCard = (Option<String>, Option<String>);

/// The late-bound cell the open-rows reader arrives in: the front binds it once and every sibling shares it.
type OpenRowsCell = std::sync::Arc<std::sync::OnceLock<OpenRowsFn>>;

pub struct CompactEnd {
    /// The summarizer steering hint a power-compact PreCompact staged; None for every other capture.
    pub hint: Option<String>,
    /// The seat is power-compact opted in for this call (the capture carries obligations, workers and the manifest).
    pub power: bool,
    /// The resume record landed — the generation-bound manifest with it for a power seat. A failed write reports
    /// false so the body falls back to the nag contract as an uncaptured compaction.
    pub recorded: bool,
}

/// `handoff check --hook-json`'s compact-end capture+settle: `(global dir, settings, caller env, hook payload, seat, post_compact) -> what settled`.
pub type HookCompactFn = std::sync::Arc<dyn Fn(&Path, &BTreeMap<String, Value>, &BTreeMap<String, String>, &Map<String, Value>, Option<&str>, bool) -> Option<CompactEnd> + Send + Sync>;

/// The cell the compact-end capture arrives in, bound through [`SeatsDuty::bind_hook_compact`]. Every sibling
/// shares the one binding.
type HookCompactCell = std::sync::Arc<std::sync::OnceLock<HookCompactFn>>;

pub type ToggleFn = std::sync::Arc<dyn Fn(Option<&std::collections::BTreeSet<String>>, &str, &[String]) -> CliAnswer + Send + Sync>;

/// `seat lead-handoff`'s body over the fleet and fab settings products, bound by the front (fleetd-store sits above
/// this crate): `(caller's effective capabilities, caller, words after lead-handoff, target-seat roster check)`.
/// Duty 2 admits `seats.manage` first and validates the target seat against duty 2's register and the live roster;
/// the body still admits each moved key's catalog `authority.write` against the capabilities, as `fleet settings set` does.
pub type LeadHandoffFn = std::sync::Arc<
    dyn Fn(&std::collections::BTreeSet<String>, &str, &[String], &dyn Fn(&str) -> Result<(), String>) -> CliAnswer
        + Send
        + Sync,
>;

/// `seat window`'s one write, through the fleet settings writer, bound by the front (fleetd-store sits above this crate):
/// `(caller, words key, reason, edit)`. The writer calls the edit on the words as they stand, again when another write came first.
pub type SeatWordFn = std::sync::Arc<dyn Fn(&str, &str, &str, &WordsEdit<'_>) -> Result<(), String> + Send + Sync>;
/// The words a key is to hold, from the words it holds.
pub type WordsEdit<'a> = dyn Fn(&[String]) -> Vec<String> + 'a;

type PaneOf = Option<crate::census::PaneResolver>;

pub(super) const VERDICT_CACHE_CAP: usize = 512;

#[derive(Default)]
pub(super) struct VerdictCache {
    pub(super) entries: std::collections::HashMap<String, (std::time::Instant, Result<String, String>)>,
}

/// Optional per-duty timing overrides for tests needing short waits without sleeping.
#[derive(Clone, Copy, Debug, Default)]
pub struct DutyTimings {
    pub start_confirm_s: Option<f64>,
    pub pane_busy_s: Option<f64>,
    pub relaunch_draft_wait_s: Option<f64>,
    pub relaunch_now_exit_s: Option<f64>,
    pub relaunch_now_look_s: Option<f64>,
    pub wall_continue_retry_s: Option<i64>,
    pub blocking_prompt_watch_s: Option<f64>,
    pub desk_wait_tell_s: Option<i64>,
    pub relaunch_drain_s: Option<f64>,
    pub version_restart_days: Option<f64>,
    pub wall_cover_after_s: Option<f64>,
    pub guest_retry_s: Option<f64>,
    pub pane_tail_ttl_s: Option<f64>,
    pub pane_list_max_age_s: Option<f64>,
    pub rest_quiet_s: Option<f64>,
    pub submit_settle_s: Option<f64>,
    pub census_ttl_s: Option<f64>,
}

pub struct SeatsDuty {
    // Installed once both duties exist. Background starts share this binding with the front.
    start_join: Arc<std::sync::OnceLock<StartJoin>>,
    /// Per-duty timing overrides (all `None` in production -> shipped defaults).
    pub timings: DutyTimings,
    global_dir: PathBuf,
    state_root: PathBuf,
    chat_dir: Option<PathBuf>,
    /// `seat rename`'s cross-duty seams (chat, pane, naming canon), bound by the FRONT after both duties exist.
    seams: crate::rename::RenameSeams,
    proc_root: PathBuf,
    census_fn: Option<CensusFn>,
    /// The process table's reader where a test fakes another box's (a Mac, which has no /proc); else the census's own.
    pub(crate) proc_fs: Option<Arc<dyn crate::census::ProcFs + Send + Sync>>,
    panes_fn: Option<PanesFn>,
    proxy_aside: std::sync::Mutex<crate::home::ProxyFollowLatch>,
    proxy_ensure: Option<ProxyEnsureFn>,
    proxy_plan: Option<ProxyPlanFn>,
    /// Whether a stored secret reads, by its name (the vault's reader sits above this crate, so the front binds it). Unbound, a
    /// project on an API key of its own starts nothing.
    secret_reads: Option<SecretReadsFn>,
    /// Every seat's dots as the Agents page draws them ([`crate::seatdots`]); the evaluator sits above this crate (fleetd-console
    /// seat_card), so the front binds it. Unbound, the dots pass looks at nothing.
    dots: Option<crate::seatdots::DotsFn>,
    console_dots: Arc<std::sync::OnceLock<crate::seatdots::DotsFn>>,
    keeper: Arc<std::sync::OnceLock<crate::seatdots::KeeperFn>>,
    ask_close: Arc<std::sync::OnceLock<crate::seatdots::CloseAsks>>,
    grants_card: Option<GrantsCardFn>,
    pub(super) settled_refresh: Option<SettledRefreshFn>,
    proxy_units: Option<std::sync::Arc<dyn crate::proxy::Units + Send + Sync>>,
    /// The PATH a spawn looks its agent program up on, bound by the front to its own. Unbound, no program is looked up (a
    /// test estate, whose machine may hold none of them).
    program_path: Option<std::ffi::OsString>,
    walls: std::sync::Mutex<crate::health::WallWatcher>,
    pane_door: std::sync::OnceLock<(crate::walldoor::Door, PathBuf)>,
    /// The helpers a limit ended, named in the one line that continues their parent; unbound, no line names any.
    helpers_owed: std::sync::Arc<std::sync::OnceLock<HelpersFn>>,
    /// Stat-keyed, register-pruned cache of settled `<records>/<seat>.json` documents for `wall_turns`, avoiding
    /// re-reading and re-parsing every seat record from disk on each 5s tick.
    seat_records: std::sync::Mutex<wall::SeatRecordCache>,
    /// When a guest seat's machine last said no ([`guestdoor`]).
    guest_refusals: guestdoor::Refusals,
    /// Bounded `(pid, starttime, comm) -> Option<FLEET_CHAT_NAME>` cache for [`crate::census::named_processes_cached`],
    /// avoiding re-reading `/proc/<pid>/environ` (~5.8 MB) for every owned process on each `programs()` pass.
    named_env: std::sync::Mutex<crate::census::NamedEnvCache>,
    pane_of: std::sync::OnceLock<PaneOf>,
    /// Short-TTL bounded cache of read-only `/proc` process census walks shared across standing passes.
    census_cache: Arc<std::sync::Mutex<crate::census_cache::CensusCache>>,
    /// A start went in: the seat waker writes the live set at its next look, not at its cadence.
    pub(crate) live_set_due: Arc<std::sync::atomic::AtomicBool>,
    /// Short-TTL bounded cache of read-only per-seat verdicts (`SeatsDuty::verdicts`), sharing `CENSUS_CACHE_TTL` (30 s)
    /// and cleared alongside `census_cache` so standing readers (`native-capacity-writer`, `rulehost-world`,
    /// `capacity-board`) reuse verdicts across the same census window instead of re-reading rest/hook/pane files.
    verdict_cache: Arc<std::sync::Mutex<VerdictCache>>,
    /// Each pane's tail as last read, and the host's pane list that says which panes wrote since (crate::panetail): the
    /// seat-health Tick and the wall turns share it, so a pane that did not write costs no host call.
    pane_tails: std::sync::Mutex<crate::panetail::PaneTails>,
    default_grants: Option<DefaultGrantsFn>,
    // Only the front binds the public half of its own administrator identity.
    scope_admin: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// The pane host a verb acts through when a test binds its double (`relaunch_tests` below); unbound, a verb builds the
    /// host its record or `seats.pane_host` names ([`resolve_host`]).
    host_fn: Option<HostFn>,
    /// The fleet settings fold (duty 11: shipped catalog, culture, host override) the seat facts read by key, bound by the
    /// front. Unbound, a fact reads `<global>/settings.json` alone and a key it does not carry is unread (`Unknown`, named).
    fact_settings: Option<std::sync::Arc<dyn crate::host::Settings + Send + Sync>>,
    /// What runs a fold job (crate::foldjob::Runner). Unbound, the front's own: `fleetd fold-child` under its memory bound.
    fold_runner: Option<crate::foldjob::Runner>,
    capacity_fold: Option<CapacityFoldFn>,
    live_subagents: Option<crate::atrest::LiveSubagents>,
    devin_subagents: Option<crate::atrest::DevinSubagents>,
    /// The unified helper-counting census (`fleetd_planner::census::helper_census`) bound by the front: `helperdoor`,
    /// `relaunch.rs`, `seatmem` and `precompute` all ask this reader instead of re-walking transcripts or `/proc`.
    helper_census: Option<crate::atrest::HelperCensus>,
    /// `fleet seat helpers`' one read of a seat's RUNNING helpers (`fleetd_planner::census::helpers_of`), bound by the
    /// front. Unbound, the verb refuses naming the missing reader, never an empty list.
    helper_lines: Option<crate::atrest::HelperLines>,
    /// The alive and settle censuses `running_background` asks (crate::foldswitch::Censuses), bound by the front from duty
    /// 10's census. Unbound, a folded seat's relaunch and fold switch read its running work UNKNOWN.
    background_census: Option<crate::foldswitch::Censuses>,
    /// `fleet seat learn` (duty 14's owner-actuator store), bound by the front; unbound, the word refuses.
    learn: Option<LearnFn>,
    /// `fleet seat toggle` (the fleet settings product), bound by the front; unbound, the word refuses.
    toggle: Option<ToggleFn>,
    /// `fleet seat lead-handoff` (fleet + fab settings products), bound by the front; unbound, the word refuses.
    lead_handoff: Option<LeadHandoffFn>,
    /// `fleet seat window`'s settings write, bound by the front; unbound, a set or reset refuses.
    seat_word: Option<SeatWordFn>,
    /// `fleet seat silent-drop`'s chat alert poster, bound by the front; unbound, a post fails and stays owed.
    drop_poster: Option<DropPoster>,
    /// `fleet expert build`'s two seed readers, bound by the front (fleetd-chat and fleetd-tasks both sit above this
    /// crate, so each reader is injected and named nowhere here). Unbound, the flag refuses by name with nothing
    /// written rather than seeding nothing. Both live in one cell because both are bound at the same point: the
    /// composition's builder chain, after every seam the builder chain cannot reach on its own.
    seeds: SeedReadsCell,
    expert_chat: ExpertChatCell,
    /// The seat's open task rows for a first turn's carry ([`OpenRowsFn`]), bound by the front; unbound, `{held}` stays
    /// `?` and no rows are named.
    open_rows: OpenRowsCell,
    waiting_asks: std::sync::Arc<std::sync::OnceLock<WaitingAsksFn>>,
    /// The road of Fleet's own lines to a seat that has an inbox ([`WaitDoor`]); unbound, each is typed.
    wait_door: std::sync::Arc<std::sync::OnceLock<WaitDoor>>,
    /// The On You page's waiting cards ([`WaitingRead`]), bound by the front; unbound, no note is written.
    waiting: std::sync::Arc<std::sync::OnceLock<WaitingRead>>,
    /// A test's `systemctl` recorder for the pane CPU quota (production runs [`crate::panequota::systemctl`]).
    panequota_run: Option<QuotaRunFn>,
    /// `fleet seat check`'s console roster reader, bound by the front once the console exists; unbound, the word refuses.
    seat_check: SeatCheckCell,
    /// `fleet seat land-rate`'s reader, the console's seat land share (fleetd-console land_share::seat_doc), bound by the
    /// front beside `seat_check`; unbound, the word says so at exit 0.
    land_share: SeatCheckCell,
    hook_compact: HookCompactCell,
    review_view: std::sync::OnceLock<roster::ReviewView>,
    /// The one per-pane queue of bounded first-turn and nag watches (crate::panewake_watches): the seat waker's boot pass
    /// and a start's typed first turn share it, so at most one observer types into a seat's pane at a time.
    watches: Arc<crate::panewake_watches::WatchQueue>,
    /// The seats whose relaunch is underway, each with who asked and when ([`SeatsDuty::hold_relaunch`]); shared with every
    /// sibling, so a relaunch running on past its request still holds its seat.
    relaunching: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    /// A mass crash seat-health raised and the seat waker has not yet taken (crate::healthtick::CrashWatch ->
    /// crate::waketick): each rise's onset and seats. Shared with every sibling. A slot, not an event input, so the waker
    /// adds no reader at rest (fleetd-front bones_blackbox's at-rest budget) and hears it at its next look.
    mass_crash: MassCrashes,
    /// What seat-health holds of each seat, once it is mounted. Shared with every sibling.
    health: Arc<std::sync::OnceLock<crate::healthtick::Held>>,
    /// One keyed machine row into a seat's own inbox (the chat door the wall door pages through), bound by the front.
    /// Unbound, a verb that owes a seat a row says the seat was not told.
    pub(crate) seat_tell: Option<fleetd_bones::bnw::Tell>,
    pub(crate) room_post: Option<crate::duty::RoomNotice>,
    lane_rows: Option<crate::duty::LaneRows>,
    /// Host-side T3 waiters, one per seat. `fleet seat supervise --apply` arms them: T3 ends the in-pane waiter with
    /// the agent, so the waiter lives on this duty.
    t3_waiters: std::sync::Mutex<BTreeMap<String, crate::host::t3_waiter::HostWaiterHandle>>,
    /// Test override for the cgroup freeze/thaw kernel settle wait (`None` uses [`crate::freezer::FREEZE_VERIFY_S`]).
    pub freeze_verify_s: Option<f64>,
}

/// A keyed machine row into a room the fleet chat door carries: (room, text, key).
pub type RoomNotice = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;
/// One seat's lanes, `(rows, why)`: the wall door's reroute read, bound by the front from duty 10's lane census.
pub type LaneRows = Arc<dyn Fn(&str) -> (Vec<serde_json::Value>, Option<String>) + Send + Sync>;
/// Each mass crash seat-health raised and the seat waker has not taken: its onset and seats.
type MassCrashes = Arc<std::sync::Mutex<Vec<(f64, Vec<String>)>>>;

/// The front proves the launch key under the configured directory before joining chat.
pub type StartJoin = Arc<dyn Fn(&str, &crate::recipe::Start, &Path) -> Result<(), String> + Send + Sync>;

/// Builds the pane host a seat's record names (its `pane_host`, or `None` for the detected one).
type HostFn = std::sync::Arc<dyn Fn(Option<&str>) -> Result<Box<dyn crate::host::PaneHost>, String> + Send + Sync>;

impl SeatsDuty {
    pub fn new(global_dir: &Path, state_root: &Path, chat_dir: Option<PathBuf>) -> SeatsDuty {
        SeatsDuty {
            timings: DutyTimings::default(),
            global_dir: global_dir.to_path_buf(),
            state_root: state_root.to_path_buf(),
            chat_dir,
            seams: crate::rename::RenameSeams::default(),
            proc_root: PathBuf::from("/proc"),
            census_fn: None,
            proc_fs: None,
            panes_fn: None,
            proxy_aside: std::sync::Mutex::new(crate::home::ProxyFollowLatch::default()),
            proxy_ensure: None,
            proxy_plan: None,
            secret_reads: None,
            dots: None,
            start_join: Default::default(),
            console_dots: Arc::new(std::sync::OnceLock::new()),
            keeper: Arc::default(),
            ask_close: Arc::default(),
            grants_card: None,
            settled_refresh: None,
            proxy_units: None,
            program_path: None,
            walls: std::sync::Mutex::default(),
            pane_door: std::sync::OnceLock::default(),
            helpers_owed: Arc::default(),
            seat_records: std::sync::Mutex::default(),
            guest_refusals: guestdoor::Refusals::default(),
            named_env: std::sync::Mutex::default(),
            pane_of: std::sync::OnceLock::default(),
            census_cache: Arc::default(),
            live_set_due: Arc::default(),
            verdict_cache: Arc::default(),
            pane_tails: std::sync::Mutex::default(),
            default_grants: None,
            scope_admin: None,
            host_fn: None,
            fact_settings: None,
            fold_runner: None,
            capacity_fold: None,
            live_subagents: None,
            devin_subagents: None,
            helper_census: None,
            helper_lines: None,
            learn: None,
            toggle: None,
            lead_handoff: None,
            seat_word: None,
            drop_poster: None,
            seeds: std::sync::Arc::new(std::sync::OnceLock::new()),
            expert_chat: std::sync::Arc::new(std::sync::OnceLock::new()),
            open_rows: std::sync::Arc::new(std::sync::OnceLock::new()),
            waiting_asks: Arc::default(),
            wait_door: Arc::default(),
            waiting: std::sync::Arc::new(std::sync::OnceLock::new()),
            panequota_run: None,
            background_census: None,
            watches: crate::panewake_watches::WatchQueue::new(),
            relaunching: Arc::default(),
            mass_crash: Arc::default(),
            health: Arc::default(),
            seat_check: Arc::new(std::sync::OnceLock::new()),
            land_share: Arc::new(std::sync::OnceLock::new()),
            hook_compact: Arc::new(std::sync::OnceLock::new()),
            review_view: std::sync::OnceLock::default(),
            seat_tell: None,
            room_post: None,
            lane_rows: None,
            t3_waiters: std::sync::Mutex::default(),
            freeze_verify_s: None,
        }
    }
    /// Bind what runs a fold job (a test's in-process runner); unbound, [`crate::foldjob::child_runner`].
    pub fn with_fold_runner(mut self, runner: crate::foldjob::Runner) -> Self { self.fold_runner = Some(runner); self }
    /// Bind the planner's live-subagent census for the Rest door.
    pub fn with_live_subagents(mut self, live: crate::atrest::LiveSubagents) -> Self { self.live_subagents = Some(live); self }
    /// Bind the planner's count of a Devin session's running subagents, asked before a door ends a Devin process.
    pub fn with_devin_subagents(mut self, live: crate::atrest::DevinSubagents) -> Self { self.devin_subagents = Some(live); self }
    /// Bind the unified helper-counting census (`fleetd_planner::census::helper_census`) for `helperdoor`, `relaunch.rs`, `seatmem`, and `precompute`.
    pub fn with_helper_census(mut self, census: crate::atrest::HelperCensus) -> Self { self.helper_census = Some(census); self }
    /// Bind `fleet seat helpers`' one read of a seat's RUNNING helpers.
    pub fn with_helper_lines(mut self, lines: crate::atrest::HelperLines) -> Self { self.helper_lines = Some(lines); self }
    /// The bound running-helper reader, None when unbound.
    pub fn helper_lines(&self) -> Option<&crate::atrest::HelperLines> { self.helper_lines.as_ref() }
    /// The bound unified helper-counting census, None when unbound.
    pub fn helper_census(&self) -> Option<&crate::atrest::HelperCensus> { self.helper_census.as_ref() }
    /// Bind the alive and settle censuses `running_background` asks (the front binds duty 10's).
    pub fn with_background_census(mut self, censuses: crate::foldswitch::Censuses) -> Self { self.background_census = Some(censuses); self }
    /// The bound alive and settle censuses, None when unbound.
    pub fn background_census(&self) -> Option<&crate::foldswitch::Censuses> { self.background_census.as_ref() }
    pub(crate) fn sibling(&self) -> SeatsDuty {
        SeatsDuty {
            timings: self.timings,
            global_dir: self.global_dir.clone(),
            state_root: self.state_root.clone(),
            chat_dir: self.chat_dir.clone(),
            seams: self.seams.clone(),
            proc_root: self.proc_root.clone(),
            census_fn: self.census_fn.clone(),
            proc_fs: self.proc_fs.clone(),
            panes_fn: self.panes_fn.clone(),
            proxy_aside: std::sync::Mutex::default(),
            proxy_ensure: self.proxy_ensure.clone(),
            proxy_plan: self.proxy_plan.clone(),
            secret_reads: self.secret_reads.clone(),
            dots: self.dots.clone(),
            start_join: self.start_join.clone(),
            console_dots: Arc::clone(&self.console_dots),
            keeper: Arc::clone(&self.keeper),
            ask_close: Arc::clone(&self.ask_close),
            proxy_units: self.proxy_units.clone(),
            program_path: self.program_path.clone(),
            walls: std::sync::Mutex::default(),
            pane_door: std::sync::OnceLock::default(),
            helpers_owed: Arc::clone(&self.helpers_owed),
            seat_records: std::sync::Mutex::default(),
            guest_refusals: guestdoor::Refusals::default(),
            named_env: std::sync::Mutex::default(),
            pane_of: std::sync::OnceLock::default(),
            census_cache: Arc::clone(&self.census_cache),
            live_set_due: Arc::clone(&self.live_set_due),
            verdict_cache: Arc::clone(&self.verdict_cache),
            pane_tails: std::sync::Mutex::default(),
            default_grants: self.default_grants.clone(),
            scope_admin: self.scope_admin.clone(),
            host_fn: self.host_fn.clone(),
            fact_settings: self.fact_settings.clone(),
            fold_runner: self.fold_runner.clone(),
            capacity_fold: self.capacity_fold.clone(),
            live_subagents: self.live_subagents.clone(),
            devin_subagents: self.devin_subagents.clone(),
            helper_census: self.helper_census.clone(),
            helper_lines: self.helper_lines.clone(),
            grants_card: self.grants_card.clone(),
            settled_refresh: self.settled_refresh.clone(),
            learn: self.learn.clone(),
            toggle: self.toggle.clone(),
            lead_handoff: self.lead_handoff.clone(),
            seat_word: self.seat_word.clone(),
            drop_poster: self.drop_poster.clone(),
            seeds: Arc::clone(&self.seeds),
            expert_chat: Arc::clone(&self.expert_chat),
            open_rows: Arc::clone(&self.open_rows),
            waiting_asks: Arc::clone(&self.waiting_asks),
            wait_door: Arc::clone(&self.wait_door),
            waiting: Arc::clone(&self.waiting),
            background_census: self.background_census.clone(),
            watches: Arc::clone(&self.watches),
            seat_check: Arc::clone(&self.seat_check),
            land_share: Arc::clone(&self.land_share),
            hook_compact: Arc::clone(&self.hook_compact),
            review_view: self.review_view.clone(),
            relaunching: Arc::clone(&self.relaunching),
            mass_crash: Arc::clone(&self.mass_crash),
            health: Arc::clone(&self.health),
            seat_tell: self.seat_tell.clone(),
            room_post: self.room_post.clone(),
            lane_rows: self.lane_rows.clone(),
            panequota_run: self.panequota_run.clone(),
            t3_waiters: std::sync::Mutex::default(),
            freeze_verify_s: self.freeze_verify_s,
        }
    }
    pub(super) fn relaunch_bounds(&self, hs: &dyn crate::host::Settings) -> Result<crate::relaunchstop::Bounds, crate::host::HostError> {
        let mut bounds = crate::relaunchstop::Bounds::read(hs)?;
        if let Some(v) = self.timings.relaunch_draft_wait_s { bounds.draft_wait_s = v; }
        if let Some(v) = self.timings.relaunch_now_exit_s { bounds.exit_s = v; }
        if let Some(v) = self.timings.relaunch_now_look_s { bounds.look_s = v; }
        Ok(bounds)
    }

    /// The duty's one pane watch queue (the seat waker's boot pass shares it).
    pub(crate) fn watches(&self) -> Arc<crate::panewake_watches::WatchQueue> { Arc::clone(&self.watches) }
    /// Seat-health's mass crash, handed to the seat waker ([`Self::take_mass_crashes`]).
    pub(crate) fn raise_mass_crash(&self, since: f64, seats: Vec<String>) {
        self.mass_crash.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((since, seats));
    }
    /// Every mass crash raised since the last take, oldest first.
    pub(crate) fn take_mass_crashes(&self) -> Vec<(f64, Vec<String>)> {
        std::mem::take(&mut *self.mass_crash.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
    pub(crate) fn hold_health(&self, held: crate::healthtick::Held) {
        let _ = self.health.set(held);
    }
    /// THE ONE ANSWER to "does this seat still answer?": seat-health's, from its last look. Each reason it does not; empty
    /// when it does or is held on purpose; None when no look read it (or seat-health is not mounted here).
    pub fn why_no_answer(&self, seat: &str) -> Option<Vec<String>> {
        self.health.get()?.why_no_answer(seat)
    }
    /// The questions agents' CLIs wait on in their own panes, from seat-health's last look; Err when none is current.
    pub fn pane_questions(&self) -> Result<crate::healthtick::PaneQuestions, String> {
        self.health.get().ok_or("nothing looks at the agents' windows here")?.pane_questions()
    }
    pub fn api_fold(&self) -> Option<Arc<std::sync::Mutex<crate::health_read::ApiFold>>> {
        self.health.get()?.api_fold()
    }
    /// Bind the settings fold the seat facts read (the front binds duty 11's; see [`SeatsDuty::fact_settings`]).
    pub fn with_fact_settings(mut self, settings: std::sync::Arc<dyn crate::host::Settings + Send + Sync>) -> Self { self.fact_settings = Some(settings); self }

    pub fn fold_setting(&self, key: &str) -> Option<Value> {
        self.fact_settings.as_ref().and_then(|s| s.get(key).ok())
    }

    /// The same duty with the estate's fresh-enrolment policy bound. Unbound, an `identity.add` with no capability list
    /// refuses `INVALID_CONFIGURATION`, never enrols with a guessed default.
    pub fn with_default_grants(mut self, policy: DefaultGrantsFn) -> Self {
        self.default_grants = Some(policy);
        self
    }

    /// Bind the front's administrator public-key reader. An unbound duty refuses scope writes.
    pub fn with_scope_admin(mut self, read: Arc<dyn Fn() -> Option<String> + Send + Sync>) -> Self {
        self.scope_admin = Some(read);
        self
    }

    /// The same duty with `fleet who`'s capacity family fold bound (the settings catalog is duty 11's). Unbound, a family
    /// the box's raw settings.json does not map reads as its own word.
    pub fn with_capacity_fold(mut self, fold: CapacityFoldFn) -> Self {
        self.capacity_fold = Some(fold);
        self
    }

    pub fn with_rename_seams(mut self, seams: crate::rename::RenameSeams) -> Self { self.seams = seams; self }
    pub fn with_proxy_ensure(mut self, ensure: ProxyEnsureFn) -> Self { self.proxy_ensure = Some(ensure); self }
    pub fn with_secret_reads(mut self, reads: SecretReadsFn) -> Self { self.secret_reads = Some(reads); self }

    /// The name of the API key that `seat` may be handed for `project`: its own record names that project, it starts on that
    /// project's account folder, and Claude Code itself asks (`pid`, the asking process as the kernel names it). Never the key.
    pub fn account_key_name(&self, seat: &str, project: &str, pid: Option<i32>) -> Result<String, String> {
        let record = self.register().get_map(seat).map_err(|err| err.to_string())?.ok_or("only an agent of the project is handed its key")?;
        let own = crate::ownaccount::of(&self.global_dir, record.get("project").and_then(Value::as_str).unwrap_or_default())?;
        // By the name its own key command says; an earlier name of the project leads on to it.
        let own = own.filter(|own| own.project == project || crate::ownaccount::of(&self.global_dir, project).is_ok_and(|asked| asked.as_ref() == Some(own))).ok_or_else(|| format!("{seat} is no agent of {project}, or {project} has no key of its own"))?;
        if !record.get("config_home").and_then(Value::as_str).is_some_and(|h| crate::rehome::same_dir(Path::new(h), &own.home)) {
            return Err(format!("{seat} does not start on the account of {project}"));
        }
        let real = crate::census::RealProc { root: self.proc_root.clone() };
        let proc: &dyn crate::census::ProcFs = self.proc_fs.as_deref().map_or(&real, |p| p);
        if !pid.is_some_and(|pid| crate::ownaccount::asked_by_claude(proc, pid)) {
            return Err("only Claude Code itself is handed the key, for its own requests; it is never shown".into());
        }
        own.key.ok_or_else(|| format!("{project} is signed in, not on a key"))
    }

    pub fn with_proxy_plan(mut self, plan: ProxyPlanFn) -> Self { self.proxy_plan = Some(plan); self }
    pub(crate) fn proxy_plan_ref(&self) -> Option<crate::home::ProxyPlanner<'_>> { self.proxy_plan.as_deref() }
    pub fn with_dots(mut self, dots: crate::seatdots::DotsFn) -> Self { self.dots = Some(dots); self }
    /// Bind duty 9's beacon keeper for one seat ([`crate::seatdots::KeeperFn`]). First binding wins.
    pub fn bind_keeper(&self, keeper: crate::seatdots::KeeperFn) { let _ = self.keeper.set(keeper); }
    pub(crate) fn keeper(&self) -> Option<&crate::seatdots::KeeperFn> { self.keeper.get() }
    pub fn bind_ask_close(&self, close: crate::seatdots::CloseAsks) { let _ = self.ask_close.set(close); }
    pub(crate) fn ask_close(&self) -> Option<&crate::seatdots::CloseAsks> { self.ask_close.get() }
    /// Bind the front’s SessionStart writer after chat is mounted.
    pub fn bind_start_join(&self, join: StartJoin) { let _ = self.start_join.set(join); }

    /// Bind the console's whole-read dots reader on a duty already composed (beside [`Self::bind_seat_check`]). First binding wins.
    pub fn bind_dots(&self, dots: crate::seatdots::DotsFn) { let _ = self.console_dots.set(dots); }
    pub fn dots_reader(&self) -> Option<crate::seatdots::DotsFn> {
        self.console_dots.get().cloned().or_else(|| self.dots.clone())
    }
    /// A test's `systemctl` recorder for the pane CPU quota (production runs [`crate::panequota::systemctl`]).
    pub fn with_panequota_run(mut self, run: QuotaRunFn) -> Self { self.panequota_run = Some(run); self }

    /// The proxy renderer a tick wires (the same seam `fleet seat supervise --rerender` uses).
    pub(crate) fn proxy_ensure_ref(&self) -> Option<crate::home::ProxyRenderer<'_>> { self.proxy_ensure.as_deref() }

    /// The follow latch, for the tick's own pass over proxied seats (`proxy.rerender_follow`). A poisoned lock is an
    /// error rather than a silent fresh latch: a latch that lost its set-asides would re-say every skip.
    pub(crate) fn proxy_follow_latch(&self) -> Result<std::sync::MutexGuard<'_, crate::home::ProxyFollowLatch>, ()> {
        self.proxy_aside.lock().map_err(|_| ())
    }
    pub fn with_grants_card(mut self, card: GrantsCardFn) -> Self { self.grants_card = Some(card); self }
    /// Refresh a seat's compaction carry files on disk immediately when `fleet seat settled` writes (front binding).
    pub fn with_settled_refresh(mut self, f: SettledRefreshFn) -> Self { self.settled_refresh = Some(f); self }
    /// Bind the keyed row into a seat's own inbox ([`SeatsDuty::seat_tell`]).
    pub fn with_seat_tell(mut self, tell: fleetd_bones::bnw::Tell) -> Self { self.seat_tell = Some(tell); self }
    /// Bind the keyed row into a room ([`SeatsDuty::room_post`]).
    pub fn with_room_post(mut self, post: RoomNotice) -> Self { self.room_post = Some(post); self }
    /// Bind one seat's lanes ([`SeatsDuty::lane_rows_at`]), the front's composition of duty 10's lane census.
    pub fn with_lane_rows(mut self, rows: LaneRows) -> Self { self.lane_rows = Some(rows); self }
    /// A seat's own lanes, `(rows, why)`, for the wall door's reroute.
    pub fn lane_rows_at(&self, seat: &str) -> (Vec<serde_json::Value>, Option<String>) {
        match &self.lane_rows {
            Some(rows) => rows(seat),
            None => (Vec::new(), Some("no lane reader is bound here".to_owned())),
        }
    }
    /// `seat learn` bound to duty 14's owner-actuator store (the front's composition); unbound, it refuses.
    pub fn with_learn(mut self, learn: LearnFn) -> Self { self.learn = Some(learn); self }
    /// `seat toggle` bound to the fleet settings product (the front's composition); unbound, it refuses.
    pub fn with_toggle(mut self, toggle: ToggleFn) -> Self { self.toggle = Some(toggle); self }
    /// `seat lead-handoff` bound to the fleet and fab settings products (the front's composition); unbound, it refuses.
    pub fn with_lead_handoff(mut self, f: LeadHandoffFn) -> Self { self.lead_handoff = Some(f); self }
    /// `seat window`'s write bound to the fleet settings writer (the front's composition); unbound, it refuses.
    pub fn with_seat_word(mut self, f: SeatWordFn) -> Self { self.seat_word = Some(f); self }
    /// `seat silent-drop` bound to the chat store's keyed machine row (the front's composition); unbound, a post fails
    /// and stays owed (never latches).
    pub fn with_drop_poster(mut self, poster: DropPoster) -> Self { self.drop_poster = Some(poster); self }
    /// Bind `fleet expert build`'s two seed readers on a duty already composed (the front, once the chat store and the
    /// task fold both exist). First binding wins; a second is ignored, as the readers are one per front.
    pub fn bind_seed_readers(&self, rows: crate::experts::SeedRowReader, tasks: crate::experts::SeedTaskReader) {
        let _ = self.seeds.set((rows, tasks));
    }
    pub fn bind_expert_chat(&self, post: crate::experts::ExpertAskPoster, reply: crate::experts::ExpertReplyReader) {
        let _ = self.expert_chat.set((post, reply));
    }
    pub(crate) fn expert_chat(&self) -> Option<&(crate::experts::ExpertAskPoster, crate::experts::ExpertReplyReader)> {
        self.expert_chat.get()
    }

    pub fn bind_open_rows(&self, rows: OpenRowsFn) {
        let _ = self.open_rows.set(rows);
    }
    /// Bind the messages that wait for a seat's answer: first binding wins.
    pub fn bind_waiting_asks(&self, asks: WaitingAsksFn) { let _ = self.waiting_asks.set(asks); }
    /// Bind the road of Fleet's own lines through a seat's inbox wait: first binding wins.
    pub fn bind_wait_door(&self, door: WaitDoor) { let _ = self.wait_door.set(door); }
    /// Bind the On You page's waiting cards: first binding wins.
    pub fn bind_waiting(&self, read: WaitingRead) { let _ = self.waiting.set(read); }

    /// Say in the pane host's window how many cards wait for the owner in each project ([`waitingnote`]).
    pub fn waiting_notes(&self) -> Result<(), String> { waitingnote::pass(self) }

    /// Bind the reader of the helpers a usage limit ended ([`HelpersFn`]). First binding wins.
    pub fn bind_helpers(&self, owed: HelpersFn) { let _ = self.helpers_owed.set(owed); }
    /// `line`, which continues `seat`, with the helpers it is owed named at its end; the second is called once it reached it.
    pub(crate) fn with_helpers(&self, seat: &str, record: &Map<String, Value>, line: &str) -> (String, Box<dyn FnOnce() + Send>) {
        match self.helpers_owed.get().and_then(|owed| owed(seat, record)) {
            Some(owed) => (format!("{line} {}", owed.words), owed.told),
            None => (line.to_owned(), Box::new(|| ())),
        }
    }
    /// Bind `seat check`'s console roster reader on a duty already composed (the front, once its console exists; a
    /// test binds its canned doc the same way). First binding wins; a second is ignored, as the reader is one per front.
    pub fn bind_seat_check(&self, check: SeatCheckFn) { let _ = self.seat_check.set(check); }
    /// The bound `seat check` reader, None while the console side is unbound.
    pub(crate) fn seat_check_reader(&self) -> Option<&SeatCheckFn> { self.seat_check.get() }
    /// Bind `seat land-rate`'s reader (the console's seat land share doc, `{"state","seat","line",...}`) the way
    /// [`Self::bind_seat_check`] binds the roster's. First binding wins.
    pub fn bind_land_share(&self, read: SeatCheckFn) { let _ = self.land_share.set(read); }
    /// The bound `seat land-rate` reader, None while the console side is unbound.
    pub(crate) fn land_share_reader(&self) -> Option<&SeatCheckFn> { self.land_share.get() }
    /// Bind `handoff check --hook-json`'s compact-end capture on a duty already composed (the front, once duty 6
    /// exists — the same point `bind_seed_readers` binds at). First binding wins; a second is ignored, as the
    /// capture is one per front.
    pub fn bind_hook_compact(&self, capture: HookCompactFn) { let _ = self.hook_compact.set(capture); }
    /// The bound compact-end capture, None while duty 6's side is unbound.
    pub(crate) fn hook_compact(&self) -> Option<&HookCompactFn> { self.hook_compact.get() }
    /// Bind the user manager a proxy seat's proxy is started through ([`crate::proxy::SystemUnits`] in production).
    pub fn with_proxy_units(mut self, units: std::sync::Arc<dyn crate::proxy::Units + Send + Sync>) -> Self { self.proxy_units = Some(units); self }
    /// Bind the PATH a spawn looks its agent program up on (`None`, the environment names none: what execvp searches then).
    pub fn with_program_path(mut self, path: Option<std::ffi::OsString>) -> Self {
        self.program_path = Some(path.unwrap_or_else(|| "/bin:/usr/bin".into()));
        self
    }

    pub fn vendor_comms(&self) -> std::collections::BTreeSet<String> {
        let register = self.register();
        let Ok(names) = register.names() else { return std::collections::BTreeSet::new(); };
        let mut out = std::collections::BTreeSet::new();
        for name in names {
            if let Ok(Some(rec)) = self.cached_seat_record(&register, &name) {
                out.extend(crate::census::vendor_names(&rec));
            }
        }
        out
    }
    /// The mode `seats.orca_prune_missing_projects` names for the host-project sweep, with why when it did not read.
    pub fn host_projects_mode(&self) -> (crate::hostprojects::Mode, Option<String>) {
        use crate::host::Settings as _;
        let settings = settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::hostprojects::mode_of(settings.text(crate::hostprojects::MODE_KEY).map_err(|e| e.to_string()))
    }

    /// The pane host's projects whose folder is gone (`crate::hostprojects::sweep`), over the host `seats.pane_host`
    /// names; each removed through the host's own remove call when `remove`.
    pub fn host_projects(&self, remove: bool) -> crate::hostprojects::Swept {
        let settings = settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        match crate::host::detect(&settings) {
            Ok(Some((_, host))) => crate::hostprojects::sweep(host.as_ref(), remove, &crate::hostprojects::folder_gone),
            Ok(None) => crate::hostprojects::Swept::nothing("orca-projects: no pane host is present here"),
            Err(err) => crate::hostprojects::host_unread(&err),
        }
    }

    /// The process table itself, read as the census reads it (/proc, or the system's own list where there is none).
    pub(crate) fn process_table(&self) -> Arc<dyn crate::census::ProcFs + Send + Sync> {
        self.proc_fs.clone().unwrap_or_else(|| Arc::new(crate::census::RealProc { root: self.proc_root.clone() }))
    }

    /// One process census walk over this duty's /proc and state root (a test's injected census under `with_runtime`), each
    /// process filed under its seat's current name ([`Self::by_current_names`]).
    pub fn walk_census(&self) -> crate::census::Census {
        self.by_current_names(self.census_fn.as_ref().map_or_else(|| crate::census::walk(&crate::census::RealProc { root: self.proc_root.clone() }, &self.walk_options()), |f| f(&self.state_root)))
    }
    /// Cached process census walk (held `CENSUS_CACHE_TTL`, 30 s) for periodic read-only callers; always bypassed when a
    /// custom `census_fn` is bound.
    pub fn walk_census_cached(&self) -> crate::census::Census {
        if self.census_fn.is_some() {
            return self.walk_census();
        }
        let opts = self.walk_options();
        self.walk_census_cached_with_options(&opts)
    }
    /// Cached process census walk (held `CENSUS_CACHE_TTL`, 30 s) reusing caller-computed `WalkOptions`.
    /// Uses the process-global `/proc` cache when `proc_root == /proc` so separate `SeatsDuty` / console
    /// readers on the same estate share one walk per hold, and uses the duty's own bounded cache otherwise.
    pub fn walk_census_cached_with_options(&self, opts: &crate::census::WalkOptions) -> crate::census::Census {
        self.walk_census_cached_at(&self.proc_root, opts)
    }
    /// Cached process census walk over `proc_root` (held `CENSUS_CACHE_TTL`, 30 s), returning `(census, age)`
    /// (`Duration::ZERO` when freshly walked).
    pub fn walk_census_cached_at_with_age(
        &self,
        proc_root: &Path,
        opts: &crate::census::WalkOptions,
    ) -> (crate::census::Census, std::time::Duration) {
        if self.census_fn.is_some() {
            return (self.walk_census(), std::time::Duration::ZERO);
        }
        let ttl = self.census_ttl();
        if proc_root == Path::new("/proc") {
            let (raw, age) = crate::census_cache::walk_cached_proc_ttl_with_age(opts, ttl);
            return (self.by_current_names(raw), age);
        }
        let (raw, age) = crate::census_cache::walk_with_cache_age(&self.census_cache, proc_root, opts, ttl, || {
            crate::census::walk(&crate::census::RealProc { root: proc_root.to_path_buf() }, opts)
        });
        (self.by_current_names(raw), age)
    }
    /// Cached process census walk over `proc_root` (held `CENSUS_CACHE_TTL`, 30 s) sharing the process-global
    /// `/proc` cache when `proc_root == /proc` and this duty's bounded `census_cache` otherwise.
    pub fn walk_census_cached_at(&self, proc_root: &Path, opts: &crate::census::WalkOptions) -> crate::census::Census {
        self.walk_census_cached_at_with_age(proc_root, opts).0
    }
    /// The census every reader of this duty reads: each process the walk filed under a former name of a renamed seat
    /// (its environ keeps the name its start froze) filed under the seat's current name, from the rename lineage
    /// ([`crate::record::current_names`], one read per change of the lineage). A former name a seat record still holds is
    /// that seat's own and keeps its processes; a record that does not read keeps them too, and the seat's process set reads
    /// UNKNOWN (`Census::names_unproven`), never gone. A relaunch read a renamed seat
    /// gone by its new name and started a second CLI beside the live one; every reader asks by the current name.
    ///
    /// A census walked outside this duty (the chat crate's beacon census, the doctor's) is filed here too, so every reader
    /// of a renamed seat's process asks by the one name.
    pub fn by_current_names(&self, mut census: crate::census::Census) -> crate::census::Census {
        if crate::record::current_names(&self.global_dir).is_empty() {
            return census;
        }
        census.file_under_current_names(self.current_name_of());
        census
    }
    /// The one answer to "is this name a former name of a renamed seat?", from the rename lineage
    /// ([`crate::record::current_names`]): the seat's current name when no record of its own still holds the name, None when
    /// the name is current or still a seat of its own, and the current name with why when the former name's record does not
    /// read. [`Self::by_current_names`] files processes by it; the beacon census files registry rows and roster names by it.
    pub fn current_name_of(&self) -> impl Fn(&str) -> Option<Result<String, (String, String)>> + '_ {
        let current = crate::record::current_names(&self.global_dir);
        let register = std::cell::OnceCell::new();
        move |filed: &str| {
            let new = current.get(&filed.to_lowercase()).filter(|new| !new.eq_ignore_ascii_case(filed))?;
            match self.cached_seat_record(register.get_or_init(|| self.register()), filed) {
                Ok(None) => Some(Ok(new.clone())),
                Ok(Some(_)) => None,
                Err(err) => Some(Err((new.clone(), format!("whether {filed} is still a seat of its own did not read: its record: {err}")))),
            }
        }
    }
    pub(crate) fn census_ttl(&self) -> std::time::Duration {
        self.timings
            .census_ttl_s
            .map_or(crate::census_cache::CENSUS_CACHE_TTL, fleetd_infra::time::safe_duration_secs)
    }
    /// Cached process census walk (held `CENSUS_CACHE_TTL`, 30 s) reusing already-read seat records for `vendor_comms`.
    pub fn walk_census_cached_with_records(&self, records: &BTreeMap<String, serde_json::Map<String, Value>>) -> crate::census::Census {
        if self.census_fn.is_some() {
            return self.walk_census();
        }
        let opts = self.walk_options_from_records(records.values());
        self.walk_census_cached_with_options(&opts)
    }

    /// Cached process census walk (held `CENSUS_CACHE_TTL`, 30 s) reusing `Arc`-shared seat records with zero deep clones.
    pub(crate) fn walk_census_cached_with_shared_records(
        &self,
        records: &BTreeMap<String, Arc<serde_json::Map<String, Value>>>,
    ) -> crate::census::Census {
        if self.census_fn.is_some() {
            return self.walk_census();
        }
        let opts = self.walk_options_from_records(records.values().map(Arc::as_ref));
        self.walk_census_cached_with_options(&opts)
    }
    /// Drop cached process census snapshots for this duty's roots after a seat start/stop/relaunch/rebind/etc.
    pub fn invalidate_census_cache(&self) {
        if let Ok(mut cache) = self.census_cache.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.verdict_cache.lock() {
            cache.entries.clear();
        }
        crate::census_cache::invalidate_shared_proc_census(&self.state_root);
        crate::census_cache::invalidate_shared_proc_census(&self.global_dir);
    }
    pub(super) fn walk_options_from_records<'a>(&self, records: impl Iterator<Item = &'a serde_json::Map<String, Value>>) -> crate::census::WalkOptions {
        let vendored = records
            .flat_map(crate::census::vendor_names)
            .collect();
        crate::census::WalkOptions {
            vendored,
            state_dir: Some(self.state_root.clone()),
            global_dir: Some(self.global_dir.clone()),
            pane_of: self.census_pane_of(),
            ..Default::default()
        }
    }

    fn census_pane_of(&self) -> PaneOf {
        self.pane_of
            .get_or_init(|| crate::host::tmux::census_pane_resolver(&self.global_dir, &self.state_root))
            .clone()
    }
    pub fn walk_options(&self) -> crate::census::WalkOptions {
        crate::census::WalkOptions { vendored: self.vendor_comms(), state_dir: Some(self.state_root.clone()), global_dir: Some(self.global_dir.clone()), pane_of: self.census_pane_of(), ..Default::default() }
    }

    pub fn who(&self, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
        crate::who::serve(self, call, rest)
    }

    pub fn fleet(&self, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
        let words: Vec<&str> = rest.iter().map(String::as_str).collect();
        let mutating = crate::fleet::writes(&words);
        let ans = crate::fleet::serve_call(self, call, rest);
        if mutating {
            self.invalidate_census_cache();
        }
        ans
    }

    /// The capacity family fold for `fleet who`: the front-bound fold when one is bound (shipped default, culture, host
    /// override), else the raw `settings.json` words. `(provider_families, native_family)`.
    pub(crate) fn capacity_fold(&self) -> (Vec<String>, Option<String>) {
        if let Some(fold) = &self.capacity_fold {
            return fold();
        }
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let families = settings
            .get("capacity.provider_families")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let native = settings.get("seats.native_family").and_then(Value::as_str).map(str::to_owned);
        (families, native)
    }
    pub(crate) fn read_panes(&self) -> Result<Vec<crate::wake::rebind::PaneInfo>, String> {
        self.read_keyed_panes().map(|(panes, _)| panes)
    }
    /// [`Self::read_panes`] with each live pane's lasting key (a bound panes seam names none).
    pub(crate) fn read_keyed_panes(&self) -> Result<KeyedPanes, String> {
        self.panes_fn.as_ref().map_or_else(|| live_panes_from_host(&self.global_dir, &self.state_root), |f| f().map(|panes| (panes, BTreeMap::new())))
    }
    /// `<fleet global>` this duty reads (the proxy-usage ledger, the archive tree, the hook records live under it).
    pub fn global(&self) -> &Path { &self.global_dir }
    pub(crate) fn state_root(&self) -> &Path { &self.state_root }
    /// The chat store's dir when this front serves one (the seat register's custody fence and the
    /// lead stand-in walk read it).
    pub(crate) fn chat_dir(&self) -> Option<&Path> { self.chat_dir.as_deref() }

    /// The /proc root the seat sensors read (a test's fake one under `with_runtime`).
    pub(crate) fn proc_root(&self) -> &Path { &self.proc_root }
    pub(crate) fn register(&self) -> Register {
        let mut r = register_at(&self.global_dir, &self.state_root)
            .with_launch_words(adopt::import_reader(self.global_dir.clone(), self.proc_root.clone()));
        if self.chat_dir.is_some() { r = r.with_chat(self.chat_dir.clone()); }
        r
    }

    /// Every name the register lists, including a seat whose record does not read ([`Register::names`] keeps it listed),
    /// so a reader can tell a registered seat with an unreadable record from a process the register never named.
    pub fn registered_names(&self) -> Result<std::collections::BTreeSet<String>, String> {
        self.register().names().map_err(|e| format!("the register did not read: {e}"))
    }

    /// Every registered seat's `Arc`-shared record AND the full registered name set in ONE register pass
    /// (zero deep JSON map clones, zero second `register.names()` directory walk).
    #[allow(clippy::type_complexity)]
    pub(super) fn records_and_names_shared(
        &self,
    ) -> Result<(BTreeMap<String, Arc<serde_json::Map<String, Value>>>, BTreeSet<String>), String> {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        self.records_and_names_shared_at(now)
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn records_and_names_shared_at(
        &self,
        now: f64,
    ) -> Result<(BTreeMap<String, Arc<serde_json::Map<String, Value>>>, BTreeSet<String>), String> {
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        let records = names
            .iter()
            .filter_map(|seat| self.cached_seat_record_at(&register, seat, now).ok().flatten().map(|m| (seat.clone(), m)))
            .collect();
        Ok((records, names))
    }

    /// Every registered seat's record, by name, shared via `Arc` from the stat-validated record cache
    /// with zero deep JSON map cloning per pass.
    pub(crate) fn records_shared(&self) -> Result<BTreeMap<String, Arc<serde_json::Map<String, Value>>>, String> {
        self.records_and_names_shared().map(|(records, _)| records)
    }

    /// Every registered seat's record, by name, as the register reads it (duty 8's idle-seat reading: project and role).
    /// Uses the duty's stat-validated per-file seat record cache (2 s racy-write settle guard, bounded to 1024 entries)
    /// and prunes deleted seats so unchanged register files cost zero file reads.
    pub fn records(&self) -> Result<BTreeMap<String, serde_json::Map<String, Value>>, String> {
        Ok(self.records_shared()?.into_iter().map(|(seat, m)| (seat, (*m).clone())).collect())
    }

    /// One pass over the register returning both readable seat records and `(seat -> read error)` for any registered
    /// seat whose record file failed to read, so whole-fleet dry runs name unreadable seats rather than dropping them.
    #[allow(clippy::type_complexity)]
    pub(crate) fn records_with_errors(
        &self,
    ) -> Result<(BTreeMap<String, serde_json::Map<String, Value>>, BTreeMap<String, String>), String> {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        let register = self.register();
        let names = register.names().map_err(|e| format!("the register did not read: {e}"))?;
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        let mut records = BTreeMap::new();
        let mut unread = BTreeMap::new();
        for seat in names {
            match self.cached_seat_record_at(&register, &seat, now) {
                Ok(Some(m)) => { records.insert(seat, (*m).clone()); }
                Ok(None) => {}
                Err(why) => { unread.insert(seat, why.to_string()); }
            }
        }
        Ok((records, unread))
    }

    pub fn claude_sessions(&self) -> BTreeMap<String, (std::collections::BTreeSet<String>, Option<String>)> {
        let register = self.register();
        let mut out: BTreeMap<String, (std::collections::BTreeSet<String>, Option<String>)> = BTreeMap::new();
        for seat in register.names().unwrap_or_default() {
            let Ok(Some(record)) = self.cached_seat_record(&register, &seat) else { continue };
            let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
            let entry = out.entry(seat).or_default();
            entry.0.extend(text("session"));
            entry.1 = text("config_home");
        }
        for (seat, rows) in self.live_rows() {
            out.entry(seat).or_default().0.extend(rows.iter().filter_map(|r| r.get("session").and_then(Value::as_str)).filter(|s| !s.is_empty()).map(str::to_owned));
        }
        out
    }

    pub fn live_rows(&self) -> BTreeMap<String, Vec<Value>> {
        Self::rows_of(&self.walk_census_cached(), None)
    }

    /// [`Self::live_rows`], or None when this pass's proc listing or a harness's environ did not read: a reader that takes
    /// a seat's absence to mean nothing runs there (the usage reader's unused accounts) must not read an unread census as
    /// an empty one. Each row also carries its token `provider` (`fleet who`'s fold, [`crate::who::provider`]): a Claude
    /// process a proxy seat runs spends its own provider's tokens, so its login-less home names no Claude account to miss.
    pub fn live_rows_read(&self) -> Option<BTreeMap<String, Vec<Value>>> {
        let records = self.records_shared().unwrap_or_default();
        let census = self.walk_census_cached_with_shared_records(&records);
        let read = matches!(census.seats(), crate::census::Seats::Known(_))
            && census.sources.get(&crate::census::Source::Environ).is_none_or(crate::census::SourceState::answered);
        read.then(|| self.provider_rows(&census, records).0)
    }

    fn provider_rows(&self, census: &crate::census::Census, records: SharedRecords) -> (BTreeMap<String, Vec<Value>>, SharedRecords) {
        let (provider_families, native_family) = self.capacity_fold();
        let identity = crate::who::Identity {
            records,
            provider_families,
            native_family: native_family.or_else(|| Some("claude".to_owned())),
            proc_root: Some(self.proc_root.clone()),
        };
        (Self::rows_of(census, Some(&identity)), identity.records)
    }

    /// All five stack readers judge the same set of processes, or all report the same unread census.
    pub fn stack_seats(&self) -> Result<StackSeats, String> {
        let (records, registered) = self.records_and_names_shared()?;
        let census = self.walk_census_cached_with_shared_records(&records);
        if !matches!(census.seats(), crate::census::Seats::Known(_))
            || census.sources.get(&crate::census::Source::Environ).is_some_and(|s| !s.answered())
        {
            return Err("the process census did not read complete".into());
        }
        let (rows, records) = self.provider_rows(&census, records);
        Ok(StackSeats { rows, records, registered, census })
    }

    /// The releases one live seat runs fleet code from now (crate::record::seat_release_surfaces), read for `fleet q stack`
    /// layer 4: its hook pin or the estate's live client, its seat PATH `fleet`, and every release path its harness
    /// processes' (`pid_starts`) launch env and args and its hook config file (`<config_home>/settings.json` for a Claude-shaped
    /// home, `config.json` for devin's) name outright. Reuses bounded caches for immutable `(pid, starttime)` launch texts
    /// and stat-verified hook config files so steady-state `stack-fab` passes read zero bytes for unchanged seats.
    pub fn seat_release_surfaces(
        &self,
        seat: &str,
        record: Option<&serde_json::Map<String, Value>>,
        pid_starts: &[(i64, Option<u64>)],
    ) -> Result<Vec<crate::record::ReleaseSurface>, String> {
        const CONFIG_MAX: u64 = 1 << 20;
        let (estate_root, artifact_root) = settings::release_roots(&self.global_dir)
            .ok_or_else(|| format!("{} does not name the release estate", crate::seathooks::ESTATE_ROOT_KEY))?;
        let recorded = record.and_then(crate::record::release_commit_from_map);
        let mut out = crate::record::seat_release_surfaces(
            &estate_root,
            artifact_root.as_deref(),
            seat,
            &[],
            recorded,
        )?;
        let prefixes = crate::record::release_prefixes(&estate_root, artifact_root.as_deref());
        let read_small = |p: &Path| fleetd_infra::fs::read_head(p, CONFIG_MAX).ok();

        for &(pid, starttime) in pid_starts {
            let (env_shas, cmd_shas) = if let Some(st) = starttime {
                cached_proc_release_shas(&self.proc_root, pid, st, &prefixes, CONFIG_MAX)
            } else {
                let dir = self.proc_root.join(pid.to_string());
                let env_s = read_small(&dir.join("environ"))
                    .map(|b| crate::record::releases_named(&b, &prefixes).into_iter().collect())
                    .unwrap_or_default();
                let cmd_s = read_small(&dir.join("cmdline"))
                    .map(|b| crate::record::releases_named(&b, &prefixes).into_iter().collect())
                    .unwrap_or_default();
                (env_s, cmd_s)
            };
            for sha in env_shas {
                out.push(crate::record::ReleaseSurface {
                    surface: "launch env".into(),
                    sha,
                    follows_live: false,
                });
            }
            for sha in cmd_shas {
                out.push(crate::record::ReleaseSurface {
                    surface: "launch args".into(),
                    sha,
                    follows_live: false,
                });
            }
        }

        if let Some(home) = record
            .and_then(|r| r.get("config_home"))
            .and_then(Value::as_str)
            .filter(|h| !h.trim().is_empty())
        {
            for (name, label) in [
                ("settings.json", "hook config settings.json"),
                ("config.json", "hook config config.json"),
            ] {
                let cfg_path = Path::new(home.trim()).join(name);
                for sha in cached_cfg_release_shas(&cfg_path, &prefixes, CONFIG_MAX) {
                    out.push(crate::record::ReleaseSurface {
                        surface: label.into(),
                        sha,
                        follows_live: false,
                    });
                }
            }
        }
        Ok(out)
    }

    /// The census rows by seat; with `identity`, each row's token `provider` besides (the records read once per call).
    fn rows_of(census: &crate::census::Census, identity: Option<&crate::who::Identity>) -> BTreeMap<String, Vec<Value>> {
        census.by_seat.iter().map(|(seat, pids)| {
            let rows = census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child).map(|r| {
                let mut row = json!({"pid": r.pid, "starttime": r.starttime.to_string(), "session": r.session, "home": r.home, "cli": r.cli, "child": r.child});
                if let Some(identity) = identity {
                    row["provider"] = json!(crate::who::provider(r, identity));
                }
                row
            }).collect();
            (seat.clone(), rows)
        }).collect()
    }

    pub fn run_boot_pass(&self, boot: &str, by: &str, cfg: &crate::wake::boot::PassConfig, members: &[String], hooks: &mut impl crate::wake::boot::PassHooks) -> Vec<crate::wake::boot::PassRow> {
        crate::wake::boot::run_pass(&self.global_dir, boot, by, cfg, members, hooks)
    }
    pub fn rebind_seat(&self, seat: &str, census: &crate::census::Census, panes: &[crate::wake::rebind::PaneInfo], proc_root: &Path, apply: bool, before_write: impl FnOnce()) -> crate::wake::rebind::RebindOutcome {
        let out = crate::wake::rebind::rebind_seat(&self.register(), seat, census, panes, proc_root, apply, before_write);
        if apply && matches!(out, crate::wake::rebind::RebindOutcome::Rebound(_) | crate::wake::rebind::RebindOutcome::Adopted(_)) {
            self.invalidate_census_cache();
        }
        out
    }
    pub fn holder_liveness_board(&self, claims: &[(String, String, Option<String>)]) -> Result<Vec<(String, &'static str, String)>, String> {
        let (census, register) = (self.walk_census_cached(), self.register());
        let pass = std::cell::RefCell::new(FactPass::new(&self.global_dir, &self.state_root));
        crate::census::holder_liveness_board(&census, claims, |holder| match self.resolve_now(&register, holder) {
            Ok(None) => Ok(None),
            Ok(Some((bound, rec))) => Ok(Some(holder_liveness_facts_with_proc(holder, &bound, &rec, &census, self.sources(), &mut pass.borrow_mut()))),
            Err(err) => Err(format!("the register did not read: {err}")),
        })
    }
    pub fn fleet_global(&self) -> &Path {
        &self.global_dir
    }

    /// The seat register, for the kernel bodies.
    pub(crate) fn seat_register(&self) -> Register {
        self.register()
    }

    /// A fresh census, through the bound runtime when the front bound one.
    pub(crate) fn census_now(&self) -> crate::census::Census {
        self.walk_census()
    }

    /// The process table this duty reads (`/proc`, or a test's tree).
    pub fn proc_dir(&self) -> &Path {
        &self.proc_root
    }

    fn guest_exec(&self, call: &Call<'_>, rest: &[String]) -> Value {
        let cwd = call.request.get("cwd").and_then(Value::as_str).unwrap_or("");
        let mut words = rest.to_vec();
        // join records who let the guest in: the caller the front knows, where no --by of its own stands.
        let by = call.caller_text("name").filter(|name| crate::lifecycle::valid_seat_name(name) && !words.iter().any(|w| w == "--by"));
        if let (Some("join"), Some(by)) = (words.first().map(String::as_str), by) {
            words.extend(["--by".to_owned(), by.to_owned()]);
        }
        crate::guest::exec(&self.global_dir, &self.state_root, self.chat_dir.as_deref(), cwd, &words)
    }

    /// One `fleet seat <word> …` call: the word's row of the one table ([`seattable`]) runs it.
    fn seat(&self, call: &Call<'_>, words: &[String], which: &str) -> Result<Value, Refusal> {
        let rest = &words[2..];
        let answer = match seattable::find(which).map(|verb| &verb.run) {
            Some(seattable::Run::Answer(run)) => run(self, call, rest)?,
            Some(seattable::Run::Start(mode)) => return Ok(seat_start_verb(self, call, words, rest, *mode)),
            Some(seattable::Run::Guest) => match rest {
                [word, seat, ..] if matches!(word.as_str(), "join" | "leave") && !asks_help(rest) => match may_act(self, call, "guest", seat, false) {
                    Some(denied) => denied,
                    None => return Ok(self.guest_exec(call, rest)),
                },
                _ => return Ok(self.guest_exec(call, rest)),
            },
            Some(seattable::Run::Elsewhere) => return Err(unserved(which)),
            None => crate::seatwords::moved(which)
                .or_else(|| {
                    // A group's heading typed before its verb: say the line to type.
                    let way = rest.first().filter(|next| seattable::find(next).is_some());
                    crate::seatwords::not_a_verb(which, &way.map_or_else(seattable::usage, |next| format!("type: fleet seat {next} ...")))
                })
                .ok_or_else(|| unserved(which))?,
        };
        Ok(as_help(words, answer).to_value())
    }

    /// Write `now` as `seat`'s record when, under its custody fence, it still reads `was` (compare-and-swap; the
    /// register's own view fields and stamps, `seat`, `source`, `error` and `updated`, do not count). A record that
    /// changed or is gone writes nothing and says so.
    pub fn put_record_if(&self, seat: &str, was: &Map<String, Value>, now: &Map<String, Value>) -> Result<(), String> {
        fn bare(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
            m.iter().filter(|(k, _)| !["seat", "source", "error", "updated"].contains(&k.as_str())).collect()
        }
        let mut swapped = false;
        self.register().update_map(seat, |current| {
            swapped = bare(current) == bare(was);
            if swapped { current.clone_from(now); }
            swapped
        }).map_err(|e| format!("the register did not write: {e}"))?;
        if swapped { Ok(()) } else { Err("its record changed since it was read, or is gone; nothing was written".to_owned()) }
    }

    pub fn host_select_claude(&self, account_id: &str, remote_env: Option<&str>, on_exposure: Option<&mut dyn FnMut(&str)>) -> Result<Value, crate::host::HostError> {
        use crate::host::Settings;
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let orca = crate::host::orca::Orca::new(&hs)?;
        orca.select_claude_account(account_id, &hs.text("seats.orca_switch_guard").unwrap_or_else(|_| "warn".into()), remote_env, on_exposure)
    }

    pub fn host_claude_accounts(&self) -> Result<Vec<crate::host::ratelimits::ClaudeAccount>, crate::host::HostError> {
        crate::host::orca::Orca::new(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root })?.claude_accounts()
    }

    pub fn host_switch_exposure(&self) -> Result<Option<String>, crate::host::HostError> {
        let (ready, why) = crate::host::orca::Orca::new(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root })?.switch_ready();
        Ok((!ready).then_some(why))
    }

    pub fn rate_limits(&self, timeout: Option<f64>, refresh: bool) -> Result<Value, crate::host::HostError> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::host::ratelimits::rate_limits(&hs, timeout, refresh)
    }

    /// What `orca account list --json` prints, over Orca's running unix runtime socket only (never spawns the Electron CLI).
    /// Returns `None` when no runtime socket metadata exists here.
    pub fn orca_runtime_account_list(&self, timeout: Option<f64>, refresh: bool) -> Option<Result<Value, crate::host::HostError>> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let orca = crate::host::orca::Orca::new(&hs).ok()?;
        orca.runtime_account_list_joined(timeout, refresh)
    }

    /// The home and project the calling seat's record files.
    fn expert_asker(&self, call: &Call<'_>) -> crate::experts::Asker {
        let name = call.caller_text("name").map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned);
        let record = name.as_deref().and_then(|n| self.register().get_map(n).ok().flatten());
        let said = |key: &str| record.as_ref()?.get(key)?.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let read_any_lane = call
            .caller
            .and_then(|c| c.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|caps| caps.iter().any(|v| v.as_str() == Some("chat.read_any_lane")));
        crate::experts::Asker { home: said("config_home"), project: said("project"), name, read_any_lane }
    }

    /// Whose each of `asks` is, asked from the caller's folder ([`crate::realms`]); `states` puts the state `fleet seat list`
    /// reads, and the end of a rest, beside each name.
    fn whose(&self, cwd: Option<&Path>, project: Option<&str>, asks: &[String], states: bool) -> Vec<Value> {
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let setting = |key: &str| settings::fleet_setting(&settings, key, &self.state_root).ok();
        let now = crate::record::now_epoch();
        let realms = crate::realms::Realms { global: &self.global_dir, state_root: &self.state_root, chat_dir: self.chat_dir.as_deref(), setting: &setting, now };
        let state = |seat: &str| {
            let view = states.then(|| observations::view_one(self, seat).ok().flatten()).flatten()?;
            let until = crate::lifecycle::read_rest(&self.global_dir, seat).standing(now).and_then(|rest| rest.until).and_then(crate::record::epoch_ts);
            Some(view.state.to_lowercase() + &until.map(|at| format!(" until {at}")).unwrap_or_default())
        };
        let claims = realms.claims();
        asks.iter().map(|ask| realms.answer(&claims, ask, cwd, project, &state)).collect()
    }

    /// One `fleet expert` / `fleet session experts` call's context: the fleet global dir, its settings, the caller's cwd,
    /// the state root the target seat's record reads from, and the seed readers `expert build` feeds its pack with.
    fn expert_ctx(&self, call: &Call<'_>) -> crate::experts::Ctx<'_> {
        let (cwd, asker) = (call.request.get("cwd").and_then(Value::as_str).map(str::to_owned), self.expert_asker(call));
        let (from, project) = (cwd.clone().map(PathBuf::from), asker.project.clone());
        crate::experts::Ctx {
            global: &self.global_dir,
            knobs: expert_knobs(&self.global_dir, &self.state_root),
            cwd,
            now: UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64),
            state_root: Some(&self.state_root),
            proc_root: Some(&self.proc_root),
            seed_rows: self.seeds.get().map(|(rows, _)| rows),
            seed_tasks: self.seeds.get().map(|(_, tasks)| tasks),
            expert_post: self.expert_chat.get().map(|(post, _)| post),
            expert_reply: self.expert_chat.get().map(|(_, reply)| reply),
            asker,
            whose: Some(Box::new(move |asks: &[String], states: bool| self.whose(from.as_deref(), project.as_deref(), asks, states))),
            session_home: Some(Box::new(|sid: &str| {
                crate::experts::live_holders(&self.walk_census_cached(), sid, &|pid| crate::experts::proc_argv(&self.proc_root, pid))
            })),
        }
    }

    pub fn kept_copies(&self, user_home: &Path) -> Vec<std::path::PathBuf> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::host::ratelimits::kept_copies(&hs, user_home)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DutyWaker<'a> {
    duty: &'a SeatsDuty,
    register: &'a Register,
    host_name: &'a str,
    host: &'a dyn crate::host::PaneHost,
    settings: &'a DutyRecipeSettings<'a>,
    now: f64,
    /// The start of the wall rest this line goes through ([`crate::walldoor::Waker::ask`]), None for every other line.
    asking: Option<f64>,
}

/// The refusal for a duty-2 `fleet seat` sub-verb this crate claims but does not serve: the router's own
/// `not_implemented`, naming duty 2 and its ledger row, so a caller reads the same words whichever duty it asks.
fn unserved(word: &str) -> Refusal {
    Refusal::with(
        "not_implemented",
        format!(
            "fleet seat {word} is not available in fleet 0.1 ({}); nothing ran",
            crate::DUTY
        ),
    )
}

impl Duty for SeatsDuty {
    fn number(&self) -> u8 { 2 }

    fn serving(&self) { rehome::take_over_fleet_home(self); }

    /// [`OPS`]: `seats.list`, the identity writes, `team.read` and `seat.restore`; every other route op duty 2 owns is
    /// still `serve: not_implemented`.
    fn ops(&self) -> &[&'static str] { OPS }
    fn verbs(&self) -> &[&'static str] { VERBS }
    /// The concrete duty, so the front can bind `seat check`'s console roster reader into it once the console exists
    /// (fleetd-console depends on this crate, never the reverse — the `seat rename` seams' own shape).
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    /// `seat boot-brief` reads the caller's room ([`crate::seatwords::CALLER_ENV`]), `seat who` its own
    /// config home ([`crate::who::SEAT_WHO_ENV`]), `seat restore-launch` and its keyless op `seat.restore` the asking
    /// shell's config home ([`restorelaunch::CALLER_ENV`]; for the op, the env's presence is the front's same-uid proof),
    /// and `handoff check --hook-json` the power-compact opt-in its bound capture shares with the native hook path
    /// (fleetd-hooks' peer-env KEYS admit the same name). Static names for the two in-place launch grammars;
    /// `caller_env_filter` adds the setting-selected non-secret factory inputs. build_start consumes them only when
    /// req.exec is true; a pane's destination shell stays UNKNOWN.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        if let Some(names) = crate::seatwords::caller_env_names(request) { return names; }
        if restorelaunch::reads_caller_env(request) { return &restorelaunch::CALLER_ENV; }
        if start_env::reads_launch_caller_env(request) { return &[start_env::PLUGIN_DIRS_ENV]; }
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("seat"), Some("who")) => &crate::who::SEAT_WHO_ENV,
            (Some("seat"), Some("add")) => &["PATH"],
            (Some("handoff"), Some("check")) if words.iter().any(|w| w == "--hook-json") => &["FLEET_POWER_COMPACT"],
            _ => &[],
        }
    }
    fn caller_env_filter(&self, request: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv {
        if start_env::reads_launch_caller_env(request) {
            start_env::launch_caller_env(&start_settings_map(&self.global_dir).unwrap_or_default())
        } else { fleetd_infra::duty::CallerEnv::exact(self.caller_env(request)) }
    }
    /// `seat boot-brief` reads the caller's room ([`crate::seatwords::CALLER_ENV`]) and `seat who` its own
    /// config home ([`crate::who::SEAT_WHO_ENV`]); no other words read the caller's environment.
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op == LIST_OP {
            let _ = self.deny_gate()?;
            return seats_list_op(self, call);
        }
        if call.op == "team.read" { return team_read(self, call); }
        if call.op == "identity.stats" { return self.identity_stats(); }
        if call.op == restorelaunch::OP { return restorelaunch::serve_op(self, call.request); }
        if call.op == crate::optional_programs::PROGRAMS_LIST_OP {
            let mut map = settings::read_settings_cached(&self.global_dir).unwrap_or_default().as_ref().clone();
            // An unset setting stands at its shipped default, as the console reads it (computer.use: none is off).
            for key in crate::optional_programs::SETTINGS_KEYS {
                if let Some(v) = settings::shipped_defaults().get(*key) {
                    map.entry(*key).or_insert_with(|| v.clone());
                }
            }
            let programs = if call.request.get("fresh").and_then(Value::as_bool) == Some(true) {
                crate::optional_programs::list(&self.global_dir, &map)
            } else {
                crate::optional_programs::list_cached(&self.global_dir, &map)
            };
            return Ok(json!({ "programs": programs }));
        }
        if call.op != LIST_OP && OPS.contains(&call.op) { return self.identity_op(call); }
        if call.op != WORDS_OP { return Err(Refusal::new("unsupported_operation")); }
        let _ = self.deny_gate()?;
        let mutating = seat_writes(call.request);
        let words = call.words();
        let res = match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("identity"), Some("free-slots")) => {
                let next = "Use fleet seat board --json for the current roster; no free-slot count is inferred here.";
                let answer = if fleetd_infra::argv::asks_help(&words[2..]) {
                    CliAnswer::out(0, vec!["usage: fleet identity free-slots <seat> [--json]".into(), next.into()])
                } else { CliAnswer::refuse(2, format!("fleet identity free-slots: {next}")) };
                Ok(answer.to_value())
            }
            // Bare `fleet handoff`, help words, and unknown subverbs print usage (exit 2; `as_help` flips -h/--help to stdout rc 0).
            (Some("handoff"), Some("recover")) => Ok(as_help(&words, handoff_recover(self, &words[2..])).to_value()),
            (Some("handoff"), Some("check")) => Ok(as_help(&words, handoff::check(self, call, &words[2..])).to_value()),
            (Some("handoff"), Some("write")) => Ok(as_help(&words, handoff::write(self, call, &words[2..])).to_value()),
            (Some("handoff"), _) => Ok(as_help(&words, CliAnswer::refuse(2, HANDOFF_USAGE.to_owned())).to_value()),
            (Some("sessions"), Some("resume")) => Ok(as_help(&words, sessions_resume::resume(self, call, &words[2..])).to_value()),
            (Some("sessions"), _) => Ok(as_help(&words, seat_sessions(self, &words[1..])).to_value()),
            (Some("expert"), Some("open")) if words.iter().any(|w| w == "--goal") && !asks_help(&words[2..]) => Ok(expertwake::open(self, call, &words[2..])),
            (Some("expert"), _) => Ok(as_help(&words, crate::experts::serve(&self.expert_ctx(call), &words[1..])).to_value()),
            (Some("team"), _) => Ok(chart::serve(self, &words, call.caller)),
            (Some("skills"), _) => Ok(skills_verb(self, call, &words[1..]).to_value()),
            (Some("watch"), _) => Ok(watch::answer(&self.global_dir, call.request, &words[1..])),
            (Some("session"), Some("experts")) => {
                Ok(as_help(&words, crate::experts::serve_session(&self.expert_ctx(call), &words[2..])).to_value())
            }
            (Some("session"), _) => {
                Ok(as_help(&words, crate::session_cli::serve(&self.global_dir, &self.state_root, &words[1..])).to_value())
            }
            (Some("seat"), Some(which)) if !HELP.contains(&which) => self.seat(call, &words, which),
            (Some("seat"), _) => Ok(as_help(&words, CliAnswer::refuse(2, seattable::usage())).to_value()),
            _ => Err(Refusal::new("unsupported_operation")),
        };
        if mutating {
            self.invalidate_census_cache();
        }
        res
    }
    fn writes(&self, op: &str) -> Option<Writes> { (op == WORDS_OP).then_some(seat_writes as Writes) }
}

fn seat_writes(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some("seat"), Some("face" | "rest" | "rebind" | "supervise")) => true,
        (Some("seat"), Some("archive")) => !asks_help(&words[2..]),
        (Some("seat"), Some("close")) => !asks_help(&words[2..]),
        (Some("seat"), Some("set")) | (Some("handoff"), Some("write")) => !asks_help(&words[2..]),
        (Some("seat"), Some("stop")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("freeze" | "thaw")) => !asks_help(&words[2..]),
        (Some("seat"), Some("add")) => !asks_help(&words) && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("agent-mint")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("drain" | "return")) => nodedoor::writes(&words[2..]),
        (Some("seat"), Some("key-renew")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply") && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("rename")) => words.iter().any(|w| w == "--apply") && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("refresh")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("rerender")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply") && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("role")) => !asks_help(&words) && words.iter().any(|w| w == "--apply") && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("grant")) => !asks_help(&words) && !words.iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("lead-handoff")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("rehome")) => !asks_help(&words[2..]) && !words[2..].iter().any(|w| w == "--dry-run"),
        (Some("seat"), Some("window")) => !asks_help(&words[2..]) && words[2..].iter().filter(|w| !w.starts_with("--")).count() >= 2,
        (Some("seat"), Some("type")) => !asks_help(&words[2..]),
        (Some("seat"), Some("model")) => model::writes(&words[2..]),
        (Some("expert"), _) => crate::experts::writes(&words[1..]),
        (Some("team"), Some("set")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply"),
        (Some("skills"), Some("sync")) => !asks_help(&words[2..]) && words[2..].iter().any(|w| w == "--apply"),
        (Some("sessions"), Some("resume")) => !asks_help(&words[1..]) && words.iter().any(|w| w == "--go"),
        (Some("session"), Some("experts")) => crate::experts::session_writes(&words[2..]),
        (Some("session"), _) => crate::session_cli::writes(&words[1..]),
        (Some("seat"), Some("key")) => {
            !asks_help(&words[2..])
                && !words[2..].iter().any(|w| w == "--apply")
                && words[2..].iter().filter(|w| !w.starts_with("--")).count() >= 2
        }
        (Some("seat"), Some("best")) => best::writes(&words[2..]),
        (Some("seat"), Some("settled")) => settled::writes(&words[2..]),
        (Some("seat"), Some("mood")) => matches!(words.get(2).map(String::as_str), Some("set" | "kudos")),
        (Some("seat"), Some("fold")) => words.get(2).map(String::as_str) == Some("undo") && !asks_help(&words[3..]),
        (Some("seat"), Some("start" | "launch" | "spawn" | "wake" | "resume" | "relaunch")) => start_writes(&words[2..]),
        _ => false,
    }
}

/// The power-compaction opt-in file the hooks read (fleetd-hooks `powercompact::OPTIN_FILE`, under the global dir); the
/// one rule reads it through `crate::carryoptin::OPTIN_SEATS` (used by the carry teeth below under test).
#[cfg(test)]
const OPTIN_SEATS: &str = crate::carryoptin::OPTIN_SEATS;

/// Whether `seat` carries power compaction (one rule, [`crate::carryoptin::power_compact`]): its record's harness is a
/// Claude one unless the opt-in file overrides with an explicit entry. A record or file that does not read: no entry,
/// so a Claude seat still carries by default (its record unread is no Claude harness).
fn carries_power_compact_for(global: &Path, seat: &str, harness: Option<&str>) -> bool {
    let optin = crate::carryoptin::read_optin(global).unwrap_or_default();
    let entry = crate::carryoptin::entry_for(&optin, seat);
    crate::carryoptin::power_compact(entry, harness)
}

#[cfg(test)]
fn carries_power_compact(global: &Path, seat: &str) -> bool {
    carries_power_compact_for(global, seat, crate::carryoptin::record_harness(None, global, seat).as_deref())
}

fn precompute_opted_in(seat: &str, _family: Option<&str>, proxy: bool, settings: &Map<String, Value>) -> bool {
    if seat.is_empty() { return false; }
    if proxy { return true; }
    let seats: Vec<String> = settings.get("precompute.seats").and_then(Value::as_array)
        .map_or_else(|| vec!["all".to_owned()], |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect());
    seats.iter().any(|x| x == seat || x == "all")
}

pub(crate) fn as_help(words: &[String], answer: CliAnswer) -> CliAnswer { answer.as_help(words) }

enum Scan { Help, Words(Vec<String>, BTreeSet<String>), Unknown(String) }

fn parse(rest: &[String], flags: &[&str]) -> Scan {
    let (mut words, mut seen) = (Vec::new(), BTreeSet::new());
    for (i, arg) in rest.iter().enumerate() {
        let w = arg.as_str();
        if HELP.contains(&w) { return Scan::Help; }
        if flags.contains(&w) { seen.insert(w.to_owned()); }
        else if w.starts_with("--") { return if asks_help(&rest[i + 1..]) { Scan::Help } else { Scan::Unknown(w.to_owned()) }; }
        else { words.push(w.to_owned()); }
    }
    Scan::Words(words, seen)
}

#[cfg(test)]
mod carry_teeth {
    use super::rehome::carry_session;
    use super::*;

    fn estate(tag: &str) -> (PathBuf, PathBuf, PathBuf, Map<String, Value>) {
        let base = std::env::temp_dir().join(format!("g5carry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (old, new) = (base.join("old"), base.join("new"));
        let rec = serde_json::json!({"worktree": "/w/p"}).as_object().cloned().unwrap();
        std::fs::create_dir_all(new.join("projects/-w-p")).unwrap();
        std::fs::create_dir_all(old.join("projects/-w-p")).unwrap();
        (base, old, new, rec)
    }

    #[test]
    fn claude_seat_is_power_compact_by_default_seat_start() {
        let global = std::env::temp_dir().join(format!("g5carry-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let front = global.join("fleetd-front");
        std::fs::create_dir_all(front.join("seats")).unwrap();
        std::fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        let seats = [("quill-native", "claude-native"), ("quill-proxy", "claude-proxy"), ("quill-out", "claude-native"), ("quill-vendor", "vendor-cli")];
        for (seat, harness) in seats {
            record::put_map(&record::Register::new(front.join("seats"), front.join("seats")), seat, &mut json!({"seat": seat, "harness": harness}).as_object().cloned().unwrap()).unwrap();
        }
        let mut wrong = Vec::new();
        for (label, written) in [("file names others", true), ("file absent", false)] {
            if written { std::fs::write(global.join(OPTIN_SEATS), json!({"quill-out": false, "someone-else": true}).to_string()).unwrap(); }
            else { let _ = std::fs::remove_file(global.join(OPTIN_SEATS)); }
            for (seat, harness) in seats {
                let want = harness != "vendor-cli" && !(written && seat == "quill-out");
                let got = carries_power_compact(&global, seat);
                if got != want { wrong.push(format!("{label}: {seat} ({harness}) carries {got}, want {want}")); }
            }
        }
        let _ = std::fs::remove_dir_all(&global);
        assert!(wrong.is_empty(), "a Claude seat carries power compaction by default, the file only opts out: {wrong:#?}");
    }

    #[test]
    fn a_missing_final_source_is_no_carry_even_when_the_new_home_holds_a_copy() {
        let (base, old, new, rec) = estate("nosrc");
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "a\n").unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_err_and(|e| e.contains("cannot be proved final")), "{got:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: lost-data: the restarted agent comes up without its conversation, or on an older copy of it.
    #[test]
    fn a_conversation_under_another_folder_than_the_records_is_found_by_its_id() {
        let (base, old, new, rec) = estate("byid");
        let other = old.join("projects/-w-other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("s.jsonl"), "a\n").unwrap();
        carry_session(&rec, Some(old.to_str().unwrap()), &new, "s").unwrap();
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-other/s.jsonl")).unwrap(), "a\n");
        let third = old.join("projects/-w-third");
        std::fs::create_dir_all(&third).unwrap();
        std::fs::write(third.join("s.jsonl"), "b\n").unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_err_and(|e| e.contains("-w-other/s.jsonl") && e.contains("-w-third/s.jsonl")), "{got:?}");
        std::fs::remove_dir_all(&third).unwrap();
        std::fs::remove_dir_all(new.join("projects")).unwrap();
        std::os::unix::fs::symlink(old.join("projects"), new.join("projects")).unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_ok_and(|said| said.contains("nothing was carried")), "{got:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: lost-data: carry_would and carry_session must catch cross-folder newer/diverging copies in new_home,
    /// packed (.jsonl.zst) ambiguity/divergence, and broken-symlink destinations before an exit is typed.
    #[test]
    fn carry_catches_cross_folder_conflict_packed_divergence_and_broken_dst_before_exit() {
        let (base, old, new, rec) = estate("carry-edges");
        // 1. Cross-folder diverging/newer copy already in new_home must refuse carrying a stale other-folder copy.
        let other = old.join("projects/-w-stale");
        let real = new.join("projects/-w-real");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(other.join("s.jsonl"), "old-a\n").unwrap();
        std::fs::write(real.join("s.jsonl"), "new-x\nnew-y\n").unwrap();
        let cross = rehome::carry_would_in(None, &rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(cross.is_err(), "stale other-folder carry must refuse when new_home holds diverging copy in another folder: {cross:?}");
        std::fs::remove_dir_all(&real).unwrap();

        // 2. Broken symlink at dst must refuse in carry_would (dry run), not pretend dst is absent.
        let dst_other = new.join("projects/-w-stale");
        std::fs::create_dir_all(&dst_other).unwrap();
        std::os::unix::fs::symlink(base.join("does-not-exist"), dst_other.join("s.jsonl")).unwrap();
        let broken = rehome::carry_would_in(None, &rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(broken.is_err(), "broken symlink at dst must refuse in carry_would: {broken:?}");
        std::fs::remove_file(dst_other.join("s.jsonl")).unwrap();

        // 3. Two packed transcripts in two other folders must refuse in carry_would before /exit.
        let zst = |bytes: &[u8]| {
            let mut f = vec![0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x38];
            f.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
            let head = (u32::try_from(bytes.len()).unwrap() << 3) | 1;
            f.extend(&head.to_le_bytes()[..3]);
            f.extend(bytes);
            f
        };
        std::fs::remove_file(other.join("s.jsonl")).unwrap();
        let zst_a = zst(b"packed-a\n");
        let zst_b = zst(b"packed-b\n");
        let second = old.join("projects/-w-second");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(other.join("s.jsonl.zst"), &zst_a).unwrap();
        std::fs::write(second.join("s.jsonl.zst"), &zst_b).unwrap();
        let two_packed = rehome::carry_would_in(None, &rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(two_packed.is_err(), "two packed transcripts in different folders must refuse in carry_would: {two_packed:?}");

        // 4. Single packed source diverging from existing dst must refuse in carry_would before /exit.
        std::fs::remove_dir_all(&second).unwrap();
        std::fs::write(dst_other.join("s.jsonl"), "diverged-dst\n").unwrap();
        let packed_div = rehome::carry_would_in(None, &rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(packed_div.is_err(), "packed source diverging from dst must refuse in carry_would: {packed_div:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_helper_that_ended_after_the_rehome_does_not_refuse_the_start() {
        let (base, old, new, rec) = estate("meta");
        let helpers = old.join("projects/-w-p/s/subagents");
        std::fs::create_dir_all(&helpers).unwrap();
        std::fs::write(old.join("projects/-w-p/s.jsonl"), "a\n").unwrap();
        std::fs::write(helpers.join("agent-a1.meta.json"), r#"{"description":"x"}"#).unwrap();
        carry_session(&rec, Some(old.to_str().unwrap()), &new, "s").unwrap();
        let (next, ended) = (helpers.join("next"), r#"{"description":"x","finished":true}"#);
        std::fs::write(&next, ended).unwrap();
        std::fs::File::options().write(true).open(&next).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
        std::fs::rename(&next, helpers.join("agent-a1.meta.json")).unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.is_ok(), "{got:?}");
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-p/s/subagents/agent-a1.meta.json")).unwrap(), ended);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn diverging_histories_are_refused_and_both_kept() {
        let (base, old, new, rec) = estate("div");
        std::fs::write(old.join("projects/-w-p/s.jsonl"), "a\nb\n").unwrap();
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "x\n").unwrap();
        let got = carry_session(&rec, Some(old.to_str().unwrap()), &new, "s");
        assert!(got.as_ref().is_err_and(|e| e.contains("diverging histories")), "{got:?}");
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-p/s.jsonl")).unwrap(), "x\n");
        std::fs::write(new.join("projects/-w-p/s.jsonl"), "a\n").unwrap();
        assert!(carry_session(&rec, Some(old.to_str().unwrap()), &new, "s").is_ok(), "a prefix is topped up");
        assert_eq!(std::fs::read_to_string(new.join("projects/-w-p/s.jsonl")).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&base);
    }
}

fn str_field(map: &Map<String, Value>, key: &str) -> Option<String> { map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) }
fn join_strings(value: &Value) -> String { value.as_array().map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default() }
fn pretty_lines(value: &Value) -> Vec<String> { serde_json::to_string_pretty(value).map(|text| text.split('\n').map(str::to_owned).collect()).unwrap_or_default() }

/// The seat register under `state_root`, over the launch tree `global` names: the duty's own, and a pass's outside the front.
pub(crate) fn register_at(global: &Path, state_root: &Path) -> Register {
    Register::new(state_root.join("seats"), global.join(launch_tree_root(global))).with_global_dir(global)
}

/// The word that runs this server in a message: its own executable's full path, else `fleetd` (the binary is not always
/// on a seat's PATH, and a refusal naming a command that cannot be found sends the agent looking again).
pub fn fleetd_word() -> String {
    fleetd_infra::proc::own_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "fleetd".to_owned())
}

/// The image this process runs, as a path a child it starts can run: on Linux `/proc/self/exe`, which still names the
/// running image after its file was replaced or removed (a rebuild of the shared target, a release under a running
/// front), so a self-exec worker always speaks its parent's own words; elsewhere its own path. A client started from an
/// answer (`fleet watch`) is no child of this process and takes `fleetd_infra::proc::own_program` instead.
pub fn running_image() -> std::io::Result<PathBuf> {
    if cfg!(target_os = "linux") { Ok(PathBuf::from("/proc/self/exe")) } else { fleetd_infra::proc::own_exe() }
}

fn resolve_host(duty: &SeatsDuty, name: Option<&str>, verb: &str) -> Result<Box<dyn crate::host::PaneHost>, String> {
    if let Some(build) = &duty.host_fn {
        return build(name).map_err(|e| format!("fleet seat {verb}: pane host: {e}"));
    }
    let hs = TimedHostSettings {
        inner: DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root },
        pane_tail_ttl_s: duty.timings.pane_tail_ttl_s,
        submit_settle_s: duty.timings.submit_settle_s,
    };
    match name.filter(|s| !s.is_empty()) {
        Some(n) => crate::host::host_of(&hs, n).map_err(|e| format!("fleet seat {verb}: pane host {n}: {e}")),
        None => match crate::host::detect(&hs) {
            Ok(Some((_, h))) => Ok(h),
            Ok(None) => Err(format!("fleet seat {verb}: no pane host available")),
            Err(e) => Err(format!("fleet seat {verb}: pane host error: {e}")),
        },
    }
}

fn as_kernel<R>(by: &str, act: impl FnOnce(&Call<'_>) -> R) -> R {
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _name: &str) -> Option<bool> { None } }
    let (request, caller, deadline) = (Map::new(), json!({"name": by, "capabilities": ["seats.manage"]}), std::time::Instant::now() + std::time::Duration::from_secs(300));
    act(&Call { op: "cli.run", request: &request, caller: Some(&caller), roster: &Nobody, deadline })
}

/// What one `fleet seat type` send came to, for a caller that is not the CLI (the beacon pass's DEAF wake,
/// fleetd-chat deafwake.rs): the door's own words, without its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeAs {
    /// The line went in; the door's receipt line.
    Sent(String),
    /// No text to type (the CLI's usage refusal).
    Usage,
    /// A held seat (frozen, resting): nothing typed, and why.
    Held(String),
    /// Nothing typed, and why (an unknown seat, no pane, a box that holds text, past the budget).
    Refused(String),
}

pub(crate) fn refuse_lines(rc: i32, text: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(str::to_owned).collect(), rc }
}

pub(crate) fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, fleetd_infra::pyjson::dumps_value(value, Some(2), true).split('\n').map(str::to_owned).collect())
}

pub(crate) fn not_served_flag(flag: &str) -> CliAnswer { CliAnswer::refuse(2, format!("{flag} is not served here")) }

fn seat_account_select(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let Some(account_id) = rest.first().map(String::as_str).filter(|s| !s.is_empty()) else { return CliAnswer::refuse(2, "usage: fleet seat account-select <account-id>".into()); };
    if let Err(ans) = require_manage(duty, call, "fleet seat account-select", None) { return ans; }
    match duty.host_select_claude(account_id, None, None) {
        Ok(reply) => {
            let picked = reply.get("selectedAccountId").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(account_id);
            let label = if picked == account_id { picked.to_owned() } else { format!("{picked} ({account_id})") };
            CliAnswer::out(0, vec![format!("selected Claude account {label} (movesRunningSessions=true)")])
        }
        Err(err) => CliAnswer::refuse(1, format!("fleet seat account-select: {err}")),
    }
}

#[cfg(test)]
#[path = "wall_wake_tests.rs"]
mod wall_wake_tests;
#[cfg(test)]
#[path = "devin_wall_tests.rs"]
mod devin_wall_tests;
#[cfg(test)]
#[path = "opencode_wall_tests.rs"]
mod opencode_wall_tests;
#[cfg(test)]
#[path = "rebind_orphan_tests.rs"]
mod rebind_orphan_tests;
#[cfg(test)]
#[path = "launch_smoke_tests.rs"]
mod launch_smoke_tests;
#[cfg(test)]
#[path = "census_hold_tests.rs"]
mod census_hold_tests;
#[cfg(test)]
#[path = "rest_end_tests.rs"]
mod rest_end_tests;
#[cfg(test)]
#[path = "wall_account_tests.rs"]
mod wall_account_tests;
#[cfg(test)]
#[path = "wall_door_meter_tests.rs"]
mod wall_door_meter_tests;
#[cfg(test)]
#[path = "hand_wall_tests.rs"]
mod hand_wall_tests;
#[cfg(test)]
mod owner_name_tests;
#[cfg(test)]
mod isolated_seats_tests;

#[cfg(test)]
mod wall_memory {
    use super::forget_gone_seats;
    use std::collections::BTreeSet;

    /// A pass keeps only the seats the register names, so the register bounds it.
    #[test]
    fn the_wall_memory_forgets_a_seat_the_register_no_longer_names() {
        let mut walls = crate::health::WallWatcher::default();
        for seat in ["kept", "gone"] {
            walls.notified.insert(seat.into(), "1|2|d".into());
        }
        forget_gone_seats(&mut walls, &BTreeSet::from(["kept".to_string()]));
        assert_eq!(walls.notified.keys().collect::<Vec<_>>(), vec!["kept"]);
    }
}

#[cfg(test)]
mod vendor_cli_dismiss_defaults {
    use super::DutyRecipeSettings;
    use crate::recipe::{Lookup, Settings};

    #[test]
    fn an_unset_key_reads_the_shipped_fallback_byte_for_byte() {
        // The behaviour before the catalog carry: a home with no settings.json reads the shipped default.
        let global = std::env::temp_dir().join(format!("fleetd-dismiss-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).expect("temp global");
        let settings = DutyRecipeSettings { global: &global };
        assert_eq!(
            settings.setting("seat_availability.cgroup_root"),
            Lookup::Value(serde_json::json!("/sys/fs/cgroup")),
            "an unset shipped key must read exactly the shipped default"
        );
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_house_override_wins_over_the_shipped_fallback() {
        let global = std::env::temp_dir().join(format!("fleetd-dismiss-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).expect("temp global");
        std::fs::write(
            global.join("settings.json"),
            r#"{"seat_availability.cgroup_root":"/mnt/cgroup"}"#,
        )
        .expect("write settings.json");
        let settings = DutyRecipeSettings { global: &global };
        assert_eq!(
            settings.setting("seat_availability.cgroup_root"),
            Lookup::Value(serde_json::json!("/mnt/cgroup"))
        );
        let _ = std::fs::remove_dir_all(&global);
    }
}

#[cfg(test)]
mod relaunch_tests {
    //! Every pane here is the host double below, bound through the duty's private host seam (so the seam is no public item
    //! only a test reaches); no live pane is touched.

    use super::SeatsDuty;
    use crate::census::{Census, Kind, Row};
    use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
    use crate::wake::rebind::PaneInfo;
    use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
    use serde_json::{json, Map, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct FenceBody(mpsc::Sender<()>);
    impl fleetd_bones::clock::Body for FenceBody {
        fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
            let _ = self.0.send(());
            fleetd_bones::clock::Outcome::Unchanged
        }
    }

    fn mount_fence(bones: &fleetd_bones::Bones, name: &str) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        bones
            .project(
                name,
                2,
                fleetd_bones::clock::Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test synchronization fence".into(),
                    body: Box::new(FenceBody(tx)),
                },
            )
            .expect("mount test fence");
        rx
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    const SID: &str = "3fe7bf91-1111-4222-8333-444455556666";
    const OLD_PID: i32 = 888;
    const LEADER: i32 = 100;
    const DRAFT: &str = "half-typed owner message";
    const WAITER_PID: i32 = 999;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            Some(false)
        }
    }

    /// What the double saw, in order, and the box it holds.
    #[derive(Default)]
    struct Seen {
        /// Each act: `send <text> enter=<bool>`, `stop <handle>`, `start old_alive=<bool>`.
        events: Vec<String>,
        /// The pane's input box.
        draft: String,
        /// The host cannot place a new pane.
        refuse_place: bool,
        /// The host refuses the start itself, after the old process has ended.
        refuse_start: bool,
        /// Walk the real Orca placement (`host::orca::place`) over the settings of this global dir, else answer none.
        walk: Option<PathBuf>,
        proof: Option<Arc<ProofRunner>>,
        /// Each placement asked: (the start's project folder, the prior filing, the recorded host worktree).
        asked: Vec<(Option<String>, Option<String>, Option<String>)>,
        /// Each start the host was handed.
        starts: Vec<Start>,
        /// What the pane shows (its tail).
        screen: String,
        /// The pane the host lists in place of the live one led by the old process's leader.
        pane: Option<Pane>,
        /// The host does not answer its pane list.
        list_fails: bool,
        /// A handle Orca answers `terminal_handle_stale` for: a send to it is refused, typing nothing.
        stale: Option<String>,
        /// The handle of each send that went in.
        sent_to: Vec<String>,
        /// Each handle `send` was asked to type into, including stale refusals.
        send_attempts: Vec<String>,
        /// A send whose text holds this is refused, typing nothing (a pane that took one line and not the next).
        refuse_text: Option<String>,
        /// The exit word that ends the old process when typed with Enter (its family's; None: `/exit`).
        exit_word: Option<String>,
        /// The census a typed `fleet seat boot-brief --rearm` arms the seat's waiter in (the seat running its first turn).
        arm: Option<Arc<Mutex<Census>>>,
        /// What happens while the host places the new pane: after a relaunch's first checks, before its stop.
        at_place: Option<Box<dyn Fn() + Send>>,
        /// What the old process does last, as its pane is closed.
        at_end: Option<Box<dyn Fn() + Send>>,
        /// Optional hook run synchronously when `start` records a new pane.
        on_start: Option<Box<dyn Fn() + Send>>,
        /// Number of times `draft` was read on this host.
        draft_calls: usize,
        /// The page the exit word opens instead of ending the process (Claude Code's exit dialog): an Enter while the pane
        /// shows it ends the old process.
        dialog_on_exit: Option<String>,
        /// Screen replacement applied when `draft` is read (simulates the pane changing during presence settle).
        screen_on_draft: Option<String>,
        /// The host reads its windows as a screen and not the box (tmux, herdr).
        screen_only: bool,
        /// The pane is too narrow to read: `Fits(page)` shows `page` once it is fitted, `Stays` is narrow whatever is asked.
        narrow: Option<Narrow>,
    }

    #[derive(Clone)]
    enum Narrow {
        Fits(String),
        Stays,
    }

    #[derive(Default)]
    struct ProofRunner {
        calls: Mutex<Vec<Vec<String>>>,
        refusal: Option<&'static str>,
    }

    impl crate::host::orca::Runner for ProofRunner {
        fn run(&self, _exe: &str, args: &[&str], _cwd: Option<&str>, _cap: f64) -> Result<std::process::Output, String> {
            use std::os::unix::process::ExitStatusExt;
            assert!(matches!(args, ["worktree", "show", "--worktree", _, "--json"]), "only placement proof may reach this fixture: {args:?}");
            self.calls.lock().unwrap().push(args.iter().map(|s| (*s).to_owned()).collect());
            let reply = match self.refusal {
                Some(code) => json!({"ok": false, "error": {"code": code, "message": "fixture proof refused"}}),
                None => json!({"result": {}}),
            };
            Ok(std::process::Output { status: std::process::ExitStatus::from_raw(0), stdout: reply.to_string().into_bytes(), stderr: vec![] })
        }
    }

    /// A pane host double holding one live pane, `pane-1`, led by the old process's session leader. The old process is a
    /// fake /proc entry: the double removes it when the harness's exit lands (`exits`) or its pane is closed (`closes`).
    #[derive(Clone)]
    struct Double {
        seen: Arc<Mutex<Seen>>,
        cv: Arc<Condvar>,
        old_proc: PathBuf,
        exits: bool,
        closes: bool,
    }

    impl Double {
        /// Matches `relaunchstop::ended` (`stat_info` reads `<proc_root>/<pid>/stat`): checking
        /// `old_proc.exists()` alone raced `fs::remove_dir_all` between `unlink(stat)` and `rmdir(dir)`.
        fn old_alive(&self) -> bool {
            self.old_proc.join("stat").exists()
        }

        /// Atomically rename the fake `/proc/<pid>` directory out of `proc_root` before deleting it,
        /// so `<pid>` and `<pid>/stat` vanish together like real procfs on process reap.
        fn end_old_proc(&self) {
            let gone = self
                .old_proc
                .parent()
                .and_then(|p| p.parent())
                .unwrap_or_else(|| self.old_proc.parent().unwrap_or(self.old_proc.as_path()))
                .join(format!("ended-proc-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
            if fs::rename(&self.old_proc, &gone).is_ok() {
                let _ = fs::remove_dir_all(&gone);
            } else {
                let _ = fs::remove_dir_all(&self.old_proc);
            }
        }
    }

    /// The last `lines` rows of `screen`, as every host cuts them.
    fn last_lines(screen: &str, lines: usize) -> String {
        screen.split_inclusive('\n').skip(screen.lines().count().saturating_sub(lines)).collect()
    }

    impl PaneHost for Double {
        fn name(&self) -> &str {
            "double"
        }
        fn present(&self) -> bool {
            true
        }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            if self.seen.lock().unwrap().list_fails { return Err(HostError::unreadable("the host did not answer")); }
            let listed = self.seen.lock().unwrap().pane.clone();
            Ok(vec![listed.unwrap_or_else(|| Pane { handle: "pane-1".into(), alive: true, leader: Some(i64::from(LEADER)), ..Pane::default() })])
        }
        fn start(&self, start: &Start) -> Result<String, HostError> {
            let alive = self.old_alive();
            let mut seen = self.seen.lock().unwrap();
            if seen.refuse_start {
                seen.events.push("refused start".to_owned());
                return Err(HostError::coded("orca terminal create: fixture refused", "fixture_refused"));
            }
            seen.events.push(format!("start old_alive={alive}"));
            seen.starts.push(start.clone());
            if let Some(act) = &seen.on_start { act(); }
            self.cv.notify_all();
            Ok("pane-new".into())
        }
        fn reads_composer(&self) -> bool {
            !self.seen.lock().unwrap().screen_only
        }
        fn tail(&self, _handle: &str, lines: usize) -> Result<String, HostError> {
            Ok(last_lines(&self.seen.lock().unwrap().screen, lines))
        }
        fn tail_readable(&self, _handle: &str, lines: usize) -> Result<crate::host::Readable, HostError> {
            let mut seen = self.seen.lock().unwrap();
            let mut read = crate::host::Readable::as_is(last_lines(&seen.screen, lines));
            match seen.narrow.clone() {
                Some(Narrow::Fits(page)) => {
                    seen.events.push("fit".into());
                    (seen.narrow, seen.screen, read.screen) = (None, page.clone(), page);
                    read.fitted = Some("its pane was 13x40: fleet set it to 120x40".into());
                }
                Some(Narrow::Stays) => read.narrow = Some("its pane is too narrow to read (13 columns)".into()),
                None => {}
            }
            Ok(read)
        }
        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let mut seen = self.seen.lock().unwrap();
            seen.send_attempts.push(handle.to_owned());
            if seen.stale.as_deref() == Some(handle) {
                return Err(HostError::coded("orca terminal send: terminal_handle_stale", "terminal_handle_stale"));
            }
            if seen.refuse_text.as_deref().is_some_and(|t| text.contains(t)) {
                return Err(HostError::coded("orca terminal send: fixture refused", "fixture_refused"));
            }
            seen.sent_to.push(handle.to_owned());
            seen.events.push(format!("send {text:?} enter={enter}"));
            if text.contains("boot-brief --rearm") {
                if let Some(census) = &seen.arm { census.lock().unwrap().waiters.insert("me".into(), vec![WAITER_PID]); }
            }
            if text.chars().all(|c| c == '\u{7f}') {
                let keep = seen.draft.chars().count().saturating_sub(text.chars().count());
                seen.draft = seen.draft.chars().take(keep).collect();
            } else if text == "\u{15}" {
                seen.draft.clear();
            } else if text == "\r" && seen.dialog_on_exit.as_ref().is_some_and(|page| *page == seen.screen) {
                if let Some(act) = &seen.at_end { act(); }
                self.end_old_proc();
                seen.screen.clear();
            } else if text == "\u{1b}" || text == "\r" {
            } else if enter && seen.dialog_on_exit.is_some() && text == seen.exit_word.as_deref().unwrap_or("/exit") {
                seen.screen = seen.dialog_on_exit.clone().unwrap_or_default();
                seen.draft.clear();
            } else if enter {
                if self.exits && text == seen.exit_word.as_deref().unwrap_or("/exit") {
                    self.end_old_proc();
                }
                seen.draft.clear();
            } else {
                seen.draft.push_str(text);
            }
            self.cv.notify_all();
            Ok(())
        }
        fn stop(&self, handle: &str) -> Result<(), HostError> {
            self.seen.lock().unwrap().events.push(format!("stop {handle}"));
            if self.closes {
                if let Some(act) = &self.seen.lock().unwrap().at_end { act(); }
                self.end_old_proc();
            }
            self.cv.notify_all();
            Ok(())
        }
        fn place(&self, start: &Start, prior: Option<&str>, recorded: Option<&str>) -> Result<Option<String>, HostError> {
            let mut seen = self.seen.lock().unwrap();
            if let Some(act) = &seen.at_place { act(); }
            if seen.refuse_place {
                return Err(HostError::coded("orca terminal create: no worktree Orca knows holds the seat's folder", "selector_not_found"));
            }
            seen.asked.push((start.folder.clone(), prior.map(str::to_owned), recorded.map(str::to_owned)));
            let Some(global) = seen.walk.clone() else { return Ok(None) };
            let proof = seen.proof.clone().unwrap_or_else(|| Arc::new(ProofRunner::default()));
            let orca = crate::host::orca::Orca::new_with_runner(&super::DutyHostSettings { global: &global, state_root: &global }, Some(proof))?;
            crate::host::orca::place(&orca, start, prior, recorded)
        }
        fn draft(&self, _handle: &str) -> Option<Draft> {
            let mut seen = self.seen.lock().unwrap();
            seen.draft_calls += 1;
            if let Some(next) = seen.screen_on_draft.take() {
                seen.screen = next;
            }
            Some(Ok((seen.draft.clone(), DraftState::String)))
        }
    }

    struct Env {
        root: PathBuf,
        duty: SeatsDuty,
        host: Double,
        /// The process census the duty reads, shared so a test can end the seat's process.
        census: Arc<Mutex<Census>>,
        /// The live pane list the duty's rebind reads (empty unless a test names one).
        panes: Arc<Mutex<Vec<PaneInfo>>>,
    }

    // danger: refusal: the duty rejects a catalogued Antigravity session or sends its next open down a Claude fork.
    #[test]
    fn expert_registration_uses_the_catalog_harness_but_retirement_stays_claude() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new("expert-catalog", "", false, false, json!({}));
        let global = env.root.join("_global");
        let cv = env.root.join("cv");
        let catalog = json!([
            {"id":"abcdef-agy", "harness":"antigravity"}, {"id":"abcdef-other", "harness":"other"},
            {"id":"orphan-full", "harness":"agy"}, {"id":"native-full", "harness":"claude"},
            {"id":"legacy-full"}, {"id":"broken-full", "harness":42}
        ]);
        fs::write(&cv, format!("#!/bin/sh\n[ \"$1 $2\" = '--frozen ls' ] || exit 2\nprintf '%s\\n' '{catalog}'\n")).unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = global.join("settings.json");
        let mut knobs: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        knobs["sessions.cv_exe"] = json!(cv);
        fs::write(settings, knobs.to_string()).unwrap();
        let seats = global.join("fleetd-front/seats");
        fs::write(seats.join("agy.json"), json!({"seat":"agy", "session":"abcdef-agy", "harness":"vendor-cli", "cli":"agy"}).to_string()).unwrap();
        fs::write(seats.join("native.json"), json!({"seat":"native", "session":"native-full", "harness":"claude-native"}).to_string()).unwrap();
        let register = |sid| env.words(&["session", "experts", "--register", sid, "--domain", "fleet"]);
        for sid in ["abcdef-agy", "orphan", "native"] {
            let (rc, text) = register(sid);
            assert_eq!(rc, 0, "{text}");
        }
        for sid in ["abcdef", "abcde", "abcdef-other", "broken"] { assert_ne!(register(sid).0, 0, "{sid}"); }
        let table = crate::experts::read(&global).unwrap();
        assert_eq!(table.len(), 3);
        for sid in ["abcdef-agy", "orphan-full"] {
            assert_eq!(table[sid]["harness"], "antigravity");
            assert!(crate::experts::is_agy_row(table[sid].as_object().unwrap()));
        }
        assert_eq!(table["native-full"]["harness"], "claude");
        let retire = |to| env.words(&["session", "experts", "--retire", "native", "--to", to]);
        assert_ne!(retire("orphan").0, 0);
        assert!(crate::experts::read(&global).unwrap()["native-full"].get("retired").is_none());
        let (rc, text) = retire("legacy");
        assert_eq!(rc, 0, "{text}");
        assert_eq!(crate::experts::read(&global).unwrap()["native-full"]["successor"], "legacy-full");
    }

    impl Env {
        /// A devin seat `me` whose old process (pid 888, leader 100) runs in `pane-1`, with `draft` in its box.
        fn new(tag: &str, draft: &str, exits: bool, closes: bool, settings: Value) -> Env {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("current-d2-relstop-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let global = root.join("_global");
            let state_root = global.join("fleetd-front");
            let proc_root = root.join("proc");
            let work = root.join("repo");
            for dir in [state_root.join("seats"), global.join(".state/seat-rest"), proc_root.clone(), work.clone()] {
                fs::create_dir_all(dir).unwrap();
            }
            let mut map = json!({
                "seats.relaunch_now_settle_s": 0, "seats.presence_settle_s": 0.1,
                "seats.pane_cpu_quota_pct": [],
                "compaction.fold_receipt_wait_s": 25
            });
            for (k, v) in settings.as_object().unwrap() {
                map[k] = v.clone();
            }
            fs::write(global.join("settings.json"), serde_json::to_vec(&map).unwrap()).unwrap();
            let seat = json!({"seat": "me", "harness": "vendor-cli", "cli": "devin", "pane_host": "double", "handle": "pane-1",
                              "worktree": work.to_string_lossy(), "session": SID, "agent_cmd": "devin",
                              "config_home": root.join("devin-cli/config").to_string_lossy()});
            fs::write(state_root.join("seats/me.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
            let old_proc = proc_root.join(OLD_PID.to_string());
            fs::create_dir_all(&old_proc).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["50".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(old_proc.join("stat"), format!("{OLD_PID} (devin) {}", stat.join(" "))).unwrap();
            let mut census = Census::default();
            census.rows.push(Row {
                pid: OLD_PID, ppid: LEADER, starttime: 50, comm: "devin".into(), kind: Kind::Vendor, cli: "vendor",
                seat: Some("me".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-1".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("me".into(), vec![OLD_PID]);
            let host = Double { seen: Arc::new(Mutex::new(Seen { draft: draft.to_owned(), ..Seen::default() })), cv: Arc::new(Condvar::new()), old_proc, exits, closes };
            let built = host.clone();
            let census = Arc::new(Mutex::new(census));
            let read = Arc::clone(&census);
            let panes: Arc<Mutex<Vec<PaneInfo>>> = Arc::new(Mutex::new(Vec::new()));
            let listed = Arc::clone(&panes);
            let mut duty = SeatsDuty::new(&global, &state_root, None)
                .with_runtime(proc_root, Arc::new(move |_| read.lock().unwrap().clone()), Arc::new(move || Ok(listed.lock().unwrap().clone())));
            duty.timings = super::DutyTimings {
                start_confirm_s: Some(0.0),
                pane_busy_s: None,
                relaunch_draft_wait_s: Some(0.5),
                relaunch_now_exit_s: Some(1.0),
                relaunch_now_look_s: Some(0.1),
                wall_continue_retry_s: None,
                ..Default::default()
            };
            duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
            Env { root, duty, host, census, panes }
        }

        fn relaunch(&self, words: &[&str]) -> (i64, String) {
            let mut all = vec!["seat", "relaunch", "me"];
            all.extend_from_slice(words);
            self.words(&all)
        }

        fn words(&self, all: &[&str]) -> (i64, String) {
            self.words_from(all, None)
        }

        fn words_from(&self, all: &[&str], cwd: Option<&str>) -> (i64, String) {
            self.words_by(all, cwd, Duration::from_secs(60))
        }

        /// The words asked as a call whose deadline is `within` from now (the front's handler deadline).
        fn words_by(&self, all: &[&str], cwd: Option<&str>, within: Duration) -> (i64, String) {
            self.words_as(&json!({"name": "lead", "capabilities": ["seats.manage"]}), all, cwd, within)
        }

        /// The words asked by `caller` (a proved name and its capabilities).
        fn words_as(&self, caller: &Value, all: &[&str], cwd: Option<&str>, within: Duration) -> (i64, String) {
            let mut req = json!({"op": WORDS_OP, "words": all});
            if let Some(path) = cwd { req["cwd"] = json!(path); }
            let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(caller), roster: &NoRoster,
                              deadline: Instant::now() + within };
            let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
            let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
                .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            (ans["rc"].as_i64().unwrap_or(-1), text)
        }

        fn events(&self) -> Vec<String> {
            self.host.seen.lock().unwrap().events.clone()
        }

        fn wait_seen(&self, timeout: Duration, mut pred: impl FnMut(&Seen) -> bool) -> bool {
            let (guard, _) = self
                .host
                .cv
                .wait_timeout_while(self.host.seen.lock().unwrap(), timeout, |s| !pred(s))
                .unwrap();
            pred(&guard)
        }

        /// Any `fleet seat ...` call on this estate, as the lead.
        fn seat(&self, words: &[&str]) -> (i64, String) {
            let mut all = vec!["seat"];
            all.extend_from_slice(words);
            let req = json!({"op": WORDS_OP, "words": all});
            let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
            let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster,
                              deadline: Instant::now() + Duration::from_secs(60) };
            let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
            let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
                .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            (ans["rc"].as_i64().unwrap_or(-1), text)
        }

        fn draft(&self) -> String {
            self.host.seen.lock().unwrap().draft.clone()
        }

        fn old_alive(&self) -> bool {
            self.host.old_alive()
        }

        fn end_old_proc(&self) {
            self.host.end_old_proc();
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn index(events: &[String], want: &str) -> Option<usize> {
        events.iter().position(|e| e.starts_with(want))
    }

    // danger: lost-data: a person's half line must not leave the composer with the automatic Enter.
    #[test]
    fn go_on_never_submits_a_persons_draft_after_escape() {
        #[derive(Clone, Default)]
        struct BoxHost {
            freeze: Arc<Mutex<Option<PathBuf>>>,
            reads: Arc<Mutex<std::collections::VecDeque<Option<Draft>>>>,
            sent: Arc<Mutex<Vec<(String, bool)>>>,
        }
        impl PaneHost for BoxHost {
            fn name(&self) -> &str { "double" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
            fn start(&self, _: &Start) -> Result<String, HostError> { unreachable!() }
            fn stop(&self, _: &str) -> Result<(), HostError> { unreachable!() }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { unreachable!() }
            fn draft(&self, _: &str) -> Option<Draft> {
                if let Some(path) = self.freeze.lock().unwrap().take() {
                    fs::write(path, json!({"seat":"me", "handle":"pane-1", "frozen":true}).to_string()).unwrap();
                }
                self.reads.lock().unwrap().pop_front().unwrap()
            }
            fn send(&self, _: &str, line: &str, enter: bool) -> Result<(), HostError> {
                self.sent.lock().unwrap().push((line.into(), enter));
                Ok(())
            }
        }
        let mut env = Env::new("go-on", "", false, false, json!({}));
        let host = BoxHost::default();
        let built = host.clone();
        env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()))));
        let text = |s: &str| Some(Ok((s.to_owned(), DraftState::String)));
        let empty = || text("");
        for reads in [
            [empty(), text("please also"), empty()],
            [text("please also"), empty(), empty()],
            [empty(), empty(), text(" ")],
            [empty(), None, empty()],
            [Some(Ok((String::new(), DraftState::Unknown))), empty(), empty()],
            [empty(), empty(), Some(Err(HostError::unreadable("lost pane")))],
        ] {
            *host.reads.lock().unwrap() = reads.clone().into();
            let told = env.duty.tell_go_on("me");
            assert!(host.sent.lock().unwrap().is_empty(), "sent over {reads:?}");
            assert_eq!(told, Ok(false));
        }
        *host.reads.lock().unwrap() = [empty(), empty(), empty()].into();
        assert_eq!(env.duty.tell_go_on("me"), Ok(true));
        let sent = host.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let (line, enter) = &sent[0];
        assert!(*enter, "the line is submitted with its Enter");
        assert!(line.starts_with(crate::foldresume::CONTINUE_LINE), "the continue line heads it: {line}");
        // This seat runs vendor-cli, whose wait fleet's hook does not hold, so its own wait words stand behind the head.
        assert!(line.contains("fleet chat wait"), "a seat the hook does not wait for keeps its wait words: {line}");
        // A hold arriving during the presence window stops the line, and next time stops even the first read.
        *host.freeze.lock().unwrap() = Some(env.duty.state_root.join("seats/me.json"));
        *host.reads.lock().unwrap() = [empty(), empty(), empty()].into();
        assert_eq!(env.duty.tell_go_on("me"), Ok(false));
        host.reads.lock().unwrap().clear();
        assert_eq!(env.duty.tell_go_on("me"), Ok(false));
        assert_eq!(host.sent.lock().unwrap().len(), 1);
    }

    mod namesake_tests;
    mod pending_move_tests;
    mod move_link_tests;
    mod helper_door_tests;
    mod unread_fact_tests;
    mod desk_release_tests;
    mod promised_restart_tests;
    mod opening_tests;
    mod lead_acts_tests;
    mod said_before_tests;
    mod alone_cure_tests;
    mod signin_boot_tests;

    // The hub-drain drill resumes a stopped seat from a different project's checkout.
    fn stopped(tag: &str) -> Env {
        let env = Env::new(tag, "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        env
    }

    #[test]
    fn a_test_start_marks_and_an_ended_test_does_not_start() {
        let env = stopped("test-mark");
        let seat_path = env.root.join("_global/fleetd-front/seats/me.json");
        let marked = |until: f64| json!({"seat": "me", "harness": "vendor-cli", "cli": "devin", "pane_host": "double",
            "worktree": env.root.join("repo").to_string_lossy(), "session": SID,
            "test": {"for": "stand-in for task/24738", "until": until}});
        // --test without its end, and the end's companions without --test, refuse before anything runs.
        let (rc, text) = env.seat(&["start", "me", "--test"]);
        assert_eq!(rc, 2, "{text}");
        assert!(text.contains("--test-until"), "{text}");
        let (rc, text) = env.seat(&["start", "me", "--test-until", "1h"]);
        assert_eq!(rc, 2, "{text}");
        assert!(text.contains("ride --test"), "{text}");
        // No other start verb mints a mark.
        let (rc, text) = env.seat(&["relaunch", "me", "--test"]);
        assert_eq!(rc, 2, "{text}");
        assert!(text.contains("not a flag it takes"), "{text}");
        // A good --test ask passes the mark's own checks: the dry run's plan carries the first turn,
        // which says the seat is a TEST seat for what, when it ends, and to stop itself then.
        let (rc, text) = env.seat(&["start", "me", "--test", "--test-until", "1h", "--test-for", "stand-in for task/24738", "--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("TEST seat for stand-in for task/24738"), "{text}");
        assert!(text.contains("fleet seat stop me"), "{text}");
        // A record whose test end passed refuses start, resume and relaunch alike.
        fs::write(&seat_path, serde_json::to_vec(&marked(1000000000.0)).unwrap()).unwrap();
        for words in [&["start", "me"][..], &["resume", "me"][..], &["relaunch", "me"][..]] {
            let (rc, text) = env.seat(words);
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains("test ended at"), "{words:?}: {text}");
            assert!(text.contains("fleet seat set me --test none --because WHY"), "{words:?}: {text}");
            assert!(text.contains("fleet seat start me --test --test-until T"), "{words:?}: {text}");
        }
        // An agent that proved itself keeps working: the mark comes off and its next start goes, under no TEST.
        let (rc, text) = env.seat(&["set", "me", "--test", "none", "--because", "it proved itself"]);
        assert_eq!(rc, 0, "{text}");
        let (rc, text) = env.seat(&["start", "me", "--dry-run"]);
        assert!(rc == 0 && !text.contains("TEST"), "{rc} {text}");
        let (rc, text) = env.seat(&["start", "me"]);
        assert_eq!(rc, 0, "{text}");
    }

    #[test]
    fn an_archived_seat_refuses_its_start_before_anything_is_started() {
        let env = stopped("archived-start");
        let (rc, text) = env.seat(&["start", "me"]);
        assert_eq!(rc, 0, "control: a seat that is not archived starts: {text}");
        assert!(env.host.seen.lock().unwrap().starts.iter().any(|s| s.seat == "me"), "control: the pane host was asked to start it: {:?}", env.events());
        let global = env.duty.global();
        crate::record::archive_mark(global, "me", "test seat until passed", "fleet-console", "auto-archive", crate::record::now_epoch()).expect("archive");
        // A start asked again refuses in its own words, and starts nothing: the pane host is not asked.
        env.host.seen.lock().unwrap().starts.clear();
        let (rc, text) = env.seat(&["start", "me"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("REFUSED") && text.contains("is archived") && text.contains("No session was started"), "{text}");
        assert!(env.host.seen.lock().unwrap().starts.is_empty(), "an archived seat must not reach the pane host: {:?}", env.events());
        // Ended by the owner: it starts again (the archive is what refused, not the seat).
        crate::record::archive_end(global, "me", "owner", "owner", Some("unarchived"), crate::record::now_epoch()).expect("unarchive");
        let (rc, text) = env.seat(&["start", "me"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.host.seen.lock().unwrap().starts.iter().any(|s| s.seat == "me"), "unarchived: {:?}", env.events());
    }

    #[test]
    fn a_start_whose_process_a_live_look_bound_first_is_recorded_and_told_as_started() {
        for words in [&["start", "me"][..], &["relaunch", "me", "--no-drain"][..]] {
            let mut env = stopped("bound-between");
            let dir = env.root.join("proc/999");
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("999 (devin) {}", stat.join(" "))).unwrap();
            let mut live = Census::default();
            live.rows.push(Row {
                pid: 999, ppid: LEADER, starttime: 77, comm: "devin".into(), kind: Kind::Vendor, cli: "vendor",
                seat: Some("me".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            live.by_seat.insert("me".into(), vec![999]);
            // The start's own look comes too early and sees nothing; the live look binds the process before the start writes.
            let (register, proc_root, seen, looks) = (env.duty.register(), env.duty.proc_root.clone(), Arc::clone(&env.host.seen), std::sync::atomic::AtomicUsize::new(0));
            env.duty.census_fn = Some(Arc::new(move |_| {
                if seen.lock().unwrap().starts.is_empty() { return Census::default(); }
                if looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 { return live.clone(); }
                crate::wake::rebind::refresh_process(&register, "me", &live, &proc_root).unwrap();
                assert_eq!(register.get_map("me").unwrap().unwrap().get("session_pid"), Some(&json!(999)), "the live look binds it first");
                Census::default()
            }));
            let (rc, text) = env.seat(words);
            assert!(rc == 0 && !text.contains("did not"), "{words:?}: {rc} {text}");
            let rec = env.duty.register().get_map("me").unwrap().unwrap();
            assert_eq!((rec.get("session_pid"), rec.get("handle"), rec.get("started_by")), (Some(&json!(999)), Some(&json!("pane-new")), Some(&json!(words[0]))), "{rec:?}");
        }
    }

    /// THE MCP LAUNCH PROJECTION RIDES EVERY PANE START.
    #[test]
    fn resume_and_relaunch_of_a_claude_seat_carry_the_standard_mcp_set_and_its_own_key() {
        use std::os::unix::fs::PermissionsExt;
        let mut env = Env::new("mcp-proj", "", false, true, json!({}));
        env.duty.timings.start_confirm_s = Some(20.0);
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        fs::create_dir_all(&cfg).unwrap();
        let signed_in = |home: &std::path::Path, email: &str| fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": email},
            "projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let standard = global.join("mcp").join("standard.json");
        fs::create_dir_all(standard.parent().unwrap()).unwrap();
        fs::write(&standard, json!({"mcpServers": {"agent-service": {"type": "http", "url": "https://agentmint.invalid/mcp", "headers": {"Authorization": "shared-synthetic-header"}}}}).to_string()).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["mcp.standard_inventory"] = json!(standard.to_string_lossy());
        settings["mcp.seat_header_server"] = json!("agent-service");
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let key_dir = global.join("seats").join("cl");
        fs::create_dir_all(&key_dir).unwrap();
        fs::write(key_dir.join("agent-mcp-key"), b"synthetic-seat-key\n").unwrap();
        fs::set_permissions(key_dir.join("agent-mcp-key"), fs::Permissions::from_mode(0o600)).unwrap();
        let seat = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "worktree": work.to_string_lossy(),
                          "config_home": cfg.to_string_lossy(), "session": SID});
        fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
        let published = global.join(crate::projection::LAUNCHES_DIR).join("cl").join("servers.json");
        // The harness the start makes: one claude process in the new pane, on the seat's session, born as /proc says.
        let proc_dir = env.root.join("proc").join("999");
        fs::create_dir_all(&proc_dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(proc_dir.join("stat"), format!("999 (claude) {}", stat.join(" "))).unwrap();
        let mut census = Census::default();
        census.rows.push(Row {
            pid: 999, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert("cl".into(), vec![999]);
        census.rows[0].home = Some(cfg.to_string_lossy().into_owned());
        // A live-set pass stamps the process before the start does, or only after; and the account may not read as it starts.
        let doors = [(&["seat", "resume", "cl", "--no-first-turn"][..], "resume"), (&["seat", "relaunch", "cl", "--no-drain", "--no-first-turn"][..], "relaunch")];
        for ((words, by), (live_first, reads)) in doors.into_iter().flat_map(|door| [(false, true), (true, true), (true, false)].map(|order| (door, order))) {
            let _ = fs::remove_file(&published);
            signed_in(&cfg, if reads { "first@example.org" } else { "" });
            fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
            // Before the start no process runs (a resume and a relaunch of a gone seat); the start's census then finds it.
            *env.census.lock().unwrap() = Census::default();
            let census_after = census.clone();
            let shared = Arc::clone(&env.census);
            // WHILE THE START FINISHES the seat is rehomed and the home it runs on signs in anew: neither is what it started on.
            let (register, proc_root) = (env.duty.register(), env.duty.proc_root.clone());
            let (record, old_home, new_home) = (global.join("fleetd-front/seats/cl.json"), cfg.clone(), env.root.join("cfg-next"));
            fs::create_dir_all(&new_home).unwrap();
            signed_in(&new_home, "next@example.org");
            env.host.seen.lock().unwrap().on_start = Some(Box::new(move || {
                *shared.lock().unwrap() = census_after.clone();
                let mut moved: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
                moved["config_home"] = json!(new_home.to_string_lossy());
                fs::write(&record, moved.to_string()).unwrap();
                fs::write(old_home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "later@example.org"}}).to_string()).unwrap();
                if live_first {
                    crate::wake::rebind::refresh_process(&register, "cl", &census_after, &proc_root).unwrap();
                    let live: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
                    assert_eq!(live[crate::rehome::RAN_FIELD]["account"], json!(crate::rehome::measured_key("later@example.org")), "the live look infers it first: {live}");
                }
            }));
            let (rc, text) = env.words(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            let rec = env.duty.register().get_map("cl").unwrap().unwrap();
            assert_eq!(rec.get("session_pid"), Some(&json!(999)), "{words:?}: the proven harness is published: {rec:?}");
            assert_eq!(rec.get("session_pid_identity"), Some(&json!("proc:77")), "{words:?}: {rec:?}");
            assert_eq!(rec.get("session"), Some(&json!(SID)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("started_by"), Some(&json!(by)), "{words:?}: {rec:?}");
            assert_eq!(rec["config_home"], json!(env.root.join("cfg-next").to_string_lossy()), "{words:?}: the rehome stands: {rec:?}");
            crate::wake::rebind::refresh_process(&env.duty.register(), "cl", &census, &env.duty.proc_root).unwrap();
            let after = env.duty.register().get_map("cl").unwrap().unwrap();
            let on = reads.then(|| crate::rehome::measured_key("first@example.org"));
            for ran in [&rec[crate::rehome::RAN_FIELD], &after[crate::rehome::RAN_FIELD]] {
                assert_eq!((&ran["home"], &ran["account"]), (&json!(cfg.to_string_lossy()), &json!(on)),
                           "{words:?} live_first={live_first}: it ran on the home and account it was started on, or on one not known: {ran}");
            }
            let line = env.host.seen.lock().unwrap().starts.last().unwrap().line.clone();
            let tail = format!(" --strict-mcp-config --mcp-config {}", crate::recipe::quote(&published.to_string_lossy()));
            assert!(line.ends_with(&tail), "{words:?}: the pane line ends with the projection: {line}");
            assert!(!line.contains("synthetic-seat-key"), "{words:?}: the seat key never rides the line: {line}");
            let doc: Value = serde_json::from_slice(&fs::read(&published).unwrap()).unwrap();
            let key = "synthetic-seat-key";
            assert_eq!(doc["mcpServers"]["agent-service"]["headers"]["Authorization"], json!(format!("Bearer {key}")), "{words:?}");
            assert_eq!(fs::metadata(&published).unwrap().permissions().mode() & 0o777, 0o600, "{words:?}");
            env.host.seen.lock().unwrap().starts.clear();
        }
    }

    /// EVERY HARNESS'S START PUBLISHES WHO IT IS.
    #[test]
    fn vendor_and_pi_starts_publish_their_session_started_by_and_team_role() {
        let mut env = Env::new("vendor-publish", "", false, true, json!({}));
        env.duty.timings.start_confirm_s = Some(0.2);
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let global = env.root.join("_global");
        fs::write(global.join("registry.json"), json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": "/x/alpha"}}}).to_string()).unwrap();
        fs::write(global.join("registry-authored.json"), json!({"version": 1, "projects": {"alpha": {"path": "/x/alpha", "team": {"v": 1, "members": [
            {"seat": "me", "family": "devin", "role": "builder"}, {"seat": "pq", "family": "pi", "role": "reviewer"}]}}}}).to_string()).unwrap();
        let seats = global.join("fleetd-front/seats");
        let mut me: Value = serde_json::from_slice(&fs::read(seats.join("me.json")).unwrap()).unwrap();
        me["project"] = json!("alpha");
        fs::write(seats.join("me.json"), me.to_string()).unwrap();
        let (cfg, run, work) = (env.root.join("pi-cfg"), env.root.join("pi-run"), env.root.join("repo"));
        fs::create_dir_all(run.join("session")).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::write(run.join("session/session.jsonl"), format!("{}\n", json!({"type": "session", "id": "pi-sess-1"}))).unwrap();
        let cmd = format!("python3 /opt/pi-local/pi_local.py seat --config-dir {} recipe.json {}", cfg.display(), run.display());
        fs::write(seats.join("pq.json"), json!({"seat": "pq", "harness": "vendor-cli", "agent_cmd": cmd, "config_home": cfg.to_string_lossy(),
            "pane_host": "double", "worktree": work.to_string_lossy(), "project": "alpha"}).to_string()).unwrap();
        for (words, seat, by, session, role) in [
            (&["seat", "resume", "me", "--no-first-turn"][..], "me", "resume", SID, "builder"),
            (&["seat", "relaunch", "me", "--no-drain", "--no-first-turn"][..], "me", "relaunch", SID, "builder"),
            (&["seat", "relaunch", "pq", "--no-drain", "--no-first-turn"][..], "pq", "relaunch", "pi-sess-1", "reviewer"),
        ] {
            *env.census.lock().unwrap() = Census::default();
            let (rc, text) = env.words(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            let rec = env.duty.register().get_map(seat).unwrap().unwrap();
            assert_eq!(rec.get("started_by"), Some(&json!(by)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("session"), Some(&json!(session)), "{words:?}: {rec:?}");
            assert_eq!(rec.get("role"), Some(&json!(role)), "{words:?}: {rec:?}");
        }
    }

    /// THE RECORD FOLLOWS THE PROCESS.
    #[test]
    fn a_dead_recorded_pid_reads_the_live_process_after_one_pass_and_a_gone_one_clears() {
        let env = Env::new("refresh-pid", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (cfg, work) = (env.root.join("cfg-r"), env.root.join("repo"));
        fs::create_dir_all(&cfg).unwrap();
        let seats = global.join("fleetd-front/seats");
        for (seat, home) in [("me", None), ("cl2", Some(&cfg))] {
            let path = seats.join(format!("{seat}.json"));
            let mut doc: Value = if path.exists() { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() }
                else { json!({"seat": seat, "harness": "claude-native", "worktree": work.to_string_lossy(), "pane_host": "double"}) };
            if let Some(h) = home { doc["config_home"] = json!(h.to_string_lossy()); }
            doc["session_pid"] = json!(4242);
            doc["session_pid_identity"] = json!("proc:1");
            fs::write(&path, doc.to_string()).unwrap();
        }
        let proc_of = |pid: i32, start: u64| {
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend([start.to_string(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        };
        proc_of(999, 77);
        proc_of(998, 78);
        let row = |pid: i32, start: u64, seat: Option<&str>, home: Option<String>, cwd: Option<String>, session: &str| Row {
            pid, ppid: LEADER, starttime: start, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: seat.map(str::to_owned), home, session: Some(session.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd, pane: None, leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let mut census = Census::default();
        census.rows.push(row(999, 77, Some("me"), None, None, SID));
        census.rows.push(row(998, 78, None, Some(cfg.to_string_lossy().into()), Some(work.to_string_lossy().into()), "cl2-sess"));
        let said = env.duty.refresh_processes(&census, &Default::default());
        assert!(said.contains("2 bound"), "{said}");
        let me = env.duty.register().get_map("me").unwrap().unwrap();
        assert_eq!((me.get("session_pid"), me.get("session_pid_identity")), (Some(&json!(999)), Some(&json!("proc:77"))), "by its environ's seat: {me:?}");
        let cl2 = env.duty.register().get_map("cl2").unwrap().unwrap();
        assert_eq!(cl2.get("session_pid"), Some(&json!(998)), "by its config home and worktree: {cl2:?}");
        assert_eq!(cl2.get("session"), Some(&json!("cl2-sess")), "the live process's session: {cl2:?}");
        // A second pass changes nothing; a complete census with no process clears the pair and keeps the session.
        assert!(env.duty.refresh_processes(&census, &Default::default()).contains("0 bound, 0 cleared"));
        fs::remove_dir_all(env.root.join("proc/999")).unwrap();
        fs::remove_dir_all(env.root.join("proc/998")).unwrap();
        let said = env.duty.refresh_processes(&Census::default(), &Default::default());
        assert!(said.contains("2 cleared"), "{said}");
        let me = env.duty.register().get_map("me").unwrap().unwrap();
        assert!(me.get("session_pid").is_some_and(Value::is_null), "{me:?}");
        assert_eq!(me.get("session"), Some(&json!(SID)), "the session stays for a resume: {me:?}");
    }

    #[test]
    fn drain_recipe_and_resume_use_the_seats_worktree_unless_overridden() {
        let env = stopped("drain-cwd");
        let work = env.root.join("repo");
        let recipe = |args: &[&str]| {
            let (rc, text) = env.words_from(args, Some("/"));
            assert_eq!(rc, 0, "{text}");
            serde_json::from_str::<Value>(&text).unwrap()["cwd"].clone()
        };
        let planned = recipe(&["seat", "recipe", "me", "--json"]);
        assert_eq!(recipe(&["seat", "recipe", "me", "--json", "--cwd", "/tmp"]), json!("/tmp"));
        let (rc, text) = env.words_from(&["seat", "resume", "me", "--no-first-turn"], Some("/"));
        assert_eq!(rc, 0, "{text}");
        let actual = env.host.seen.lock().unwrap().starts[0].cwd.clone();
        assert_eq!((planned, json!(actual)), (json!(work), json!(work)));
        env.duty.register().update_map("me", |rec| { rec.remove("worktree"); true }).unwrap();
        assert_eq!(recipe(&["seat", "recipe", "me", "--json"]), json!("/"));
    }

    /// G4 POWER-CUT DRILL: `fleet seat supervise --boot --apply` brings a seat back from its record with no hand step.
    /// The pass resumes a Crashed member through `fleet seat resume` (it answered "no pane host bound" before), and a
    /// fresh chat beat does not hold it Unknown once the record's own process is proven gone (it read "seen in chat 149
    /// s ago, so it is not called dead" and the pass skipped it).
    #[test]
    fn supervise_boot_apply_resumes_a_power_cut_seat_from_its_record() {
        for (tag, beat, unread, manual) in [
            ("boot-cut", false, false, ""), ("boot-cut-beat", true, false, ""), ("boot-cut-unread", true, true, ""),
            ("boot-cut-reused", true, false, ""),
            ("boot-manual-supervise", true, false, "supervise"), ("boot-manual-resident", true, false, "resident"),
        ] {
            let settings = if manual.is_empty() { json!({}) } else {
                json!({"seats.boot_resume_mode":"manual", "fleet_wake.boot_settle_s":0, "bones.seat_wake.look_s":1})
            };
            let mut env = Env::new(tag, "", false, true, settings);
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            if unread {
                fs::create_dir_all(&env.host.old_proc).unwrap();
                fs::write(env.host.old_proc.join("stat"), "garbage without its comm").unwrap();
            }
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            let transcript = transcripts.join(format!("{SID}.jsonl"));
            fs::write(&transcript, "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            if tag == "boot-cut-reused" {
                // The old PID now belongs to a transcript reader, not the recorded harness incarnation.
                let fd = env.host.old_proc.join("fd");
                fs::create_dir_all(&fd).unwrap();
                let mut stat = vec!["S".to_owned(), "1".to_owned()];
                stat.extend((0..17).map(|_| "0".to_owned()));
                stat.extend(["80".to_owned(), "0".to_owned()]);
                fs::write(env.host.old_proc.join("stat"), format!("{OLD_PID} (reader) {}", stat.join(" "))).unwrap();
                std::os::unix::fs::symlink(&transcript, fd.join("3")).unwrap();
            }
            // The killed harness: its record still names pid OLD_PID born as proc:50, but that incarnation has ended.
            let seat = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "handle": "pane-1", "worktree": work.to_string_lossy(),
                              "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&seat).unwrap()).unwrap();
            // The pre-cut live set names it, so its absence reads Crashed (expected), not Asleep.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"cl": {"session": SID, "via": "live"}}}).to_string()).unwrap();
            if beat {
                let chat = env.root.join("chat");
                let seen = chat.join("state").join("seen");
                fs::create_dir_all(&seen).unwrap();
                fs::write(seen.join(format!(".seen.{}", crate::gather::seat_key("cl"))), "").unwrap();
                env.duty.chat_dir = Some(chat);
            }
            // The start's harness: one claude process in the new pane on the seat's session, seen once a start was made.
            let proc_dir = env.root.join("proc").join("999");
            fs::create_dir_all(&proc_dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(proc_dir.join("stat"), format!("999 (claude) {}", stat.join(" "))).unwrap();
            let mut live = Census::default();
            live.rows.push(Row {
                pid: 999, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            live.by_seat.insert("cl".into(), vec![999]);
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| if seen.lock().unwrap().starts.is_empty() { Census::default() } else { live.clone() }));
            if manual == "resident" {
                let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
                let bones = fleetd_bones::Bones::start(&global).unwrap();
                crate::waketick::mount(&bones, duty).unwrap();
                let frx = mount_fence(&bones, "boot-manual-fence");
                let words = ["q".to_owned(), crate::waketick::PROJECTION.to_owned()];
                let deadline = Instant::now() + Duration::from_secs(10);
                let text = loop {
                    let text = bones.cli(&words).lines.join("\n");
                    if text.contains("manual boot return") || Instant::now() >= deadline { break text; }
                    let _ = bones.ask("q:boot-manual-fence");
                    let _ = frx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                };
                bones.stop();
                assert!(text.contains("seat cl Planned") && text.contains("fleet seat resume <seat>"), "{tag}: {text}");
                assert!(env.host.seen.lock().unwrap().starts.is_empty(), "manual resident started a seat");
                continue;
            }
            let (rc, text) = env.seat(&["supervise", "--boot", "--apply", "cl"]);
            assert_eq!(rc, 0, "{text}");
            if manual == "supervise" {
                assert!(text.contains("cl: Planned") && text.contains("fleet seat resume <seat>"), "{tag}: {text}");
                let (rc, again) = env.seat(&["supervise", "--boot", "--apply", "cl"]);
                assert!(rc == 0 && !again.contains("cl: Planned"), "manual boot listed the seat twice: {again}");
                assert!(env.host.seen.lock().unwrap().starts.is_empty(), "manual supervise started a seat");
                continue;
            }
            if unread {
                assert!(env.host.seen.lock().unwrap().starts.is_empty() && text.contains("cl: Unknown"), "{tag}: an unread stat started it: {text}");
                continue;
            }
            assert_eq!(env.host.seen.lock().unwrap().starts.len(), 1, "{tag}: the pass started nothing: {text}");
            assert!(text.contains("cl: Resumed"), "{tag}: {text}");
        }
    }

    /// G4 POWER CUT, UNATTENDED: three seats of three types (claude-native, claude-proxy, devin vendor-cli) die with the box, and a fourth was closed before it.
    #[test]
    fn the_boot_tick_brings_back_exactly_the_pre_boot_seats_a_power_cut_killed() {
        let mut env = Env::new("boot-tick", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        for (seat, harness) in [("cl", "claude-native"), ("px", "claude-proxy"), ("shut", "claude-native")] {
            let mut rec = json!({"seat": seat, "harness": harness, "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            if harness == "claude-proxy" {
                // It rides a proxy dir whose token holds its bearer (proxytriple::start_triple).
                let dir = env.root.join("proxy-px");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("token"), "synthetic-bearer\n").unwrap();
                rec["proxy_dir"] = json!(dir.to_string_lossy());
                rec["proxy_port"] = json!(8599);
            }
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        env.duty.rest_mark("shut", "hub swap", "lead", "owner", None, 100.0).unwrap();
        // This boot began at 1000; every record started before it, and every seat posted in chat just before the cut.
        fs::write(env.root.join("proc").join("stat"), "cpu  1 2 3\nbtime 1000\n").unwrap();
        for seat in ["cl", "px", "me", "shut"] {
            env.duty.register().update_map(seat, |rec| { rec.insert("started_at".into(), json!(10)); true }).unwrap();
        }
        let chat = env.root.join("chat");
        let beats = chat.join("state").join("seen");
        fs::create_dir_all(&beats).unwrap();
        for seat in ["cl", "px", "me"] { fs::write(beats.join(format!(".seen.{}", crate::gather::seat_key(seat))), "").unwrap(); }
        env.duty.chat_dir = Some(chat);
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"cl": {}, "px": {}, "me": {}, "shut": {}}}).to_string()).unwrap();
        // Each start makes one harness for its own seat, seen by the census from then on.
        let mut rows = Vec::new();
        for (i, (seat, kind, cli, comm)) in [("cl", Kind::Anthropic, "claude", "claude"), ("px", Kind::Anthropic, "claude", "claude"), ("me", Kind::Vendor, "vendor", "devin")].into_iter().enumerate() {
            let pid = 901 + i as i32;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
            rows.push((seat.to_owned(), Row {
                pid, ppid: LEADER, starttime: 77, comm: comm.into(), kind, cli,
                seat: Some(seat.into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            }));
        }
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            let mut census = Census::default();
            for (seat, row) in rows.iter().filter(|(s, _)| started.contains(s)) {
                census.rows.push(row.clone());
                census.by_seat.insert(seat.clone(), vec![row.pid]);
            }
            census
        }));
        let members: Vec<String> = ["cl", "px", "me", "shut"].iter().map(|s| (*s).to_owned()).collect();
        let cfgp = crate::wake::boot::PassConfig { btime: Some(1.0e9), now: 1.0e9, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        let rows = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", None, &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}")).rows;
        let mut started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        started.sort();
        assert_eq!(started, vec!["cl".to_owned(), "me".to_owned(), "px".to_owned()], "{rows:?}");
        let shut = rows.iter().find(|r| r.seat == "shut").unwrap();
        assert_eq!(shut.action, crate::wake::boot::Action::Skip, "{rows:?}");
        for seat in ["cl", "px", "me"] {
            let row = rows.iter().find(|r| r.seat == seat).unwrap();
            assert!(matches!(row.action, crate::wake::boot::Action::Resumed | crate::wake::boot::Action::Unproven), "{seat}: {rows:?}");
        }
    }

    // danger: reached-people: agents at work stay down after a restart of the hub until a person wakes each one by hand
    #[test]
    fn a_stop_of_the_whole_session_before_the_reboot_still_brings_back_exactly_who_was_at_work() {
        who_comes_back_after_a_stop_of_the_session(SessionStop::Reboot);
    }

    // danger: reached-people: after a stop of the whole session no agent runs until a person restarts the hub
    /// THE SAME STOP WITH NO RESTART OF THE HUB: the waker's own pass runs once more when the pane host answers again.
    /// The agent a person has woken meanwhile is not started twice, and a front that starts anew under the same service
    /// manager starts nobody.
    #[test]
    fn a_stop_of_the_whole_session_without_a_reboot_brings_back_exactly_who_was_at_work() {
        who_comes_back_after_a_stop_of_the_session(SessionStop::Once);
    }

    #[test]
    fn a_second_stop_of_the_whole_session_after_the_first_pass_spent_its_tries() {
        who_comes_back_after_a_stop_of_the_session(SessionStop::AfterPass);
    }

    #[test]
    fn a_second_stop_of_the_whole_session_during_a_wave_recovers_started_and_pending_seats() {
        who_comes_back_after_a_stop_of_the_session(SessionStop::DuringPass);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum SessionStop { Reboot, Once, AfterPass, DuringPass }

    fn who_comes_back_after_a_stop_of_the_session(case: SessionStop) {
        let reboots = case == SessionStop::Reboot;
        let twice = matches!(case, SessionStop::AfterPass | SessionStop::DuringPass);
        const AT_WORK: [&str; 5] = ["paneless", "proxied", "work-a", "work-b", "work-c"];
        const ALL: [&str; 9] = ["paneless", "proxied", "work-a", "work-b", "work-c", "rests", "walled", "shelved", "woken"];
        #[derive(Default)]
        struct Manager(Mutex<Vec<String>>);
        impl crate::proxy::Runner for Manager {
            fn run(&self, words: &[String]) -> (i32, String) {
                if words[0] == "show" && !self.0.lock().unwrap().is_empty() { (0, "ActiveState=active\nSubState=running\n".into()) } else { (1, "Unit not found.".into()) }
            }
        }
        impl crate::proxy::Transient for Manager {
            fn run_transient(&self, unit: &str, _: &str, _: &str, _: &str, _: &[String]) -> (i32, String) { self.0.lock().unwrap().push(unit.into()); (0, String::new()) }
        }
        impl crate::proxy::Answers for Manager {
            fn answers(&self, _: i64, _: f64) -> bool { !self.0.lock().unwrap().is_empty() }
        }
        impl crate::proxy::Clock for Manager {
            fn now(&self) -> f64 { 0.0 }
            fn sleep(&self, _: f64) {}
        }
        let boot = crate::waketick::host_boot_id().unwrap();
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let name = match case {
            SessionStop::Reboot => "session-stop-reboot",
            SessionStop::Once => "session-stop",
            SessionStop::AfterPass => "session-stop-twice",
            SessionStop::DuringPass => "session-stop-mid-wave",
        };
        let mut env = Env::new(name, "", false, true, json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true,
            "seats.live_set_every_s": 1, "seats.reattach_orphans": false, "fleet_wake.boot_settle_s": 1,
            "seats.proxy_exe": "/opt/proxy"}));
        let manager_said = Arc::new(Manager::default());
        env.duty.proxy_units = Some(manager_said.clone());
        let panes_up = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let up = Arc::clone(&panes_up);
        env.duty.panes_fn = Some(Arc::new(move || if up.load(Ordering::SeqCst) { Ok(Vec::new()) } else { Err("Orca does not run".to_owned()) }));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        fs::remove_file(global.join("fleetd-front/seats/me.json")).unwrap();
        let (work, cfg, proc_root) = (env.root.join("repo"), env.root.join("cfg-home"), env.root.join("proc"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let proxy_dir = env.root.join("proxy-proxied");
        fs::create_dir_all(&proxy_dir).unwrap();
        fs::write(proxy_dir.join("config.yaml"), "host: 127.0.0.1\nport: 1\n").unwrap();
        fs::write(proxy_dir.join("token"), "synthetic-bearer\n").unwrap();
        let sid = |i: usize| format!("3fe7bf91-1111-4222-8333-44445555666{i}");
        let stat = |pid: u32, comm: &str, ppid: u32, start: u64| {
            fs::create_dir_all(proc_root.join(pid.to_string())).unwrap();
            fs::write(proc_root.join(pid.to_string()).join("stat"), fleetd_infra::proc::format_synthetic_stat(pid, comm, ppid, pid, 1, start)).unwrap();
        };
        // The service manager of the user, this front's parent: the box booted 1000 s ago, and the first one with it.
        let (manager, ticks, btime) = (77_001, fleetd_infra::proc::clock_ticks().unwrap(), now() as i64 - 1000);
        fs::write(proc_root.join("stat"), format!("cpu  1 2 3\nbtime {btime}\n")).unwrap();
        stat(std::process::id(), "fleetd", manager, 1);
        stat(manager, "systemd", 1, 1);
        // One real process per agent, and its row in the census while it runs.
        let alive: Arc<Mutex<std::collections::BTreeMap<String, std::process::Child>>> = Arc::default();
        let begin = |i: usize| {
            let child = std::process::Command::new("sleep").arg("600").spawn().unwrap();
            let mut rec = json!({"seat": ALL[i], "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{}", ALL[i]), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": sid(i), "session_pid": child.id(), "session_pid_identity": "proc:77"});
            match ALL[i] {
                "paneless" => { rec["pane_host"] = json!("headless"); rec["handle"] = Value::Null; }
                "proxied" => { rec["harness"] = json!("claude-proxy"); rec["family"] = json!("codex"); rec["directory"] = json!(proxy_dir.to_string_lossy()); }
                _ => {}
            }
            fs::write(global.join(format!("fleetd-front/seats/{}.json", ALL[i])), serde_json::to_vec(&rec).unwrap()).unwrap();
            stat(child.id(), "claude", LEADER as u32, 77);
            alive.lock().unwrap().insert(ALL[i].to_owned(), child);
        };
        let stop = |seat: &str| {
            let mut child = alive.lock().unwrap().remove(seat).unwrap();
            assert!(std::process::Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
            child.wait().unwrap();
            fs::remove_dir_all(proc_root.join(child.id().to_string())).unwrap();
        };
        for i in 0..ALL.len() {
            fs::write(transcripts.join(format!("{}.jsonl", sid(i))), "{}\n").unwrap();
            begin(i);
            stat(901 + i as u32, "claude", LEADER as u32, 77);
        }
        let (seen, running) = (env.host.seen.clone(), Arc::clone(&alive));
        env.duty.census_fn = Some(Arc::new(move |_| {
            let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            let running = running.lock().unwrap();
            let mut census = Census::default();
            // One unrelated pid cannot be classified between the stop and the first agent's return.
            if running.is_empty() && started.is_empty() { census.unclassified.push(79_999); }
            for (i, seat) in ALL.iter().enumerate() {
                let pid = match running.get(*seat) {
                    Some(child) => child.id() as i32,
                    None if started.iter().any(|s| s == seat) => 901 + i as i32,
                    None => continue,
                };
                census.rows.push(Row {
                    pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                    seat: Some((*seat).into()), home: None, session: Some(sid(i)), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                    cwd: None, pane: Some(format!("pane-{seat}")), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
                });
                census.by_seat.insert((*seat).into(), vec![pid]);
            }
            census
        }));
        env.duty.rest_mark("rests", "enough for today", "lead", "owner", None, now() - 900.0).unwrap();
        env.duty.rest_mark("walled", "pool wall", crate::walldoor::SENDER, "fleet", Some(now() + 9000.0), now() - 900.0).unwrap();
        crate::record::archive_mark(&global, "shelved", "done", "lead", "owner", now() - 900.0).unwrap();
        // This boot's own pass ran after the first service manager began, long ago.
        let mark = global.join(".state").join(crate::wake::live_set::RECORD);
        let first_pass = crate::wake::rest::epoch_ts(now() - 900.0);
        fs::write(&mark, json!({"v": 1, "boot_id": boot, "done_at": first_pass}).to_string()).unwrap();
        let set_path = global.join(".state").join("resume-live-set").join(format!("{boot}.json"));
        let entry = |seat: &str| fs::read(&set_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|d| d["seats"].get(seat).cloned());
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done() && Instant::now() < deadline { std::thread::park_timeout(Duration::from_millis(20)); }
            if !done() {
                let remaining: Vec<_> = alive.lock().unwrap().keys().cloned().collect();
                for seat in remaining { stop(&seat); }
                panic!("{what} never came: {:?}", fs::read_to_string(&set_path));
            }
        };
        let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
        let front = || {
            duty.invalidate_census_cache();
            let bones = fleetd_bones::Bones::start(&global).unwrap();
            crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
            bones
        };

        let bones = front();
        until("the look that finds all at work", &|| ALL.iter().all(|s| entry(s).is_some()));
        let starts = || -> Vec<String> { env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect() };
        let four_looks = |bones: &fleetd_bones::Bones| until("four looks", &|| bones.job(crate::waketick::TICK).is_some_and(|j| j.runs >= 4));
        assert!(starts().is_empty(), "nobody is started while all are at work");
        // The planted stop: the front and every agent, each by its own number, and the pane host. Then a new service
        // manager and its front, while the pane host is still missing.
        bones.stop();
        for seat in ALL { stop(seat); }
        panes_up.store(false, Ordering::SeqCst);
        let restart_manager = || {
            // Start after the last whole-second live stamp, even on the boundary of a second.
            let start = ((now() - btime as f64) * ticks as f64) as u64 + 1;
            stat(manager, "systemd", 1, start);
            stat(std::process::id(), "fleetd", manager, start + 1);
        };
        restart_manager();
        if !reboots {
            // The other boot caller holds the wave lock through incomplete looks before the resident can mark its pass.
            let _wave = fleetd_infra::fs::LockGuard::try_exclusive(&mark.with_file_name(format!("{}.boot.lock", crate::wake::live_set::RECORD))).unwrap();
            let early = front();
            four_looks(&early);
            early.stop();
        }
        // One came back by a person's hand.
        begin(ALL.len() - 1);
        let mut bones = front();
        four_looks(&bones);
        until("the agent that needs no pane host", &|| !starts().is_empty());
        assert_eq!(starts(), ["paneless"], "the others wait for the pane host");
        if reboots {
            // The woken one ends by itself; that look also judged those the stop ended.
            stop("woken");
            duty.invalidate_census_cache();
            until("the look that finds it ended", &|| entry("woken").is_none());
            bones.stop();
            // The hub restarts: that set is an earlier boot's, no pass of this boot ran, and the waker's own pass runs.
            fs::rename(&set_path, set_path.with_file_name("the-boot-before.json")).unwrap();
            fs::remove_file(&mark).unwrap();
            bones = front();
        }
        let record = || fs::read(&mark).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let done = |previous: &str| record().filter(|d| d.get("boot_progress").is_none() && d["done_at"].as_str().is_some_and(|at| at != previous));
        let mut previous = first_pass;
        if twice {
            if case == SessionStop::AfterPass {
                panes_up.store(true, Ordering::SeqCst);
                until("the first completed return", &|| done(&previous).is_some());
                previous = done(&previous).unwrap()["done_at"].as_str().unwrap().to_owned();
            }
            bones.stop();
            stop("woken");
            let mut returned = starts();
            returned.sort();
            let first = record().unwrap();
            if case == SessionStop::DuringPass {
                assert_eq!(returned, ["paneless"]);
                let pending = first["boot_progress"]["pending"].as_array().unwrap();
                assert!(AT_WORK[1..].iter().all(|seat| pending.contains(&json!(seat))), "{first}");
            } else {
                assert_eq!(returned, AT_WORK);
            }
            // The host's start list also feeds the census. Give each return a real dead pid like the first stop,
            // and leave both the live set and the waker's own try ledger and progress untouched.
            for (i, seat) in returned.iter().enumerate() {
                assert_eq!(first["tries"]["seats"][seat].as_array().unwrap().len(), 1);
                begin(i);
                stop(seat);
            }
            env.host.seen.lock().unwrap().starts.clear();
            manager_said.0.lock().unwrap().clear();
            restart_manager();
            begin(ALL.len() - 1);
            bones = front();
        }
        panes_up.store(true, Ordering::SeqCst);
        until("the end of the pass", &|| done(&previous).is_some());
        bones.stop();
        if !reboots {
            // A clock step shifts /proc/stat btime, not the manager's start ticks. Restarting the front
            // under that same manager must neither reopen the pass nor replenish its spent tries.
            let before = record().unwrap();
            fs::write(proc_root.join("stat"), format!("cpu  1 2 3\nbtime {}\n", btime + 60)).unwrap();
            stop("woken");
            let bones = front();
            four_looks(&bones);
            bones.stop();
            let after = record().unwrap();
            assert_eq!(after["tries"], before["tries"], "a clock step is not a manager restart");
            assert!(after.get("boot_progress").is_none());
            assert_eq!(after["done_at"], before["done_at"]);
        }
        let mut started = starts();
        started.sort();
        assert_eq!(started, AT_WORK, "exactly who was at work, each once: {:?}", done(&previous));
        assert_eq!(*manager_said.0.lock().unwrap(), ["fleet-proxy-proxied"], "its proxy came back with it, once");
    }

    #[test]
    fn the_mass_crash_pass_resumes_a_crashed_fixture_seat() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let mut env = Env::new("mass-crash-real", "", false, true, json!({}));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        for seat in ["cl", "other"] {
            let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {
            "cl": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
            "other": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
        }}).to_string()).unwrap();
        let pid = 901;
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        let row = Row {
            pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            let mut census = Census::default();
            if seen.lock().unwrap().starts.iter().any(|s| s.seat == "cl") {
                census.rows.push(row.clone());
                census.by_seat.insert("cl".into(), vec![row.pid]);
            }
            census
        }));
        let cfgp = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let (rows, _) = crate::waketick::mass_crash_acts(&env.duty, "boot-after-the-cut", &cfgp, &["cl".to_owned()], false);
        let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        assert_eq!(started, vec!["cl".to_owned()], "the crashed seat is started once, the one the crash did not name is not: {rows:?}");
        assert!(matches!(rows[0].action, crate::wake::boot::Action::Resumed | crate::wake::boot::Action::Unproven), "{rows:?}");
    }

    /// NEON HOLD 13-12 #2: a seat that crashed with its pane host, named by the mass crash, is still resumed by the seat
    /// waker's pass though the live-set look ran during the settle on a complete census that no longer finds it: that look
    /// dropped it from this boot's live set (so it read not expected, not Crashed) and cleared its record's dead pid (so a
    /// fresh chat beat held it Unknown), and the pass skipped it. The pending crash holds both until its pass acts.
    #[test]
    fn a_crashed_seat_the_settle_drops_from_the_census_is_still_resumed_by_the_waker() {
        let boot = crate::waketick::host_boot_id().unwrap();
        for (tag, beat) in [("crash-settle", false), ("crash-settle-beat", true)] {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            let mut env = Env::new(tag, "", false, true, json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 3,
                "seats.live_set_every_s": 1, "seats.reattach_orphans": false}));
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            let rec = json!({"seat": "cl", "harness": "claude-native", "pane_host": "double", "handle": "pane-cl", "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join("fleetd-front/seats/cl.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
            // Live this boot until the host died a minute ago.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": {
                "cl": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)},
            }}).to_string()).unwrap();
            if beat {
                let chat = env.root.join("chat");
                let seen = chat.join("state").join("seen");
                fs::create_dir_all(&seen).unwrap();
                fs::write(seen.join(format!(".seen.{}", crate::gather::seat_key("cl"))), "").unwrap();
                env.duty.chat_dir = Some(chat);
            }
            let pid = 901;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
            let row = Row {
                pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                seat: Some("cl".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            };
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                let mut census = Census::default();
                if seen.lock().unwrap().starts.iter().any(|s| s.seat == "cl") {
                    census.rows.push(row.clone());
                    census.by_seat.insert("cl".into(), vec![row.pid]);
                }
                census
            }));
            let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
            let bones = fleetd_bones::Bones::start(&global).unwrap();
            crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
            duty.raise_mass_crash(now - 60.0, vec!["cl".to_owned()]);
            let words: Vec<String> = ["q", crate::waketick::PROJECTION].iter().map(|w| (*w).to_string()).collect();
            let deadline = Instant::now() + Duration::from_secs(30);
            let said = loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains("crashed together; the pass resumed") || said.contains("none resumed") || Instant::now() > deadline { break said; }
                std::thread::park_timeout(Duration::from_millis(20));
            };
            bones.stop();
            let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            assert!(said.contains("live set"), "{tag}: the live-set look ran during the settle: {said}");
            assert_eq!(started, vec!["cl".to_owned()], "{tag}: the crashed seat is resumed once: {said}");
        }
    }

    /// Three seats live after this boot's pass ran; the first `dies` of them end at once. `orca_started`: Orca wrote its
    /// runtime file anew with that crash, as each of its starts does (None: no runtime file is set). -> what seat-health and
    /// the seat waker say, and each start, in order.
    fn crash_after_the_boot_pass(tag: &str, dies: usize, orca_started: Option<bool>) -> (Vec<String>, Vec<String>, Vec<String>) {
        let (health, wake, started, _) = crash_in_a_window(tag, dies, orca_started, "double", false, false);
        (health, wake, started)
    }

    /// The same with those seats in a `window` of that pane host; `again`: each start of one ends at once; `stopped`: the
    /// death was `fleet seat stop`. -> also each row told to a lead.
    fn crash_in_a_window(tag: &str, dies: usize, orca_started: Option<bool>, window: &str, again: bool, stopped: bool) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
        use std::sync::atomic::AtomicBool;
        let boot = crate::waketick::host_boot_id().unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let mut env = Env::new(tag, "", false, true, json!({"bones.seathealth.look_s": 1, "bones.seat_wake.look_s": 1,
            "fleet_wake.boot_settle_s": 2, "seats.integrator_seat": "the-lead", "seats.supervise_hosts": ["tmux"]}));
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let tells = Arc::clone(&told);
        env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, key: &str| { tells.lock().unwrap().push(format!("{to}|{key}|{text}")); Ok(()) }));
        let runtime = env.root.join("orca-runtime.json");
        let write_runtime = |age_s: u64| {
            let file = fs::File::create(&runtime).unwrap();
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_s)).unwrap();
        };
        if orca_started.is_some() {
            let path = env.root.join("_global/settings.json");
            let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            settings[crate::versionlag::RUNTIME_KEY] = json!(runtime);
            fs::write(&path, settings.to_string()).unwrap();
            write_runtime(7200);
        }
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let global = env.root.join("_global");
        fs::remove_file(global.join("fleetd-front/seats/me.json")).unwrap();
        let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
        let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let seats = ["crash-a", "crash-b", "crash-c"];
        let sid = |i: usize| format!("3fe7bf91-1111-4222-8333-44445555666{i}");
        let mut live_set = Map::new();
        for (i, seat) in seats.iter().enumerate() {
            fs::write(transcripts.join(format!("{}.jsonl", sid(i))), "{}\n").unwrap();
            let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": window, "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                             "config_home": cfg.to_string_lossy(), "session": sid(i), "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
            fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
            live_set.insert((*seat).to_owned(), json!({"session": sid(i), "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)}));
        }
        let live_dir = global.join(".state").join("resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": live_set}).to_string()).unwrap();
        fs::write(global.join(".state").join(crate::wake::live_set::RECORD), json!({"v": 1, "boot_id": boot, "done_at": "2026-11-10T01:00:00Z"}).to_string()).unwrap();
        // Each seat's harness: live until the host dies, then the one its resume starts, seen by the census from then on.
        let row = move |i: usize, pid: i32, pane: String| Row {
            pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some(seats[i].into()), home: None, session: Some(sid(i)), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some(pane), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        for i in 0..seats.len() {
            let pid = 901 + i as i32;
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
        }
        let host_died = Arc::new(AtomicBool::new(false));
        let (seen, died) = (env.host.seen.clone(), Arc::clone(&host_died));
        env.duty.census_fn = Some(Arc::new(move |_| {
            let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            let mut census = Census::default();
            for (i, seat) in seats.iter().enumerate() {
                // The double starts every seat into `pane-new`.
                let (pid, pane) = if again && i < dies && died.load(Ordering::SeqCst) { continue } else if started.iter().any(|s| s == seat) { (901 + i as i32, "pane-new".to_owned()) }
                    else if i < dies && died.load(Ordering::SeqCst) { continue } else { (801 + i as i32, format!("pane-{seat}")) };
                census.rows.push(row(i, pid, pane));
                census.by_seat.insert((*seat).into(), vec![pid]);
            }
            census
        }));
        let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        crate::healthtick::mount(&bones, Arc::clone(&duty), crate::healthtick::Bindings::default()).unwrap();
        crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
        let ask = |projection: &str, want: &str| {
            let words: Vec<String> = ["q", projection].iter().map(|w| (*w).to_string()).collect();
            let deadline = Instant::now() + Duration::from_secs(90);
            loop {
                let said = bones.cli(&words).lines;
                if said.iter().any(|l| l.contains(want)) || Instant::now() > deadline { break said; }
                std::thread::park_timeout(Duration::from_millis(20));
            }
        };
        let looks = |tick: &str| bones.job(tick).map_or(0, |j| j.runs);
        crate::testwait::until("seat-health's first look", || looks(crate::healthtick::TICK) >= 1);
        // The pane host dies: each of those seats' processes is gone at once.
        if orca_started == Some(true) { write_runtime(0); }
        if stopped {
            let at = global.join("fleetd-front/seats/crash-a.json");
            let mut rec: Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
            rec[crate::wake::rest::STOPPED] = json!({"by": "the-lead", "at": crate::wake::rest::epoch_ts(now)});
            fs::write(&at, rec.to_string()).unwrap();
        }
        host_died.store(true, Ordering::SeqCst);
        let (health, wake) = if orca_started.is_none() {
            (ask(crate::healthtick::PROJECTION, "MASS CRASH"), ask(crate::waketick::PROJECTION, "crashed together; the pass resumed"))
        } else {
            // Eight looks: the crash read, the settle, the pass, and more at the same Orca start.
            let seen = looks(crate::waketick::TICK);
            crate::testwait::until("the waker's looks", || looks(crate::waketick::TICK) >= seen + if window == "tmux" { 24 } else { 8 });
            (Vec::new(), ask(crate::waketick::PROJECTION, "seat"))
        };
        bones.stop();
        let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        let _ = fs::remove_dir_all(&env.root);
        let told = told.lock().unwrap().clone();
        (health, wake, started, told)
    }

    /// On a pane host of `seats.supervise_hosts` it comes back by itself; one that was stopped stays down; one that
    /// ends each time is started up to the cap, and its lead is told once. The living are never started; elsewhere a
    /// lone death starts nothing ([`an_agent_that_ended_with_a_later_orca_start_is_started_once_and_the_living_never`],
    /// the same setting on).
    // danger: reached-people: an agent that dies stays down in a box nobody looks at; or one stopped on purpose comes back
    #[test]
    fn an_agent_that_dies_alone_on_a_supervised_host_comes_back_and_a_stopped_or_dying_one_does_not() {
        let (_, wake, started, told) = crash_in_a_window("alone", 1, Some(false), "tmux", false, false);
        assert_eq!(started, ["crash-a"], "once, and no other: {wake:?}");
        assert!(told.is_empty(), "{told:?}");
        let (_, wake, started, told) = crash_in_a_window("alone-stopped", 1, Some(false), "tmux", false, true);
        assert!(started.is_empty() && told.is_empty(), "stopped on purpose: {started:?} {told:?} {wake:?}");
        let (_, wake, started, told) = crash_in_a_window("alone-again", 1, Some(false), "tmux", true, false);
        assert_eq!(started, ["crash-a", "crash-a"], "fleet_wake.resume_tries_per_boot is 2: {wake:?}");
        assert_eq!(told.len(), 1, "its lead, once: {told:?} {wake:?}");
        assert!(told[0].starts_with("the-lead|seats/stays-down/crash-a@") && told[0].contains("fleet seat resume crash-a"), "{told:?}");
    }

    // danger: reached-people: an agent that ended with an Orca update stays down and nobody is told
    #[test]
    fn an_agent_that_ended_with_a_later_orca_start_is_started_once_and_the_living_never() {
        let (_, wake, started) = crash_after_the_boot_pass("orca-same-start", 1, Some(false));
        assert!(started.is_empty(), "no new Orca start: one crash is under seats.mass_crash_min: {started:?} {wake:?}");
        let (_, wake, started) = crash_after_the_boot_pass("orca-new-start", 1, Some(true));
        assert_eq!(started, ["crash-a"], "the agent that ended with this Orca start, once: {wake:?}");
    }

    #[test]
    fn the_mass_crash_parity_case_pins_its_current_outcome_digest() {
        let seats = ["crash-a", "crash-b", "crash-c"];
        let (health, wake, started) = crash_after_the_boot_pass("mass-crash-parity", 3, None);

        let seat_health: Vec<String> = health.iter().map(|l| match l.find(" from ").filter(|_| l.contains("MASS CRASH")) {
            Some(at) => format!("{} from HH:MM{}", &l[..at], &l[at + " from ".len() + "HH:MM".len()..]),
            None => l.clone(),
        }).collect();
        let reading = |prefix: &str| wake.iter().find_map(|l| l.strip_prefix(prefix)).map(str::to_owned);
        let resumed_by = |by: &str| wake.iter().filter(|l| l.starts_with(&format!("  event {by} ")) && l.ends_with(" resumed")).count();
        let crashed = health.iter().find(|l| l.contains("MASS CRASH")).and_then(|_| health.get(1)).map_or(0, |l| l.trim().split(", ").count());
        let outcome = json!({
            "boot_pass": reading("  boot "),
            "boot_resumed": resumed_by(crate::waketick::BOOT_BY),
            "crashed": crashed,
            "seat_health": seat_health,
            "sensors": fleetd_bones::seat_passes::SENSORS,
            "supervise": reading("  mass crash "),
            "supervise_resumed": resumed_by(crate::waketick::MASS_CRASH_BY),
        });
        let normalized = serde_json::to_string(&outcome).expect("an outcome serialises");
        let digest = fleetd_infra::crypto::sha256_hex(normalized.as_bytes());
        println!("{normalized}\nsha256:{digest}");
        let mut started_sorted = started.clone();
        started_sorted.sort();
        assert_eq!(started_sorted, seats.map(str::to_owned).to_vec(), "each crashed seat is started once: {wake:?}");
        assert_eq!(normalized, r#"{"boot_pass":"ran this boot at 2026-11-10T01:00:00Z","boot_resumed":0,"crashed":3,"seat_health":["seat-health: MASS CRASH: 3 seat(s) read Crashed together from HH:MMZ (3 still Crashed; seats.mass_crash_min; the seat waker's pass: fleet q seat-wake)","  crash-a, crash-b, crash-c","seat-health: no seat reads broken on any of its three sensors"],"sensors":["api","pane","fold","hang","write","windows","folder"],"supervise":"3 seat(s) crashed together; the pass resumed 3: crash-a, crash-b, crash-c","supervise_resumed":3}"#, "health {health:?} wake {wake:?}");
        assert_eq!(digest, "1473f9ec451bc9b15b844671facadbf08f5cca9cfb965331a195875c842ea228");
        assert_ne!(format!("sha256:{digest}"), "sha256:4aee048f0076ed8bacf6f734cf8e90ff74f6428486a2dc780f45bfe6b0f43177", "current's outcome is prior's: no divergence");
    }

    /// A STALE CARRIED MEMBER IS NOT WOKEN.
    #[test]
    fn both_boot_passes_skip_a_member_carried_past_the_bound_and_resume_the_live_one() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let six_days_ago = crate::wake::rest::epoch_ts(now - 6.0 * 86_400.0);
        for pass in ["tick", "supervise"] {
            let mut env = Env::new(&format!("boot-stale-{pass}"), "", false, true, json!({}));
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            let global = env.root.join("_global");
            let (work, cfg) = (env.root.join("repo"), env.root.join("cfg-home"));
            let transcripts = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&transcripts).unwrap();
            fs::write(transcripts.join(format!("{SID}.jsonl")), "{}\n").unwrap();
            fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
            for seat in ["cl", "old"] {
                let rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                                 "config_home": cfg.to_string_lossy(), "session": SID, "session_pid": OLD_PID, "session_pid_identity": "proc:50"});
                fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
            }
            // Both last live six days ago: `cl` read live before the cut (a long outage), `old` only carried by that set.
            let live_dir = global.join(".state").join("resume-live-set");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {
                "cl": {"session": SID, "via": "live", "last_live": six_days_ago},
                "old": {"session": SID, "via": "carried", "last_live": six_days_ago},
            }}).to_string()).unwrap();
            let mut rows = Vec::new();
            for (i, seat) in ["cl", "old"].into_iter().enumerate() {
                let pid = 901 + i as i32;
                let dir = env.root.join("proc").join(pid.to_string());
                fs::create_dir_all(&dir).unwrap();
                let mut stat = vec!["S".to_owned(), "1".to_owned()];
                stat.extend((0..17).map(|_| "0".to_owned()));
                stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
                fs::write(dir.join("stat"), format!("{pid} (claude) {}", stat.join(" "))).unwrap();
                rows.push((seat.to_owned(), Row {
                    pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
                    seat: Some(seat.into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                    cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
                }));
            }
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
                let mut census = Census::default();
                for (seat, row) in rows.iter().filter(|(s, _)| started.contains(s)) {
                    census.rows.push(row.clone());
                    census.by_seat.insert(seat.clone(), vec![row.pid]);
                }
                census
            }));
            let said = if pass == "tick" {
                let members: Vec<String> = ["cl", "old"].iter().map(|s| (*s).to_owned()).collect();
                let cfgp = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
                let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
                let rows = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", None, &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}")).rows;
                let old = rows.iter().find(|r| r.seat == "old").unwrap();
                assert_eq!(old.action, crate::wake::boot::Action::Skip, "{rows:?}");
                format!("old: {:?} - {}", old.action, old.why)
            } else {
                let (rc, text) = env.seat(&["supervise", "--boot", "--apply"]);
                assert_eq!(rc, 0, "{text}");
                text
            };
            let started: Vec<String> = env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
            assert_eq!(started, vec!["cl".to_owned()], "{pass}: only the member read live comes back: {said}");
            let line = said.lines().find(|l| l.starts_with("old: ")).unwrap_or_else(|| panic!("{pass}: no line for old: {said}"));
            assert!(line.starts_with("old: Skip - ") && line.contains(&format!("carried forward, last live {six_days_ago}, more than 86400 s ago")),
                    "{pass}: the stale member is listed as skipped with why: {line}");
        }
    }

    /// The HAND boot pass obeys `seats.reattach_orphans` as that setting's own shipped doc says it does: the doc names
    /// "`fleet seat rebind --apply`, the boot pass and the live-set look". The waker's once-a-boot pass reads the setting
    /// (waketick.rs Settings::read); the hand pass hardcoded `false` into its PassConfig, so the setting moved nothing:
    /// an operator who turned it off still had the hand pass rebind after its resumes, and one who turned it on never got
    /// it. The hand pass reads the same key the waker does, default true as the catalog ships it.
    #[test]
    fn the_hand_boot_pass_reads_seats_reattach_orphans_the_way_the_waker_pass_does() {
        // The pass config is what the two passes hand the same `boot_acts`; pin its reattach_orphans to the setting.
        for (tag, off) in [("off", true), ("on", false)] {
            let env = Env::new(&format!("hand-boot-reattach-{tag}"), "", false, true, json!({"seats.reattach_orphans": !off}));
            let smap = super::settings::read_settings_map(&env.duty.global_dir).expect("the fixture's settings map reads");
            let want = smap.get("seats.reattach_orphans").and_then(Value::as_bool).unwrap_or(true);
            assert_eq!(want, !off, "{tag}: the fixture did not carry the setting it set");
            let got = super::lifecycle::boot_pass_reattach_orphans(&env.duty.global_dir);
            assert_eq!(got, want, "{tag}: the hand pass's reattach_orphans is not the setting");
        }
    }

    #[test]
    fn drain_resume_refuses_a_plain_or_unreadable_rest_before_start() {
        let env = stopped("drain-held");
        env.duty.rest_mark("me", "hub swap", "lead", "owner", None, 100.0).unwrap();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("fleet seat rest me --end"), "{text}");
        // It names the same refusal.
        for flag in ["--dry-run", "--print"] {
            assert_eq!(env.seat(&["resume", "me", "--no-first-turn", flag]), (rc, text.clone()), "{flag} refuses as the real run does");
        }
        let path = crate::lifecycle::rest_path(env.duty.global(), "me");
        fs::write(path, "{").unwrap();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("rest") && env.host.seen.lock().unwrap().starts.is_empty(), "{text}");
    }

    // danger: reached-people: a seat waits at a page nobody was told of, and its start said it runs
    #[test]
    fn a_start_whose_pane_waits_at_a_named_page_says_the_page_and_presses_nothing() {
        use crate::cliprompt::tests::{CLAUDE_TRUST_357, CLAUDE_TRUST_357_LINKED};
        for (page, screen) in [("Trust this folder?", CLAUDE_TRUST_357), ("Trust this repository?", CLAUDE_TRUST_357_LINKED)] {
            for verb in ["resume", "relaunch"] {
                let env = stopped("waits-at-page");
                env.host.seen.lock().unwrap().screen = screen.to_owned();
                let (rc, text) = if verb == "resume" { env.seat(&["resume", "me", "--no-first-turn"]) } else { env.relaunch(&["--now"]) };
                assert_eq!(rc, 0, "{verb}: the start went in; its callers start the seat again on any other rc: {text}");
                assert!(text.contains(&format!("me: WAITS at its CLI's page {page:?} in pane pane-new")) && text.contains("until a person answers it"), "{verb}: {text}");
                assert!(!text.contains("started"), "{verb}: {text}");
                assert_eq!(env.duty.register().get_map("me").unwrap().unwrap()["handle"], "pane-new", "the pane that waits is the record's");
                assert!(env.host.seen.lock().unwrap().send_attempts.is_empty(), "{verb}: {:?}", env.events());
            }
        }
    }

    // danger: login: a start of a signed-out agent reads as a start, and its owner is never told to sign it in.
    #[test]
    fn a_start_whose_pane_stands_at_its_cli_sign_in_page_says_not_signed_in_and_presses_nothing() {
        let env = stopped("waits-at-sign-in");
        env.host.seen.lock().unwrap().screen = "How would you like to log in\n\u{276f} 1. Sign in with your browser\n  2. Paste a token manually\n".to_owned();
        let (rc, text) = env.relaunch(&["--now"]);
        assert_eq!(rc, 0, "the start went in: {text}");
        assert!(text.contains("not signed in: devin stands at its own sign-in page"), "{text}");
        assert!(text.contains("In its window choose 2, Paste a token manually."), "{text}");
        assert!(!text.contains("WAITS at its CLI's page"), "{text}");
        assert!(!text.contains("started"), "{text}");
        assert!(env.host.seen.lock().unwrap().send_attempts.is_empty(), "{:?}", env.events());
    }

    #[test]
    fn drain_resume_does_not_overwrite_a_concurrent_launch_or_claim_success() {
        let mut env = stopped("drain-conflict");
        let seen = env.host.seen.clone();
        let register = env.duty.register();
        env.duty.census_fn = Some(Arc::new(move |_| {
            if !seen.lock().unwrap().starts.is_empty() {
                register.update_map("me", |rec| { rec.insert("handle".into(), json!("other")); true }).unwrap();
            }
            Census::default()
        }));
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("IS RUNNING in pane-new") && text.contains("do not start again, that would put a second one beside it"), "{text}");
        assert_eq!(env.duty.register().get_map("me").unwrap().unwrap()["handle"], "other");
    }

    #[test]
    fn drain_resume_refreshes_launch_and_binds_only_a_proven_process() {
        for visible in [false, true] {
            let mut env = Env::new("drain-bind", "", false, true, json!({}));
            env.duty.register().update_map("me", |rec| {
                rec.insert("session_pid".into(), json!(OLD_PID));
                rec.insert("session_pid_identity".into(), json!("proc:50"));
                rec.insert("started_at".into(), json!(10));
                rec.insert("extra".into(), json!("preserved"));
                true
            }).unwrap();
            let mut next = env.duty.walk_census();
            let pid = OLD_PID + 1;
            fs::rename(&env.host.old_proc, env.duty.proc_root().join(pid.to_string())).unwrap();
            next.rows[0].pid = pid;
            next.rows[0].pane = Some("pane-new".into());
            next.by_seat.insert("me".into(), vec![pid]);
            let seen = env.host.seen.clone();
            env.duty.census_fn = Some(Arc::new(move |_| {
                if visible && !seen.lock().unwrap().starts.is_empty() { next.clone() } else { Census::default() }
            }));
            let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
            assert_eq!(rc, 0, "{text}");
            let rec = env.duty.register().get_map("me").unwrap().unwrap();
            assert_eq!(rec["handle"], "pane-new");
            assert!(rec["started_at"].as_f64().unwrap() > 10.0);
            assert_eq!(rec["extra"], "preserved");
            assert_eq!(rec["session_pid"], if visible { json!(pid) } else { Value::Null });
            assert_eq!(rec["session_pid_identity"], if visible { json!("proc:50") } else { Value::Null });
        }
    }

    #[test]
    fn resume_never_undoes_a_later_close() {
        use crate::wake::{read::rest_record, Reader};
        // Replay the real close write at three points around the pane start, without a clock race.
        let source = stopped("later-close");
        let (rc, text) = source.seat(&["close", "me", "--because", "stay down", "--force"]);
        assert!(rc == 0 || text.contains("the rest stands"), "{text}");
        let global = source.root.join("_global");
        let bytes = fs::read(crate::lifecycle::rest_path(&global, "me")).unwrap();
        let expected = rest_record(&global, "me");
        assert!(matches!(&expected, Reader::Read(r) if r.ended.is_none() && r.because == "stay down"));
        for stage in ["during-start", "before-start", "before-boot", "manual-replacement"] {
            let mut env = stopped(stage);
            let global = env.root.join("_global");
            let path = crate::lifecycle::rest_path(&global, "me");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if stage == "manual-replacement" {
                // Same writer and timestamps: end_over alone would mistake the replacement for this close.
                let mut first: Value = serde_json::from_slice(&bytes).unwrap();
                first["because"] = json!("first close");
                fs::write(&path, serde_json::to_vec(&first).unwrap()).unwrap();
            } else {
                assert_eq!(rest_record(&global, "me"), Reader::Absent);
            }
            let bytes = bytes.clone();
            let close = move || fs::write(&path, &bytes).unwrap();
            match stage {
                "before-boot" => close(),
                "before-start" => env.duty.census_fn = Some(Arc::new(move |_| { close(); Census::default() })),
                _ => env.host.seen.lock().unwrap().on_start = Some(Box::new(close)),
            }
            let started = matches!(stage, "during-start" | "manual-replacement");
            if stage == "manual-replacement" {
                let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
                assert_eq!(rc, 0, "{text}");
            } else {
                let result = env.duty.boot_resume_as_kernel("me");
                assert_eq!(result.is_ok(), started, "{stage}: {result:?}");
            }
            assert_eq!(env.host.seen.lock().unwrap().starts.len(), usize::from(started), "{stage}");
            assert_eq!(rest_record(&global, "me"), expected, "{stage}");
        }
    }

    #[test]
    fn close_then_resume_round_trips_a_seat_on_its_recorded_session() {
        use crate::wake::{read::rest_record, rest, Reader};
        let env = Env::new("close-resume", "", false, true, json!({}));
        let global = env.root.join("_global");
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let edit = |f: &dyn Fn(&mut Map<String, Value>)| {
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            f(doc.as_object_mut().unwrap());
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        };
        // The live process names it in <config home>/sessions/<pid>.json.
        let cfg = env.root.join("cfg");
        fs::create_dir_all(cfg.join("sessions")).unwrap();
        fs::write(cfg.join(format!("sessions/{OLD_PID}.json")), json!({"pid": OLD_PID, "sessionId": SID}).to_string()).unwrap();
        edit(&|m| { m.remove("session"); m.insert("config_home".into(), json!(cfg.to_string_lossy())); });
        // A resume beside the live process is refused: no second copy of the seat starts.
        let (rc, text) = env.seat(&["resume", "me", "--resume", SID, "--no-first-turn"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("already live") && !env.events().iter().any(|e| e.starts_with("start")), "{text} {:?}", env.events());
        let (rc, text) = env.seat(&["close", "me"]);
        assert_eq!(rc, 2, "a close names its reason: {text}");
        let (rc, text) = env.seat(&["close", "me", "--because", "owner set it down", "--force"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(ev.iter().any(|e| e == "stop pane-1") && !ev.iter().any(|e| e.starts_with("start")), "the close ends its pane through its own host and starts nothing: {ev:?}");
        assert!(!env.old_alive(), "the pane's process is gone");
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["session"].as_str(), Some(SID), "the close wrote the live process's session onto the record: {doc}");
        let Reader::Read(held) = rest_record(&global, "me") else { panic!("the close wrote no rest record") };
        assert!(!rest::over(&held, 0.0) && held.because == "owner set it down", "{held:?}");
        let closed = held.rest.get(rest::CLOSED).cloned().unwrap_or_default();
        assert_eq!((closed["pane"].as_str(), closed["session"].as_str(), closed["pane_host"].as_str()), (Some("pane-1"), Some(SID), Some("double")), "{closed}");
        assert!(text.contains(&format!("fleet seat resume me` brings it back on session {SID}")), "{text}");
        // The process is gone from the census; the record loses its session again, so the close's record is the only source.
        { let mut c = env.census.lock().unwrap(); c.by_seat.clear(); c.rows.clear(); }
        edit(&|m| { m.remove("session"); m.remove("config_home"); });
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(text.contains("started handle=pane-new") && text.contains("its rest ended"), "{text}");
        assert!(matches!(rest_record(&global, "me"), Reader::Read(r) if r.ended.is_some()), "the resume ended the close's rest");
        let env = stopped("close-start");
        let global = env.root.join("_global");
        let shut = Map::from_iter([(rest::CLOSED.to_owned(), json!({"pane": "pane-1"}))]);
        rest::mark_with(&global, "me", "done today", "lead", "owner", None, crate::record::now_epoch(), shut).unwrap();
        let (rc, text) = env.seat(&["start", "me", "--no-first-turn"]);
        assert!(rc == 0 && text.contains("its rest ended") && matches!(rest_record(&global, "me"), Reader::Read(r) if r.ended.is_some()), "{rc} {text}");
    }

    /// A Mac's process reader: a table it asks the system for, with no /proc behind it. `None` is a table that will not list.
    struct MacProcs(Option<Vec<i32>>);

    impl crate::census::ProcFs for MacProcs {
        fn list(&self) -> std::io::Result<Vec<String>> {
            self.0.as_ref().map(|pids| pids.iter().map(i32::to_string).collect()).ok_or_else(|| std::io::ErrorKind::PermissionDenied.into())
        }
        fn stat(&self, pid: i32) -> std::io::Result<Option<crate::census::Stat>> {
            let runs = pid == OLD_PID || self.0.as_ref().is_some_and(|pids| pids.contains(&pid));
            Ok(runs.then(|| crate::census::Stat { comm: "devin".into(), ppid: LEADER, starttime: 50, session: LEADER }))
        }
        fn link(&self, _: i32, _: &str) -> std::io::Result<String> { Err(std::io::ErrorKind::NotFound.into()) }
        fn file(&self, _: i32, _: &str) -> std::io::Result<Vec<u8>> { Ok(b"devin\0".to_vec()) }
        fn fd_kind(&self, _: i32, _: u32) -> std::io::Result<crate::census::FdKind> { Err(std::io::ErrorKind::NotFound.into()) }
        fn exists(&self, pid: i32) -> bool { matches!(self.stat(pid), Ok(Some(_))) }
        fn owned(&self, _: i32) -> std::io::Result<bool> { Ok(true) }
    }

    // danger: reached-people: a person reads Crashed for a seat they stopped and starts looking for a fault, or a waker starts it again.
    /// A Mac has no /proc: a stop named its process tree unreadable, and the list then read the stopped seat Crashed.
    /// A seat that died with no stop still reads Crashed, and a table that will not list stays unknown.
    #[test]
    fn a_seat_stopped_on_purpose_reads_stopped_on_a_mac_and_one_that_died_reads_crashed() {
        let in_live_set = |env: &Env| {
            let live = env.root.join("_global/.state/resume-live-set");
            fs::create_dir_all(&live).unwrap();
            let now = crate::wake::rest::epoch_ts(crate::record::now_epoch() - 60.0);
            fs::write(live.join("this-boot.json"), json!({"seats": {"me": {"session": SID, "via": "live", "last_live": now}}}).to_string()).unwrap();
        };
        let gone = |env: &mut Env| {
            *env.census.lock().unwrap() = Census::default();
            let _ = fs::remove_dir_all(&env.host.old_proc);
            // What a Mac reads here (who holds a session) it asks the system for: an empty directory stands for that answer.
            env.duty.proc_root = env.root.join("proc");
        };
        let state = |env: &Env| env.seat(&["list"]).1.lines().find(|l| l.starts_with("me ")).unwrap().to_owned();

        let mut env = pi("mac-stop", json!({}));
        in_live_set(&env);
        env.duty.proc_root = env.root.join("no-proc");
        env.duty.proc_fs = Some(Arc::new(MacProcs(Some(vec![OLD_PID]))));
        let (rc, text) = env.words(&["seat", "stop", "me"]);
        assert!(rc == 0 && text.contains("me stopped") && !text.contains("did not list"), "{rc} {text}");
        gone(&mut env);
        let line = state(&env);
        assert!(!line.contains(crate::state::shown(crate::state::CRASHED)) && line.contains("stopped on purpose by lead"), "{line}");

        let mut env = pi("mac-died", json!({}));
        in_live_set(&env);
        gone(&mut env);
        let line = state(&env);
        assert!(line.contains(crate::state::shown(crate::state::CRASHED)) && !line.contains("on purpose"), "{line}");

        assert_eq!(crate::gather::open_calls(&MacProcs(None), i64::from(OLD_PID)), None, "a table that will not list is no answer");    }

    #[test]
    fn stop_refuses_naming_a_process_that_outlives_its_closed_pane() {
        let env = Env::new("stop-stuck", "", false, false, json!({}));
        let (rc, text) = env.words(&["seat", "stop", "me"]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("pid 888"), "{text}");
        assert!(env.old_alive());
    }

    /// GUARD (1): a live old process ends before the new one starts: Escape, then the exit, then the start, and the old
    /// process is gone by the time the host is asked to start (main typed nothing and started beside it).
    /// A Claude seat's live switch (owner: "a live fold using /resume"): the fold is placed, then `/resume <fold>` and the
    /// first turn are typed into the seat's own pane. Nothing is ended or started, even with a background shell running:
    /// the process stays, and its work reports into the new session, so no keeper is made.
    #[test]
    fn a_claude_seats_switch_types_resume_into_its_own_pane_and_ends_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let mut env = Env::new("switch-in-place", "", true, false, json!({}));
        let global = env.root.join("_global");
        let home = env.root.join("cfg");
        let project = home.join("projects").join("-w");
        fs::create_dir_all(&project).unwrap();
        let lines = [
            json!({"type":"user","uuid":"u1","sessionId":SID,"cwd":"/w","version":"2.0","timestamp":"2026-12-06T07:00:00.000Z","origin":{"kind":"human"},"message":{"role":"user","content":"the first ask"}}),
            json!({"type":"assistant","uuid":"a1","sessionId":SID,"parentUuid":"u1","timestamp":"2026-12-06T07:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"an answer long enough to be kept as an assistant text reply in the fold"}]}}),
            // A background shell still running: a /resume keeps it (no keeper).
            json!({"type":"assistant","uuid":"a2","sessionId":SID,"parentUuid":"a1","timestamp":"2026-12-06T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_bg","name":"Bash","input":{"command":"sleep 600","description":"a long build"}}]}}),
            json!({"type":"user","uuid":"u2","sessionId":SID,"parentUuid":"a2","timestamp":"2026-12-06T07:00:03.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_bg","content":"ok"}]},"toolUseResult":{"backgroundTaskId":"bg1"}}),
        ];
        fs::write(project.join(format!("{SID}.jsonl")), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        // A stand-in cv (tests/duty2_fold_place.rs): `rewind FOLD ... --to NEW --out DIR` restamps every record to NEW.
        let cv = env.root.join("bin/cv");
        fs::create_dir_all(cv.parent().unwrap()).unwrap();
        fs::write(&cv, "#!/bin/sh\n[ \"$1\" = rewind ] || exit 2\nsed -e 's/\"sessionId\":\"[^\"]*\"/\"sessionId\":\"'\"$7\"'\"/g' \"$2\" > \"$9/$7.jsonl\" || exit 1\nprintf '{}\\n'\n").unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!(cv.to_string_lossy());
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let path = global.join("fleetd-front/seats/me.json");
        let mut seat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        seat["harness"] = json!("claude-native");
        seat["cli"] = json!("claude");
        seat["config_home"] = json!(home.to_string_lossy());
        fs::write(&path, seat.to_string()).unwrap();
        env.duty.fold_runner = Some(Arc::new(|job: &Value, _: &crate::foldjob::Limits| crate::foldchild::answer_for(job.clone())));

        let (rc, text) = env.seat(&["fold", "me", "--switch"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let record = crate::foldswitch::read(&global, "me").expect("the switch is recorded");
        assert_eq!((record["outcome"].as_str(), record["keeper_session"].as_str()), (Some("in-place"), None), "{record:?}");
        assert!(!crate::foldswitch::active(Some(&record)), "a resumed seat leaves no keeper");
        let new = record["lead_session"].as_str().expect("the fold's session").to_owned();
        assert_ne!(new, SID);
        // The fold is called by its seat before it is resumed: a `/rename` typed behind a `/resume` that waits on a turn runs
        // at once, on the old conversation (measured on 2.1.348).
        let fold = fs::read_to_string(project.join(format!("{new}.jsonl"))).expect("the fold is placed beside its source");
        let rows: Vec<Value> = fold.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let last = |kind: &str| rows.iter().rfind(|r| r["type"] == kind).cloned().unwrap_or_default();
        assert_eq!(last("custom-title"), json!({"type": "custom-title", "customTitle": "me", "sessionId": new}));
        assert_eq!(last("agent-name"), json!({"type": "agent-name", "agentName": "me", "sessionId": new}));
        let resume = index(&ev, &format!("send \"/resume {new}\" enter=true")).unwrap_or_else(|| panic!("/resume <fold> was not typed: {ev:?}"));
        let first = index(&ev, "send \"[fleet switch] You were moved onto").unwrap_or_else(|| panic!("no first turn was typed: {ev:?}"));
        assert!(resume < first, "the resume, then the first turn: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("/exit") || e.starts_with("start") || e.starts_with("stop")), "nothing is ended or started: {ev:?}");
        assert!(env.old_alive(), "the seat's process still runs");
        assert!(text.contains("1 background call(s) keep running") && text.contains(&format!("fleet seat where me` names session {new}")), "{text}");
    }

    #[test]
    fn a_live_switch_defers_for_positively_live_isolated_worker_and_proceeds_when_ended() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut env = Env::new("switch-defer-isolated", "", true, false, json!({}));
        let global = env.root.join("_global");
        let home = env.root.join("cfg");
        let project = home.join("projects").join("-w");
        let wt = env.root.join("wt-a-iso1");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_string_lossy().into_owned();
        let lines = [
            json!({"type":"user","uuid":"u1","sessionId":SID,"cwd":"/w","version":"2.0","timestamp":"2026-12-06T07:00:00.000Z","origin":{"kind":"human"},"message":{"role":"user","content":"the first ask"}}),
            json!({"type":"assistant","uuid":"a1","sessionId":SID,"parentUuid":"u1","timestamp":"2026-12-06T07:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"an answer long enough to be kept as an assistant text reply in the fold"}]}}),
            json!({"type":"assistant","uuid":"a2","sessionId":SID,"parentUuid":"a1","cwd":"/w","timestamp":"2026-12-06T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_iso1","name":"Agent","input":{"description":"isolated worker","isolation":"worktree"}}]}}),
            json!({"type":"user","uuid":"u2","sessionId":SID,"parentUuid":"a2","cwd":"/w","timestamp":"2026-12-06T07:00:03.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_iso1","content":"ok"}]},"toolUseResult":{"isAsync":true,"status":"async_launched","agentId":"a-iso1"}}),
        ];
        fs::write(project.join(format!("{SID}.jsonl")), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let subagents = project.join(SID).join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        let meta_path = subagents.join("agent-a-iso1.meta.json");
        let meta_body = json!({"agentType":"builder","worktreePath":wt_str,"spawnedWithWorktree":true,"toolUseId":"toolu_iso1"}).to_string();
        fs::write(&meta_path, &meta_body).unwrap();
        fs::write(
            subagents.join("agent-a-iso1.jsonl"),
            format!("{}\n", json!({"type":"assistant","sessionId":SID,"agentId":"a-iso1","cwd":wt_str,"isSidechain":true,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use"}]}})),
        ).unwrap();
        let cv = env.root.join("bin/cv");
        fs::create_dir_all(cv.parent().unwrap()).unwrap();
        fs::write(&cv, "#!/bin/sh\n[ \"$1\" = rewind ] || exit 2\nsed -e 's/\"sessionId\":\"[^\"]*\"/\"sessionId\":\"'\"$7\"'\"/g' \"$2\" > \"$9/$7.jsonl\" || exit 1\nprintf '{}\\n'\n").unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!(cv.to_string_lossy());
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let path = global.join("fleetd-front/seats/me.json");
        let mut seat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        seat["harness"] = json!("claude-native");
        seat["cli"] = json!("claude");
        seat["config_home"] = json!(home.to_string_lossy());
        fs::write(&path, seat.to_string()).unwrap();
        let is_live = Arc::new(AtomicBool::new(true));
        let flag = is_live.clone();
        env.duty.background_census = Some(crate::foldswitch::Censuses {
            alive: Arc::new(move |_, _| Some(flag.load(Ordering::SeqCst))),
            settle: Arc::new(|_, _| Some(Vec::new())),
            started: Arc::new(|_| None),
        });
        env.duty.fold_runner = Some(Arc::new(|job: &Value, _: &crate::foldjob::Limits| crate::foldchild::answer_for(job.clone())));

        // Positively live isolated worker: switch defers without placing a fold, typing /resume, or touching metadata.
        let (rc, text) = env.seat(&["fold", "me", "--switch"]);
        assert_eq!(rc, 1, "live switch must defer while isolated worker is live: {text}");
        assert!(text.contains("deferred") && text.contains("a-iso1") && text.contains(&wt_str), "{text}");
        assert!(env.events().is_empty(), "deferred switch must type nothing into the pane: {:?}", env.events());
        assert!(crate::foldswitch::read(&global, "me").is_none(), "deferred switch writes no switch record");
        let extra_folds: Vec<_> = fs::read_dir(&project).unwrap().filter_map(|e| e.ok()).filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".jsonl") && name != format!("{SID}.jsonl")
        }).collect();
        assert!(extra_folds.is_empty(), "deferred switch must not place any fold file: {extra_folds:?}");
        assert_eq!(fs::read_to_string(&meta_path).unwrap(), meta_body, "private harness metadata must stay untouched");

        let (rc_json, json_text) = env.seat(&["fold", "me", "--switch", "--json"]);
        assert_eq!(rc_json, 1, "deferred --json switch must also return rc 1: {json_text}");
        let doc: Value = serde_json::from_str(json_text.trim()).unwrap_or_else(|e| panic!("expected JSON: {e}: {json_text}"));
        assert_eq!(doc["mode"].as_str(), Some("defer"), "{doc}");
        assert_eq!(doc["isolated"][0]["agent_id"].as_str(), Some("a-iso1"), "{doc}");

        // Ended control: once the isolated worker finishes, the switch proceeds cleanly in place.
        is_live.store(false, Ordering::SeqCst);
        fs::write(&meta_path, json!({"agentType":"builder","worktreePath":wt_str,"spawnedWithWorktree":true,"toolUseId":"toolu_iso1","finished":true}).to_string()).unwrap();
        let (rc, text) = env.seat(&["fold", "me", "--switch"]);
        let ev = env.events();
        assert_eq!(rc, 0, "once isolated worker ends, switch must succeed: {text} {ev:?}");
        let record = crate::foldswitch::read(&global, "me").expect("the switch is recorded once unblocked");
        let new = record["lead_session"].as_str().expect("the fold's session").to_owned();
        assert!(index(&ev, &format!("send \"/resume {new}\" enter=true")).is_some(), "/resume must be typed once ended: {ev:?}");
    }

    // danger: lost-data: a seat's memory, a fresh session put in place of a fold
    #[test]
    fn with_cv_none_a_due_fold_says_so_once_and_the_seat_keeps_its_session() {
        let mut env = Env::new("fold-no-cv", "", true, false, json!({}));
        let global = env.root.join("_global");
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!("none");
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let record = || serde_json::from_slice::<Value>(&fs::read(global.join("fleetd-front/seats/me.json")).unwrap()).unwrap();
        let mut seat = record();
        seat["harness"] = json!("claude-native");
        seat["cli"] = json!("claude");
        seat["config_home"] = json!(env.root.join("cfg").to_string_lossy());
        fs::write(global.join("fleetd-front/seats/me.json"), seat.to_string()).unwrap();
        let project = env.root.join("cfg/projects/-w");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(format!("{SID}.jsonl")), format!("{}\n", json!({"type":"user","uuid":"u1","sessionId":SID,"cwd":"/w","timestamp":"2026-12-06T07:00:00.000Z","message":{"role":"user","content":"an ask"}}))).unwrap();
        let session = record()["session"].clone();
        assert_eq!(session.as_str(), Some(SID), "the seat stands on a session");
        env.duty.fold_runner = Some(Arc::new(|job: &Value, _: &crate::foldjob::Limits| crate::foldchild::answer_for(job.clone())));
        for words in [vec!["fold", "me", "--switch"], vec!["fold", "me"], vec!["fold", "me", "--from-session", "22222222-2222-4222-8222-222222222222"]] {
            let (rc, text) = env.seat(&words);
            assert_eq!(rc, 1, "{text}");
            assert_eq!(text.trim().lines().count(), 1, "one line: {text}");
            assert!(text.contains("no cv here, the seat stays on its session"), "{text}");
        }
        assert_eq!(record()["session"], session);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1, "no new session file");
        assert!(!env.events().iter().any(|e| e.starts_with("send") || e.starts_with("start") || e.starts_with("stop")), "nothing typed or moved: {:?}", env.events());
    }

    /// `fleet seat fold <seat> --from-session <id>` (crate::foldcarry): the earlier conversation is read through cv in a fold
    /// job and one line naming its carry file is typed into the seat's own pane; nothing is resumed, ended or started.
    #[test]
    fn a_carry_types_one_line_naming_its_carry_file_into_the_seats_pane() {
        use std::os::unix::fs::PermissionsExt;
        const PREV: &str = "22222222-2222-4222-8222-222222222222";
        let env = Env::new("carry-typed", "", true, false, json!({}));
        let global = env.root.join("_global");
        let cv = env.root.join("bin/cv");
        fs::create_dir_all(cv.parent().unwrap()).unwrap();
        fs::write(&cv, format!("#!/bin/sh\n[ \"$1 $2 $3\" = \"distill --frozen {PREV}\" ] || exit 3\nprintf '## 0. Hand-off\\nHANDOFF\\n\\n## 3. Timeline\\nNEWEST\\n'\n")).unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["sessions.cv_exe"] = json!(cv.to_string_lossy());
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();

        let (rc, text) = env.seat(&["fold", "me", "--from-session", PREV]);
        assert_eq!(rc, 0, "{text}");
        let ev = env.events();
        let typed: Vec<&String> = ev.iter().filter(|e| e.contains("[fleet carry] Your earlier conversation")).collect();
        assert_eq!(typed.len(), 1, "one line, typed once: {ev:?}");
        assert!(typed[0].contains(&format!("carry-{PREV}.md")), "{typed:?}");
        assert!(!ev.iter().any(|e| e.contains("/resume") || e.contains("/exit") || e.starts_with("start") || e.starts_with("stop")), "nothing is resumed, ended or started: {ev:?}");
        assert!(env.old_alive() && text.contains("typed:"), "{text}");
    }

    #[test]
    fn relaunch_now_ends_the_old_process_before_it_starts_the_new_one() {
        let env = Env::new("now-live", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&["--now", "stale tree"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let escape = index(&ev, "send \"\\u{1b}\"").unwrap_or_else(|| panic!("no Escape was typed: {ev:?}"));
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(escape < exit && exit < start, "Escape, exit, then start: {ev:?}");
        assert_eq!(ev[start], "start old_alive=false", "the old process must be gone before the start: {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(!ev.iter().any(|e| e.contains("\\u{15}")), "Ctrl+U is never typed: {ev:?}");
    }

    /// A WRITE ANSWERS BEFORE ITS HANDLER DEADLINE.
    #[test]
    fn relaunch_now_answers_before_its_deadline_and_starts_the_seat_after() {
        let mut env = Env::new("bydeadline", "", false, false, json!({}));
        env.duty.timings.relaunch_now_exit_s = Some(60.0);
        // Leave `old_proc` alive across the 1s call deadline: returning `rc == 0` with "relaunch started"
        // while `old_proc` still exists proves the handler answered before its deadline instead of waiting 60s.
        let (rc, text) = env.words_by(&["seat", "relaunch", "me", "--now", "slow stop"], None, Duration::from_secs(1));
        assert!(env.old_alive(), "old process was still alive when the deadline answer returned: {text}");
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("relaunch started") && text.contains(&format!("pid {OLD_PID}")) && text.contains("me.relaunch.log"), "{text}");
        assert!(
            env.wait_seen(Duration::from_secs(20), |s| s.events.iter().any(|e| e == "send \"/exit\" enter=true")),
            "relaunch never typed /exit before second-relaunch check: {:?}",
            env.events()
        );
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "a start before the old process ended: {:?}", env.events());
        let typed = env.events().len();
        let (rc2, again) = env.relaunch(&["--now", "twice"]);
        assert_eq!(rc2, 1, "{again}");
        assert!(again.contains("still running") && again.contains("lead at"), "{again}");
        assert_eq!(env.events().len(), typed, "the second relaunch typed into the pane: {:?}", env.events());
        env.end_old_proc();
        assert!(
            env.wait_seen(Duration::from_secs(20), |s| s.events.iter().any(|e| e.starts_with("start"))),
            "relaunch never started after old process ended: {:?}",
            env.events()
        );
        let log_path = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
        let until = Instant::now() + Duration::from_secs(20);
        let mut log = fs::read_to_string(&log_path).unwrap_or_default();
        while Instant::now() < until && !log.contains("relaunched now onto pane-new") {
            std::thread::park_timeout(Duration::from_millis(10));
            log = fs::read_to_string(&log_path).unwrap_or_default();
        }
        assert!(log.contains("still running when its answer was due") && log.contains("relaunched now onto pane-new"), "{log}");
        assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(), ["start old_alive=false"], "{:?}", env.events());
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until && !log.contains("ended after its request was answered") {
            std::thread::park_timeout(Duration::from_millis(10));
            log = fs::read_to_string(&log_path).unwrap_or_default();
        }
        assert!(log.contains("fleet seat relaunch: ended after its request was answered: rc 0"), "{log}");
        assert!(env.duty.relaunching.lock().unwrap().is_empty(), "the seat stays held after its relaunch ended");
    }

    /// Regression tooth for `relaunch_now_answers_before_its_deadline_and_starts_the_seat_after`:
    /// removing `<proc_root>/<pid>/stat` while `<proc_root>/<pid>` still exists (the exact window inside
    /// `fs::remove_dir_all` between `unlink(stat)` and `rmdir(dir)`) must report `old_alive=false` at `start`
    /// to match `relaunchstop::ended` (`stat_info`).
    #[test]
    fn relaunch_now_start_old_alive_agrees_with_stat_removal_before_dir_rmdir() {
        let mut env = Env::new("bydeadline-stat-race", "", false, false, json!({}));
        env.duty.timings.relaunch_now_exit_s = Some(60.0);
        let (rc, text) = env.words_by(&["seat", "relaunch", "me", "--now", "slow stop"], None, Duration::from_secs(1));
        assert_eq!(rc, 0, "{text}");
        assert!(
            env.wait_seen(Duration::from_secs(20), |s| s.events.iter().any(|e| e == "send \"/exit\" enter=true")),
            "relaunch never typed /exit: {:?}",
            env.events()
        );
        // Reproduce the split-brain state of `fs::remove_dir_all(&old_proc)` between unlinking `stat` and rmdir'ing `<pid>`.
        fs::remove_file(env.host.old_proc.join("stat")).unwrap();
        assert!(
            env.wait_seen(Duration::from_secs(20), |s| s.events.iter().any(|e| e.starts_with("start"))),
            "relaunch never started after stat was unlinked: {:?}",
            env.events()
        );
        assert_eq!(
            env.events().iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(),
            ["start old_alive=false"],
            "{:?}",
            env.events()
        );
        assert!(!env.old_alive());
        let log_path = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
        let until = Instant::now() + Duration::from_secs(20);
        let mut log = fs::read_to_string(&log_path).unwrap_or_default();
        while Instant::now() < until && !log.contains("ended after its request was answered") {
            std::thread::park_timeout(Duration::from_millis(10));
            log = fs::read_to_string(&log_path).unwrap_or_default();
        }
        assert!(log.contains("ended after its request was answered: rc 0"), "{log}");
    }

    /// GUARD (2): a box holding a person's draft is waited out for the draft wait, then refused naming
    /// the draft; no Escape, no exit, no Ctrl+U, no start, the draft left exactly as it was and the old process running.
    #[test]
    fn relaunch_now_refuses_a_held_draft_after_the_wait_and_types_nothing_over_it() {
        let env = Env::new("now-draft", DRAFT, true, false, json!({}));
        let (rc, text) = env.relaunch(&["--now"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains(DRAFT) && text.contains("relaunch draft wait"), "the refusal names the draft and its bound: {text}");
        assert!(index(&ev, "send \"\\u{1b}\"").is_none(), "no Escape: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("/exit")), "no exit: {ev:?}");
        assert!(!ev.iter().any(|e| e.contains("\\u{15}")), "no Ctrl+U: {ev:?}");
        assert!(index(&ev, "start").is_none() && index(&ev, "stop").is_none(), "nothing stopped or started: {ev:?}");
        assert_eq!(env.draft(), DRAFT, "the draft is left exactly as it was: {ev:?}");
        assert!(env.old_alive(), "the old process still runs");
    }

    /// GUARD (3): an empty box relaunches normally (the control for (2)).
    #[test]
    fn relaunch_now_with_an_empty_box_relaunches_normally() {
        let mut env = Env::new("now-empty", "", true, false, json!({}));
        env.duty.timings.relaunch_draft_wait_s = Some(120.0);
        let (rc, text) = env.relaunch(&["--now"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let draft_reads = env.host.seen.lock().unwrap().draft_calls;
        assert!(draft_reads <= 4, "an empty box must not poll the draft wait loop (read draft {draft_reads} times)");
        assert!(text.contains("relaunched now"), "{text}");
        assert!(env.events().contains(&"start old_alive=false".to_owned()), "{:?}", env.events());
    }

    /// A process that does not end within the relaunch exit wait is refused naming its pid; nothing is started.
    #[test]
    fn relaunch_now_refuses_naming_the_pid_when_the_old_process_will_not_exit() {
        let env = Env::new("now-stuck", "", false, false, json!({}));
        let (rc, text) = env.relaunch(&["--now"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains(&format!("pid {OLD_PID}")) && text.contains("still running after"), "{text}");
        assert!(index(&ev, "start").is_none(), "never a second process: {ev:?}");
    }

    /// `--no-drain` closes the old pane first and starts only once its process is gone.
    #[test]
    fn relaunch_no_drain_closes_the_old_pane_before_it_starts() {
        let env = Env::new("nodrain", "", false, true, json!({}));
        let (rc, text) = env.relaunch(&["--no-drain"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        let stop = index(&ev, "stop pane-1").unwrap_or_else(|| panic!("the old pane was not closed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(stop < start && ev[start] == "start old_alive=false", "{ev:?}");
    }

    /// The relaunch said it had replaced the seat, and the pane stood at a bare shell: its `cd` had failed. A seat
    /// whose folder is gone is refused by name before anything stops, in a plan too; a folder named with --cwd, or the
    /// recorded one made again, starts (a spawn: launch_smoke_tests).
    #[test]
    fn a_seat_whose_folder_is_gone_is_not_stopped_and_gets_no_pane() {
        let env = Env::new("folder-gone", "", false, true, json!({}));
        let work = env.root.join("repo");
        fs::remove_dir(&work).unwrap();
        for (what, (rc, text)) in [
            ("plan", env.relaunch(&["--dry-run"])), ("relaunch", env.relaunch(&["--no-drain"])),
            ("--cwd", env.relaunch(&["--no-drain", "--cwd", work.join("other").to_str().unwrap()])),
        ] {
            assert_eq!(rc, 1, "{what}: {text}");
            for word in [work.to_str().unwrap(), "is not there", "fleet seat set", "--cwd"] {
                assert!(text.contains(word), "{what}: the refusal must say {word}: {text}");
            }
        }
        assert!(env.events().is_empty(), "nothing was stopped or started: {:?}", env.events());

        fs::create_dir(&work).unwrap();
        let (rc, text) = env.relaunch(&["--no-drain"]);
        assert_eq!(rc, 0, "{text}");
        assert!(index(&env.events(), "start").is_some(), "{:?}", env.events());
    }

    /// The owner's pane folder and the real walk, entirely inside this fixture's temp estate.
    fn placing(tag: &str, folders: &[&str], project: &str) -> Env {
        let env = Env::new(tag, "", false, true, json!({}));
        let home = env.root.join("user").to_string_lossy().into_owned();
        let settings_path = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        settings["seats.pane_project_folders"] = json!(folders.iter().map(|s| s.replace("/home/u", &home)).collect::<Vec<_>>());
        settings["seats.orca_place_order"] = json!(["home", "folder"]);
        settings["seats.orca_pane_folder"] = json!(env.root.join("user/.fleet/orca-panes"));
        fs::write(settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["project"] = json!(project);
        doc["worktree_id"] = json!("repo-1::/home/u/dev/fleet-wt/seats/me");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        env.host.seen.lock().unwrap().walk = Some(env.root.join("_global"));
        { let mut c = env.census.lock().unwrap(); c.by_seat.clear(); c.rows.clear(); }
        env
    }

    /// Where each start the host was handed is filed (`place`), and the folder its pane enters (`cwd`).
    fn filings(env: &Env) -> Vec<(Option<String>, String)> {
        env.host.seen.lock().unwrap().starts.iter().map(|s| (s.place.clone(), s.cwd.clone())).collect()
    }

    #[test]
    fn start_and_relaunch_file_a_project_pane_under_its_project_folder() {
        let env = placing("pane-folder", &["fleet-main=/home/u/.fleet/orca-panes", "fleet=/home/u/.fleet/orca-panes"], "fleet");
        let work = env.root.join("repo").to_string_lossy().into_owned();
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let panes = Some(env.root.join("user/.fleet/orca-panes").to_string_lossy().into_owned());
        assert_eq!(filings(&env), vec![(panes.clone(), work.clone()), (panes.clone(), work)], "the start, then the relaunch");
        let asked = env.host.seen.lock().unwrap().asked.clone();
        let recorded = Some("repo-1::/home/u/dev/fleet-wt/seats/me".to_owned());
        assert_eq!(asked, vec![(panes.clone(), None, recorded.clone()), (panes, None, recorded)],
            "each asks the host's walk with its project folder and its recorded host worktree");
    }

    #[test]
    fn a_start_is_filed_by_the_place_order_not_by_its_cwd_or_an_unproven_folder() {
        let env = placing("bare-folder", &["proj-b=/home/u/dev/proj-b-none"], "proj-b");
        let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        let work = env.root.join("repo").to_string_lossy().into_owned();
        assert_eq!(filings(&env), vec![(Some(env.root.join("user/.fleet/orca-panes").to_string_lossy().into_owned()), work)]);
    }

    #[test]
    fn a_project_with_no_word_is_filed_in_a_group_of_its_own() {
        let words = ["top-desk=/home/u/.fleet/orca-panes"];
        for (tag, project, registry, want) in [
            ("own-checkout", "acme", "ok", "dev/acme"),
            ("no-checkout", "annex", "ok", "user/.fleet/orca-projects/annex"),
            ("umbrella", "dev", "ok", "user/.fleet/orca-projects/dev"),
            ("word-wins", "top-desk", "ok", "user/.fleet/orca-panes"),
            ("no-registry", "acme", "none", "user/.fleet/orca-projects/acme"),
            ("bad-registry", "acme", "torn", "user/.fleet/orca-panes"),
        ] {
            let env = placing(tag, &words, project);
            for checkout in ["dev/acme", "dev/top-desk"] { fs::create_dir_all(env.root.join(checkout).join(".git")).unwrap(); }
            // The registry spells the checkout by a link, as one was; a host lists its real path.
            std::os::unix::fs::symlink(env.root.join("dev/acme"), env.root.join("dev/acme-link")).unwrap();
            let path = |p: &str| env.root.join(p).to_string_lossy().into_owned();
            let projects = json!({"projects": {"acme": {"name": "acme", "path": path("dev/acme-link")}, "dev": {"name": "dev", "path": path("dev")}, "top-desk": {"name": "top-desk", "path": path("dev/top-desk")}}});
            let file = env.root.join("_global/registry.json");
            match registry { "ok" => fs::write(&file, projects.to_string()).unwrap(), "torn" => fs::write(&file, "{").unwrap(), _ => { let _ = fs::remove_file(&file); } }
            let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
            assert_eq!(rc, 0, "{tag}: {text} {:?}", env.events());
            let real = |p: PathBuf| fs::canonicalize(&p).unwrap_or(p);
            let filed: Vec<(PathBuf, String)> = filings(&env).into_iter().map(|(place, cwd)| (real(PathBuf::from(place.unwrap())), cwd)).collect();
            assert_eq!(filed, vec![(real(env.root.join(want)), path("repo"))], "{tag}: its group, and its own working folder unchanged");
        }
    }

    #[test]
    fn relaunch_now_refuses_before_stopping_when_the_host_cannot_place_the_new_pane() {
        let env = Env::new("noplace", "", true, true, json!({}));
        env.host.seen.lock().unwrap().refuse_place = true;
        let (rc, text) = env.relaunch(&["--now", "stale tree"]);
        let ev = env.events();
        assert_eq!(rc, 1, "{text} {ev:?}");
        assert!(text.contains("cannot place a new pane") && text.contains("selector_not_found") && text.contains("nothing was typed, stopped or started"), "{text}");
        assert!(ev.is_empty(), "nothing typed, stopped or started: {ev:?}");
        assert!(env.old_alive(), "the old process still runs");
    }

    /// A real adapter refusal, not a synthetic PaneHost::place error, must stop both destructive arms.
    #[test]
    fn relaunch_proof_refusal_stops_before_the_old_pane_is_touched() {
        for flags in [&["--now", "proof refusal"][..], &["--no-drain"][..]] {
            let env = Env::new("proof-refusal", "", true, true, json!({"seats.orca_place_order": ["cwd", "folder"]}));
            fs::create_dir_all(env.root.join("repo/.git")).unwrap();
            let proof = Arc::new(ProofRunner { refusal: Some("permission_denied"), ..ProofRunner::default() });
            {
                let mut seen = env.host.seen.lock().unwrap();
                seen.walk = Some(env.root.join("_global"));
                seen.proof = Some(proof.clone());
            }
            let (rc, text) = env.relaunch(flags);
            assert_eq!(rc, 1, "proof refusal must reach the product relaunch door: {text}; events={:?}", env.events());
            assert!(text.contains("permission_denied") && text.contains("nothing was typed, stopped or started"), "{text}");
            assert!(env.events().is_empty(), "refusal must precede Escape, exit, close and start: {:?}", env.events());
            assert!(env.old_alive(), "the fixture's old process must survive");
            assert_eq!(proof.calls.lock().unwrap().len(), 1, "exactly one real candidate, no fallback on non-selector refusal");
            println!("relaunch receipt: {flags:?}; one permission_denied proof; zero destructive events; old fixture process present");
        }
    }

    #[test]
    fn relaunch_of_a_vendor_seat_carries_its_name_key_socket_and_home() {
        let env = Env::new("vendor-env", "", true, true, json!({}));
        let keys = env.root.join("_global/keys");
        fs::create_dir_all(&keys).unwrap();
        fs::write(keys.join("me.json"), "{}").unwrap();
        let (rc, text) = env.relaunch(&["--now", "--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        for want in ["FLEET_CHAT_NAME=me", "FLEETD_SOCK=", "FLEET_HOME=", "FLEETD_KEY_FILE=", "FLEET_STATE_ROOT=", "FLEET_SEAT_HARNESS=vendor-cli"] {
            assert!(text.contains(want), "the vendor relaunch line carries {want}: {text}");
        }
        assert!(env.events().is_empty(), "a dry run types, stops and starts nothing: {:?}", env.events());
    }

    #[test]
    fn a_resumed_vendor_relaunch_carries_the_turn_after_its_resume_words_inside_its_shell_line() {
        let env = Env::new("vendor-turn", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&["--now", "--dry-run", "--first-turn", "BACK-REARM"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains(&format!("devin -r {SID} -- BACK-REARM'")), "the turn rides the shell line after the resume words: {text}");
    }

    #[test]
    fn a_devin_relaunch_starts_fresh_past_its_resume_bound_and_resumes_under_it() {
        for (nodes, fresh) in [(5_i64, true), (3, false)] {
            let env = Env::new(&format!("devin-outgrown-{nodes}"), "", true, true, json!({"seat.devin_resume_max_nodes": 3}));
            let data = env.root.join("data");
            fs::create_dir_all(data.join("devin/cli")).unwrap();
            let con = rusqlite::Connection::open(data.join(crate::devinstore::STORE)).unwrap();
            con.execute_batch("create table message_nodes (row_id integer primary key, session_id text not null, node_id integer not null, chat_message text not null);").unwrap();
            for i in 0..nodes {
                con.execute("insert into message_nodes (session_id, node_id, chat_message) values (?1, ?2, '{}')", rusqlite::params![SID, i]).unwrap();
            }
            drop(con);
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc["agent_cmd"] = json!(format!("env XDG_DATA_HOME={} devin", data.display()));
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let (rc, text) = env.relaunch(&["--now", "--dry-run"]);
            assert_eq!(rc, 0, "{text}");
            assert_eq!(text.contains(&format!("-r {SID}")), !fresh, "{nodes} nodes against a bound of 3: {text}");
            assert_eq!(text.contains("seat.devin_resume_max_nodes"), fresh, "the plan names the bound it starts fresh by: {text}");
            assert_eq!(text.contains("You are starting fresh as seat me"), fresh, "a fresh conversation takes the spawn's first turn: {text}");
        }
    }

    /// The seat's own hook record says its turn ended (IDLE: its turn end after its last call), as fleet's hooks write it.
    fn turn_ended(env: &Env) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let dir = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("counters.json"), json!({"call-at": now - 50.0, "turn-opened-at": now - 60.0, "turn-ended-at": now - 20.0}).to_string()).unwrap();
    }

    /// A turn of `me` starts while the relaunch prepares (its hooks write the open).
    fn a_turn_starts_meanwhile(env: &Env) {
        let dir = env.root.join("_global/.state/reflex-state").join(SID);
        env.host.seen.lock().unwrap().at_place = Some(Box::new(move || {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            fs::write(dir.join("counters.json"), json!({"call-at": now, "turn-opened-at": now, "turn-ended-at": now - 20.0, "opened": "meanwhile"}).to_string()).unwrap();
        }));
    }

    /// A turn that starts after a relaunch's first look is not cut: a move worth making only between turns asks again right
    /// before the stop. A move off a wall does not ask.
    #[test]
    fn a_turn_that_starts_before_the_stop_keeps_its_process_unless_the_move_is_off_a_wall() {
        let args = ["me", "--no-drain", "--no-first-turn"].map(str::to_owned);
        for (tag, between, starts) in [("turn-starts", true, true), ("turn-ended", true, false), ("off-a-wall", false, true)] {
            let env = Env::new(tag, "", false, true, json!({}));
            turn_ended(&env);
            if starts { a_turn_starts_meanwhile(&env); }
            let (ans, runs) = if between { env.duty.relaunch_between_turns_as_kernel("mover", &args) } else { env.duty.relaunch_as_kernel("mover", &args) };
            let said = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join("\n");
            let ev = env.events();
            if between && starts {
                assert_eq!((ans.rc, &ev, env.old_alive(), runs), (1, &vec![], true, Some(true)), "{tag}: {said}");
                assert!(said.contains("a turn started") && said.contains("nothing was typed, stopped or started"), "{tag}: {said}");
                let left = fs::read_dir(env.root.join("_global/fleetd-front/seats")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".pending"));
                assert!(!left, "{tag}: a refused move leaves no relaunch to replay");
            } else {
                assert_eq!((ans.rc, &ev[..]), (0, &["stop pane-1".to_owned(), "start old_alive=false".to_owned()][..]), "{tag}: {said}");
            }
        }
    }

    #[test]
    fn the_last_stop_check_reads_past_a_hookless_seats_cached_quiet_pane() {
        use std::os::unix::fs::PermissionsExt;
        let mut env = Env::new("quiet-cache-at-stop", "", false, true, json!({"fleetd.request_spawn": false}));
        env.duty.timings.pane_list_max_age_s = Some(300.0);
        let global = env.root.join("_global");
        let (exe, listed) = (env.root.join("orca"), env.root.join("listed"));
        let screen = env.root.join("screen");
        fs::write(&screen, json!({"ok": true, "result": {"terminal": {"tail": ["busy"]}}}).to_string()).unwrap();
        fs::write(&exe, format!("#!/bin/sh\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n", listed.display(), screen.display())).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = global.join("settings.json");
        let mut words: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        words["seats.orca_exe"] = json!(exe);
        words["seats.orca_user_data"] = json!(env.root.join("no-orca"));
        fs::write(&settings, words.to_string()).unwrap();
        env.duty.register().update_map("me", |record| { record.insert("pane_host".into(), json!("orca")); true }).unwrap();
        let write_list = move |age: f64| fs::write(&listed, json!({"ok": true, "result": {"terminals": [{"handle": "pane-1",
            "connected": true, "lastOutputAt": (crate::record::now_epoch() - age) * 1000.0}]}}).to_string()).unwrap();
        write_list(60.0);
        let (_, before) = env.duty.verdict("me").unwrap();
        assert_eq!(before.turn.as_word(), Some(crate::state::TURN_BETWEEN), "{:?}", before.details);
        env.host.seen.lock().unwrap().at_place = Some(Box::new(move || write_list(0.0)));
        let args = ["me", "--no-drain", "--no-first-turn"].map(str::to_owned);
        let (ans, _) = env.duty.relaunch_between_turns_as_kernel("mover", &args);
        assert_eq!((ans.rc, env.old_alive(), env.events()), (1, true, vec![]), "{:?} {:?}", ans.lines, ans.notes);
        assert!(ans.lines.iter().chain(&ans.notes).any(|l| l.contains("a turn started")), "{:?} {:?}", ans.lines, ans.notes);
    }

    /// The plain relaunch of a vendor seat stops it for the same reason, so it asks again at the same place.
    #[test]
    fn a_vendor_drain_types_nothing_into_a_turn_that_started_before_its_stop() {
        let env = Env::new("drain-race", "", true, false, json!({}));
        turn_ended(&env);
        a_turn_starts_meanwhile(&env);
        let (rc, text) = env.relaunch(&[]);
        assert_eq!((rc, env.events(), env.old_alive()), (1, vec![], true), "{text}");
        assert!(text.contains("a turn started"), "{text}");
    }

    #[test]
    fn relaunch_drain_over_a_live_process_starts_nothing() {
        let env = Env::new("drain", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("queued") && text.contains("nothing was typed") && text.contains("600s"), "{text}");
        assert!(ev.is_empty(), "nothing typed, stopped or started: {ev:?}");
        assert!(env.old_alive());
        let doc = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").expect("the drain is queued");
        assert_eq!(doc.get(crate::relaunchqueue::TURN_END), Some(&json!(true)), "{doc:?}");
        assert!(crate::relaunchqueue::phrase(&doc).contains("nothing typed"), "{doc:?}");
    }

    /// Between turns the plain relaunch of a vendor seat ends it by its family's own exit (devin's `/exit`, its catalog row)
    /// and starts it, in that order, with no queue.
    #[test]
    fn relaunch_drain_of_a_vendor_seat_between_turns_types_its_family_exit_then_starts() {
        let env = Env::new("drain-idle", "", true, false, json!({}));
        turn_ended(&env);
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("its turn had ended"), "{text}");
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        assert!(exit < start && ev[start] == "start old_alive=false", "{ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "no queue is left");
    }

    /// The queued drain fires at the turn end on the seat waker's look: mid-turn it waits, typing nothing; once the turn
    /// ended it types the family's exit and starts the seat.
    #[test]
    fn a_queued_vendor_drain_fires_on_the_wakers_look_once_its_turn_ends() {
        let env = Env::new("drain-fire", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(env.events().is_empty() && said.iter().any(|l| l.contains("its turn has not ended")), "{said:?} {:?}", env.events());
        turn_ended(&env);
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {ev:?}");
        let exit = index(&ev, "send \"/exit\" enter=true").unwrap_or_else(|| panic!("no exit was typed: {ev:?}"));
        assert!(index(&ev, "start").is_some_and(|s| exit < s), "{ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "the queue is done");
    }

    /// The old process holds agy conversation [`SID`] (its presence lock), whose live subagents the duty's census counts
    /// from the answer; -1 is a census that does not read.
    fn holds_subagents(env: &mut Env) -> Arc<std::sync::atomic::AtomicI64> {
        let agy = env.root.join("agy");
        let transcript = agy.join("brain").join(SID).join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{}\n").unwrap();
        fs::create_dir_all(env.host.old_proc.join("fd")).unwrap();
        std::os::unix::fs::symlink(agy.join("presence").join(format!("{SID}.lock")), env.host.old_proc.join("fd/9")).unwrap();
        let live = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let read = Arc::clone(&live);
        env.duty.live_subagents = Some(Arc::new(move |_: &str, _: &str, _: f64| u64::try_from(read.load(Ordering::SeqCst)).map_err(|_| "unread".to_owned())));
        live
    }

    #[test]
    fn a_vendor_drain_never_fires_while_a_helper_of_its_process_runs() {
        let mut env = Env::new("drain-helper", "", true, false, json!({}));
        let live = holds_subagents(&mut env);
        turn_ended(&env);
        let (rc, text) = env.relaunch(&[]);
        assert!(rc == 0 && text.contains("queued") && text.contains("1 live subagent(s)"), "{rc} {text}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("1 live subagent(s)")), "{said:?}");
        assert!(env.duty.queued_relaunches_as_kernel().is_empty(), "the hold is said once");
        live.store(-1, Ordering::SeqCst);
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("UNKNOWN")), "an unread count is never none: {said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        // A held conversation whose transcript cannot be read is also unknown, not zero.
        let transcript = env.root.join("agy/brain").join(SID).join(".system_generated/logs/transcript.jsonl");
        fs::remove_file(&transcript).unwrap();
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("UNKNOWN") && l.contains("transcript")), "{said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        fs::write(transcript, "{}\n").unwrap();
        live.store(0, Ordering::SeqCst);
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {:?}", env.events());
        assert!(!env.old_alive(), "{:?}", env.events());
    }

    /// The store's count of the held conversation holds the drain, unread as well; none lets it fire.
    // danger: lost-data: the work of every subagent a Devin seat still runs when its restart fires
    #[test]
    fn a_devin_drain_never_fires_while_a_subagent_of_its_conversation_runs() {
        let mut env = Env::new("drain-devin", "", true, false, json!({}));
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let store = env.root.join("data").join(crate::devinstore::STORE);
        let locks = store.parent().unwrap().join(crate::devinstore::LOCKS);
        fs::create_dir_all(&locks).unwrap();
        let con = rusqlite::Connection::open(&store).unwrap();
        con.execute_batch("create table sessions (id text primary key, working_directory text not null);").unwrap();
        con.execute("insert into sessions values (?1, ?2)", [SID, &env.root.join("repo").to_string_lossy()]).unwrap();
        drop(con);
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["agent_cmd"] = json!(format!("env XDG_DATA_HOME={} devin", env.root.join("data").display()));
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let live = Arc::new(std::sync::atomic::AtomicI64::new(2));
        let (read, at) = (Arc::clone(&live), store.clone());
        env.duty.devin_subagents = Some(Arc::new(move |path: &std::path::Path, session: &str, _: Option<f64>| {
            assert_eq!(path, at.as_path(), "the seat's own store");
            if session == "second" { return Ok(1); }
            assert_eq!(session, SID, "the seat's own conversation");
            u64::try_from(read.load(Ordering::SeqCst)).map_err(|_| "unread".to_owned())
        }));
        turn_ended(&env);
        let (rc, text) = env.relaunch(&[]);
        assert!(rc == 0 && text.contains("queued") && text.contains("UNKNOWN") && text.contains("no session lock"), "a conversation nobody can name is never an empty one, whatever the record names: {rc} {text}");
        fs::write(locks.join(format!("{SID}.lock")), OLD_PID.to_string()).unwrap();
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("2 live subagent(s)")), "{said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        live.store(-1, Ordering::SeqCst);
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("UNKNOWN")), "an unread count is never none: {said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        // A second conversation under the same process, and a lock that names nobody, each hold it too.
        live.store(0, Ordering::SeqCst);
        process(&env, 891, OLD_PID, OLD_PID, &["devin"], "pipe:[1]");
        for (holder, part) in [("891", "1 live subagent(s)"), ("", "names no process")] {
            fs::write(locks.join("second.lock"), holder).unwrap();
            let said = env.duty.queued_relaunches_as_kernel();
            assert!(said.iter().any(|l| l.contains(part)) && env.events().is_empty() && env.old_alive(), "{part}: {said:?} {:?}", env.events());
        }
        fs::remove_file(locks.join("second.lock")).unwrap();
        fs::remove_dir_all(env.root.join("proc/891")).unwrap();
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {:?}", env.events());
    }

    /// Each unknown holds, whatever hides it: open files that do not list, a child whose command does not read, a
    /// census that files no pid under the seat, an agy process no presence lock names a conversation of.
    // danger: lost-data: the work of a helper or a tool call that fleet could not read, ended by a restart nobody saw it in
    #[test]
    fn a_vendor_drain_holds_whatever_it_cannot_read() {
        let queued = |env: &Env, part: &str| {
            turn_ended(env);
            let (rc, text) = env.relaunch(&[]);
            assert!(rc == 0 && text.contains("queued") && text.contains(part), "{part}: {rc} {text}");
            let said = env.duty.queued_relaunches_as_kernel();
            assert!(said.iter().any(|l| l.contains(part)) && env.events().is_empty() && env.old_alive(), "{part}: {said:?} {:?}", env.events());
        };
        let env = Env::new("unread-fds", "", true, false, json!({}));
        fs::write(env.host.old_proc.join("fd"), "").unwrap();
        queued(&env, "the open files of process");

        let env = Env::new("unread-child", "", true, false, json!({}));
        process(&env, 890, OLD_PID, OLD_PID, &["/bin/bash", "x"], "pipe:[1]");
        fs::remove_file(env.root.join("proc/890/cmdline")).unwrap();
        fs::create_dir(env.root.join("proc/890/cmdline")).unwrap();
        queued(&env, "its process tree did not list");

        let env = Env::new("no-seat-pids", "", true, false, json!({}));
        env.census.lock().unwrap().by_seat.clear();
        process(&env, 890, OLD_PID, OLD_PID, &["/bin/bash", "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh", "fab", "gate"], "pipe:[1]");
        queued(&env, "tool call pid 890");
        let record = json!({"seat": "me", "cli": "devin"});
        let why = crate::seatmem::processes_work(&env.duty, record.as_object().unwrap(), &[]).unwrap_err();
        assert!(why.contains("UNKNOWN"), "no pid to ask is no answer: {why}");
        let why = crate::seatmem::processes_work(&env.duty, json!({"seat": "me"}).as_object().unwrap(), &[OLD_PID]).unwrap_err();
        assert!(why.contains("tool call pid 890") && why.contains("names no program"), "a record that names no program is no answer, and nothing it holds goes unsaid: {why}");
        // A stop refuses nothing: it says what ends with the seat before it ends it, and leaves that in the seat's log.
        let (rc, text) = env.words(&["seat", "stop", "me", "--dry-run"]);
        assert!(rc == 0 && text.contains("ends with it") && text.contains("tool call pid 890") && env.old_alive(), "{rc} {text}");
        let (_, text) = env.words(&["seat", "stop", "me"]);
        let log = fs::read_to_string(env.duty.state_root.join("seats/me.relaunch.log")).unwrap();
        assert!(log.contains("fleet seat stop: this ends with it") && log.contains("tool call pid 890") && !env.events().is_empty(), "{text}: {log}");

        // An agy process with no lock: its helpers are counted by the conversation nobody can name.
        let agy = json!({"seat": "me", "harness": "vendor-cli", "cli": "agy", "agent_cmd": "agy"});
        let mut env = Env::new("no-lock", "", true, false, json!({}));
        let why = crate::seatmem::processes_work(&env.duty, agy.as_object().unwrap(), &[OLD_PID]).unwrap_err();
        assert!(why.contains("UNKNOWN") && why.contains("presence lock"), "{why}");
        let live = holds_subagents(&mut env);
        live.store(0, Ordering::SeqCst);
        assert_eq!(crate::seatmem::processes_work(&env.duty, agy.as_object().unwrap(), &[OLD_PID]), Ok(()), "one that is named and holds none is at rest");
    }

    #[test]
    fn a_queued_vendor_drain_past_its_bound_stays_queued_naming_its_surviving_pid_until_a_real_restart() {
        let mut env = Env::new("drain-bound", "", true, false, json!({}));
        env.duty.timings.relaunch_drain_s = Some(0.0);
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        let records = env.root.join("_global/fleetd-front/seats");
        let mut queued = crate::relaunchqueue::read(&records, "me").expect("queued record written");
        let queued_at = queued[crate::relaunchqueue::QUEUED_AT].as_f64().unwrap();
        queued.insert(crate::relaunchqueue::QUEUED_AT.into(), json!(queued_at - 10.0));
        crate::relaunchqueue::write(&records, "me", &queued).unwrap();
        let said = env.duty.queued_relaunches_as_kernel();
        let pid = format!("pid {OLD_PID} still runs");
        assert!(said.iter().any(|l| l.contains(&pid) && l.contains("stays queued")), "{said:?}");
        assert!(!said.iter().any(|l| l.contains("gave up") || l.contains("fired")), "{said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "nothing typed, stopped or started: {:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("a drain whose pid survives stays queued");
        let status = crate::relaunchqueue::phrase(&doc);
        assert!(status.contains(&pid) && status.contains(&format!("pid {OLD_PID} runs")), "{status}");
        assert!(env.duty.queued_relaunches_as_kernel().is_empty(), "the overdue drain is said once");
        // The turn ends: the family's exit is typed, the old pid ends, a new program starts, and only then is it done.
        turn_ended(&env);
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {ev:?}");
        assert!(!env.old_alive() && index(&ev, "start").is_some(), "{ev:?}");
        assert!(crate::relaunchqueue::read(&records, "me").is_none(), "a real restart clears the queue");
    }

    #[test]
    fn a_queued_vendor_drain_whose_process_was_ended_by_hand_starts_on_the_next_look() {
        let env = Env::new("drain-killed", "", true, false, json!({}));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        let said = env.duty.queued_relaunches_as_kernel();
        assert!(said.iter().any(|l| l.contains("its turn has not ended")), "{said:?}");
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        { let mut census = env.census.lock().unwrap(); census.rows.clear(); census.by_seat.clear(); }
        let said = env.duty.queued_relaunches_as_kernel();
        let ev = env.events();
        assert!(said.iter().any(|l| l.contains("queued relaunch fired")), "{said:?} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(), ["start old_alive=false"], "{ev:?}");
        assert!(!ev.iter().any(|e| e.starts_with("send")), "nothing typed into the dead pane: {ev:?}");
        assert!(crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").is_none(), "the start clears the queue");
    }

    /// `me` as a pi seat (the pi-local launcher, its catalog row: exit `/quit`, no first-turn argv), its waiter armed in the
    /// census when its pane is typed `fleet seat boot-brief --rearm`.
    fn pi(tag: &str, settings: Value) -> Env {
        let env = Env::new(tag, "", true, false, settings);
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut seat: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let run = env.root.join("pi-run");
        fs::create_dir_all(run.join("session")).unwrap();
        fs::write(run.join("session/session.jsonl"), format!("{}\n", json!({"type": "session", "id": SID}))).unwrap();
        seat["family"] = json!("qwen4");
        seat["model"] = json!("qwen4-35b-a3b");
        seat.as_object_mut().unwrap().remove("cli");
        seat["agent_cmd"] = json!(format!("python3 -I /opt/pi-local/pi_local.py seat --config-dir {} /opt/pi-local/recipe.json {}",
            env.root.join("pi-config").display(), run.display()));
        fs::write(&path, seat.to_string()).unwrap();
        let mut seen = env.host.seen.lock().unwrap();
        seen.exit_word = Some("/quit".into());
        seen.arm = Some(Arc::clone(&env.census));
        drop(seen);
        env
    }

    /// What seat-events reads of this estate, mapped as the front maps it, and the rows it posts.
    struct Rows<'a> { duty: &'a SeatsDuty, posts: std::cell::RefCell<Vec<String>> }

    impl crate::seatevents::Seams for &Rows<'_> {
        fn names(&self) -> Vec<String> { vec!["me".into()] }
        fn record(&self, seat: &str) -> Option<Map<String, Value>> { self.duty.register().get_map(seat).ok().flatten() }
        fn verdict(&self, seat: &str, _now: f64) -> Result<crate::seatevents::SeatRead, String> {
            let (v, f) = self.duty.verdict(seat)?;
            Ok(crate::seatevents::SeatRead { state: v.state.into(), reason: v.reason, saved_false: f.saved == crate::Fact::Bool(false), ..Default::default() })
        }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { vec!["boss".into()] }
        fn post(&self, _room: &str, text: &str, _key: &str) -> Result<bool, String> { self.posts.borrow_mut().push(text.into()); Ok(true) }
        fn push(&self, _body: &str, _title: &str, _r: &str) -> Option<Result<bool, String>> { None }
        /// The estate's own queue: `duty.state_root/seats` is where a relaunch ask stands.
        fn restart_asked(&self, seat: &str) -> Option<String> {
            let records = self.duty.state_root.join("seats");
            crate::relaunchqueue::promised(&records, seat).then(|| crate::relaunchqueue::read(&records, seat)).flatten()
                .map(|q| crate::relaunchqueue::phrase(&q))
        }
        /// The ask behind a seat's down reading when a restart WAS ASKED FOR but never came back, through the one
        /// reader of the estate's own queue.
        fn restart_not_back(&self, seat: &str) -> Option<String> {
            let records = self.duty.state_root.join("seats");
            crate::relaunchqueue::not_back(&records, seat)
        }
        fn resume(&self, _seat: &str) -> Result<bool, String> { Ok(false) }
    }

    /// One process of the fake /proc: its name and its parent.
    fn proc_entry(env: &Env, pid: i32, comm: &str, ppid: i32) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut stat = vec!["S".to_owned(), ppid.to_string()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["60".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
    }

    /// A pi seat whose person closed its tab: its recorded process is gone, the waiter its bridge had started detached runs
    /// on under the service manager, and it was seen in chat a moment before. The live set still names it.
    fn pi_closed(tag: &str) -> Env {
        let mut env = pi(tag, json!({}));
        let now = crate::record::now_epoch();
        env.duty.register().update_map("me", |rec| {
            rec.insert("session_pid".into(), json!(OLD_PID));
            rec.insert("session_pid_identity".into(), json!("proc:50"));
            rec.insert("started_at".into(), json!(now - 3600.0));
            true
        }).unwrap();
        let live = env.root.join("_global/.state/resume-live-set");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("this-boot.json"), json!({"seats": {"me": {"session": SID, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)}}}).to_string()).unwrap();
        let chat = env.root.join("chat");
        fs::create_dir_all(chat.join("state/seen")).unwrap();
        fs::write(chat.join("state/seen").join(format!(".seen.{}", crate::gather::seat_key("me"))), "").unwrap();
        env.duty.chat_dir = Some(chat);
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        proc_entry(&env, WAITER_PID, "fleet", 700);
        proc_entry(&env, 700, "bash", 600);
        proc_entry(&env, 600, "systemd", 1);
        let mut census = Census::default();
        census.waiters.insert("me".into(), vec![WAITER_PID]);
        *env.census.lock().unwrap() = census;
        env
    }

    /// The list asks the start's own question ([`super::start::folder_gone`]) for a crashed seat and a resting one.
    #[test]
    fn a_stopped_seat_whose_folder_is_gone_is_not_said_to_wake() {
        let env = pi_closed("list-folder-gone");
        let work = env.root.join("repo");
        let live = env.root.join("_global/.state/resume-live-set/this-boot.json");
        for state in [crate::state::CRASHED, crate::state::ASLEEP] {
            if state == crate::state::ASLEEP { fs::remove_file(&live).unwrap(); }
            let (rc, text) = env.seat(&["list"]);
            assert!(rc == 0 && text.contains(crate::state::shown(state)) && text.contains("a wake restores it exactly"), "{state}: {text}");
            fs::remove_dir(&work).unwrap();
            let (rc, text) = env.seat(&["list"]);
            assert!(rc == 0 && text.contains(crate::state::shown(state)) && !text.contains("restores it exactly"), "{state}: {text}");
            for word in [work.to_str().unwrap(), "is not there", "fleet seat set me --cwd"] {
                assert!(text.contains(word), "{state}: the list must say {word}: {text}");
            }
            fs::create_dir(&work).unwrap();
        }
    }

    // danger: reached-people: fleet opens an agent again that a person closed, or a second copy of one a restart is bringing back.
    #[test]
    fn a_crash_is_resumed_only_where_its_own_window_still_stands() {
        let env = Env::new("resume-window", "", true, true, json!({"seats.seat_wake": true, "seats.boot_resume_mode": "auto"}));
        env.end_old_proc();
        *env.census.lock().unwrap() = Census::default();
        let starts = || env.host.seen.lock().unwrap().starts.len();
        let why = env.duty.resume_as_seat_events("me").unwrap_err();
        assert!(why.contains("its window is gone") && starts() == 0, "no window of its own is listed: {why}");
        // The program ended, its window stands.
        env.panes.lock().unwrap().push(PaneInfo { handle: "pane-1".into(), alive: false, leader: None, title: None });
        let hold = env.root.join("_global/.state").join(crate::wake::live_set::HOLD_MARKER);
        fs::write(&hold, "").unwrap();
        let why = env.duty.resume_as_seat_events("me").unwrap_err();
        assert!(why.contains("a hold on every automatic start") && starts() == 0, "{why}");
        fs::remove_file(&hold).unwrap();
        let got = env.duty.resume_as_seat_events("me");
        assert!(got == Ok(true) && starts() == 1, "{got:?}, {} start(s)", starts());
    }

    // danger: reached-people: a stranger's only agent was killed; five minutes later every page called it at rest and offered no way to start it.
    #[test]
    fn an_agent_nobody_stopped_reads_down_until_it_runs_is_stopped_or_rests() {
        use crate::waketick::Live;
        let env = pi_closed("down-stays");
        let (global, boot) = (env.root.join("_global"), crate::waketick::host_boot_id().unwrap());
        let sets = global.join(".state/resume-live-set");
        fs::rename(sets.join("this-boot.json"), sets.join(format!("{boot}.json"))).unwrap();
        let (now, none) = (crate::record::now_epoch(), Live::new());
        let look = |boot: &str, live: &Live, after: f64| crate::waketick::write_live_set(&global, boot, None, live, true, &std::collections::BTreeSet::new(), now + after);
        let line = || env.seat(&["list"]).1.lines().find(|l| l.starts_with("me ")).unwrap().to_owned();
        let down = |when: &str| { let line = line(); assert!(line.contains(" Down ") && line.contains("meant to be awake"), "{when}: {line}"); };
        let rests = |when: &str| { let line = line(); assert!(line.contains(" At rest ") && !line.contains("meant to be awake"), "{when}: {line}"); };
        down("right after");
        for after in [300.0, 600.0, 90_000.0] {
            let said = look(&boot, &none, after);
            down(&format!("{after} s after, {said}"));
        }
        assert_eq!(env.duty.boot_eval("me", &Census::default()).unwrap().0, crate::state::ASLEEP, "no pass starts what a person may have closed");
        // Put to rest by a person, and that rest over.
        let rest = global.join(".state/seat-rest/me.json");
        fs::create_dir_all(rest.parent().unwrap()).unwrap();
        fs::write(&rest, json!({"v": 1, "seat": "me", "by": "lead", "because": "enough for today", "at": now - 1.0, "until": null}).to_string()).unwrap();
        rests("put to rest");
        fs::remove_file(&rest).unwrap();
        down("its rest is over and it does not run");
        // The next boot knows it too, and a run ends it: what is stopped after that was stopped.
        look("next-boot", &none, 91_000.0);
        let ended = |boot: &str| serde_json::from_slice::<Value>(&fs::read(sets.join(format!("{boot}.json"))).unwrap()).unwrap()["ended"].clone();
        assert!(ended("next-boot")["me"].is_object(), "{}", ended("next-boot"));
        fs::remove_file(sets.join("next-boot.json")).unwrap();
        look(&boot, &Live::from([("me".to_owned(), vec![None])]), 92_000.0);
        assert!(ended(&boot)["me"].is_null(), "{}", ended(&boot));
        look(&boot, &none, 93_000.0);
        env.duty.register().update_map("me", |rec| { rec.insert(crate::wake::rest::STOPPED.into(), json!({"by": "lead", "at": "2026-12-30T21:41:00Z"})); true }).unwrap();
        rests("stopped");
    }

    /// THE 40 MINUTES: a pi seat's tab was closed at 12:29am and it read "not called dead" until 1:09am, because the
    /// waiter its bridge had started detached outlived it and stood as proof of life; then its row said "nothing is
    /// saved" and named a spawn, while its launcher's session file held the whole conversation. It reads Crashed and
    /// saved on the first look, still does once the live-set look has cleared its dead pid, and has one row naming the
    /// resume.
    // danger: reached-people: a person who pressed restart reads Unknown, or another asker and time, in the middle of it.
    #[test]
    fn a_pi_seat_whose_program_ended_reads_crashed_and_saved_past_the_waiter_it_left() {
        let env = pi_closed("pi-closed");
        let rows = Rows { duty: &env.duty, posts: Default::default() };
        let cfg = crate::seatevents::Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let global = env.root.join("_global");
        for (look, at) in [("before the live-set look", 1000.0), ("after it", 1300.0)] {
            let (v, f) = env.duty.verdict("me").unwrap();
            assert_eq!(v.state, crate::state::CRASHED, "{look}: {} {:?}", v.reason, f.details);
            assert_eq!(f.saved, crate::Fact::Bool(true), "{look}: {:?}", f.details);
            assert!(v.reason.contains("a wake restores it exactly"), "{look}: {}", v.reason);
            crate::seatevents::Owner::new(&global, &rows).pass_once(at, &cfg).unwrap();
            let census = env.duty.walk_census();
            env.duty.refresh_processes(&census, &Default::default());
        }
        assert!(env.duty.register().get_map("me").unwrap().unwrap()["session_pid"].is_null(), "the look cleared the dead pid");
        let posts = rows.posts.borrow();
        assert_eq!(posts.len(), 1, "one crash, one row: {posts:?}");
        assert!(posts[0].ends_with("Relaunch: fleet seat resume me"), "{posts:?}");
        drop(posts);
        // The same gone process after fleet typed its exit: a person reads the restart, the starter and watchers a crash.
        let records = env.root.join("_global/fleetd-front/seats");
        let now = crate::record::now_epoch();
        let queue = |typed: Option<f64>| {
            let mut doc = crate::relaunchqueue::record("me", &[], "lead", "t", "h", "/exit", &Default::default(), false);
            if let Some(at) = typed { doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(at)); }
            crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        };
        for (typed, state, says) in [
            (Some(now), crate::state::RESTARTING, "it is restarting since "),
            (Some(now - 3600.0), crate::state::CRASHED, "did not come back"),
            (None, crate::state::CRASHED, "meant to be awake"),
        ] {
            queue(typed);
            for verb in [&["list"][..], &["where", "me"], &["state", "me"]] {
                let (rc, text) = env.seat(verb);
                assert!(rc == 0 && text.contains(crate::state::shown(state)), "{verb:?} {state}: {text}");
                if verb != ["where", "me"] || typed.is_some() { assert!(text.contains(says), "{verb:?} {says}: {text}"); }
            }
            assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::CRASHED, "the starter's read, {typed:?}");
            // seat-health's crash list: a restart inside its time is none of its crashes (the page read Stuck off it).
            let record = env.duty.register().get_map("me").unwrap().unwrap();
            let (read, why) = env.duty.boot_eval_with_record("me", "me", &record, &env.duty.walk_census(), &mut env.duty.fact_pass());
            assert_eq!(read, state, "the health look's read, {typed:?}: {why}");
        }
        // The new process is born and not yet told apart: a restart inside its time explains that, nothing else does.
        env.census.lock().unwrap().names_unproven.insert("me".into(), "a process under its former name did not read".into());
        for (typed, state) in [(Some(now), crate::state::RESTARTING), (Some(now - 3600.0), crate::state::UNKNOWN), (None, crate::state::UNKNOWN)] {
            queue(typed);
            for verb in [&["list"][..], &["where", "me"], &["state", "me"]] {
                let (rc, text) = env.seat(verb);
                assert!(rc == 0 && text.contains(crate::state::shown(state)), "unresolved {verb:?} {typed:?} {state}: {text}");
            }
            assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::UNKNOWN, "the starter's read, unresolved, {typed:?}");
        }
        // One restart, one beginning and one asker: the intent carries the typed queue's.
        let resident = crate::wake::relaunch::current_resident(&env.duty.proc_root);
        let mut doc = crate::relaunchqueue::record("me", &[], "fleet-demokd-expert", "t", "h", "/exit", &Default::default(), false);
        doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(now - 65.0));
        crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        let intent = crate::wake::relaunch::write_intent(&records, "me", &[], "seat-wake", false, &resident).unwrap();
        crate::relaunchqueue::remove(&records, "me");
        let first = format!("it is restarting since {}, asked by fleet-demokd-expert", crate::record::epoch_ts(now - 65.0).unwrap());
        let (rc, text) = env.seat(&["state", "me"]);
        assert!(rc == 0 && text.contains(&first), "{first}: {text}");
        // The start is made and took both away (8:12:49 to 8:12:58 PM: Unknown, "seen in chat 101 s ago"): until the new
        // process answers it is still that restart.
        crate::wake::relaunch::note_restarted(&env.duty.register(), &records, "me", &intent);
        fs::remove_file(&intent).unwrap();
        let (rc, text) = env.seat(&["state", "me"]);
        assert!(rc == 0 && text.contains(&first), "after the start, {first}: {text}");
        let home = env.root.join("answer-home");
        fs::create_dir_all(home.join("projects/p")).unwrap();
        let said = json!({"type": "assistant", "timestamp": crate::record::now_ts(), "message": {"model": "claude-opus-5-6"}});
        fs::write(home.join("projects/p").join(format!("{SID}.jsonl")), format!("{said}\n")).unwrap();
        for (ago, asked, answers, state) in [
            (5.0, 70.0, true, crate::state::RESTARTING),
            (120.0, 185.0, false, crate::state::RESTARTING),
            (120.0, 185.0, true, crate::state::UNKNOWN),
            (700.0, 765.0, false, crate::state::UNKNOWN),
        ] {
            env.duty.register().update_map("me", |rec| {
                rec.insert("started_at".into(), json!(now - ago));
                rec.insert(crate::wake::relaunch::RESTARTED.into(), json!({"since": now - asked, "by": "fleet-demokd-expert", "started": now - ago}));
                if answers {
                    rec.insert("harness".into(), json!("claude-native"));
                    rec.insert("config_home".into(), json!(home.to_str().unwrap()));
                    rec.insert("session".into(), json!(SID));
                } else {
                    rec.remove("config_home");
                }
                true
            }).unwrap();
            let (rc, text) = env.seat(&["state", "me"]);
            assert!(rc == 0 && text.contains(state), "started {ago} s ago, answered {answers}: {state}: {text}");
        }
    }

    // danger: reached-people: a person reads Restarting or Crashed for a seat they stopped on purpose, and a waker reads a
    // restart still owed where none is.
    #[test]
    fn a_seat_stopped_on_purpose_with_a_typed_restart_queue_reads_the_stop() {
        let env = pi_closed("pi-stopped-queued");
        env.duty.register().update_map("me", |rec| {
            rec.insert(crate::wake::rest::STOPPED.into(), json!({"by": "lead", "at": crate::wake::rest::epoch_ts(crate::record::now_epoch() - 60.0)}));
            true
        }).unwrap();
        let records = env.root.join("_global/fleetd-front/seats");
        let mut doc = crate::relaunchqueue::record("me", &[], "lead", "t", "h", "/exit", &Default::default(), false);
        doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(crate::record::now_epoch() - 30.0));
        crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        let (rc, text) = env.seat(&["state", "me"]);
        assert!(rc == 0 && text.contains(crate::state::shown(crate::state::ASLEEP)) && text.contains("stopped on purpose by lead"), "{rc} {text}");
        assert!(!text.contains(crate::state::RESTARTING) && !text.contains(crate::state::shown(crate::state::CRASHED)) && !text.contains("did not come back"), "{text}");
        for verb in [&["list"][..], &["where", "me"]] {
            let (rc, text) = env.seat(verb);
            assert!(rc == 0 && !text.contains(crate::state::RESTARTING) && !text.contains(crate::state::shown(crate::state::CRASHED)) && !text.contains("did not come back"), "{verb:?} {text}");
        }
        assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::ASLEEP, "the starter's read");
    }

    /// The same stale queue on the waker's side: `fleet seat stop` removes a relaunch queued before it (the down's own
    /// rule, duty/downup.rs), and a queue that outlives the removal — queued before the stop, or written by a hand in
    /// between — is dropped by the look instead of firing the seat the stop put down. Red on main: the stop left the
    /// queue standing and the look fired it.
    // danger: revert: a relaunch queued before the stop fires and brings the stopped seat back, undoing the stop.
    #[test]
    fn a_stop_removes_a_queued_relaunch_and_the_look_drops_a_straggler() {
        let env = Env::new("stop-drops-queue", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&[]);
        assert!(rc == 0 && env.queued(), "{rc} {text}");
        let (rc, text) = env.words(&["seat", "stop", "me"]);
        assert!(rc == 0 && text.contains("me stopped"), "{rc} {text}");
        assert!(!env.queued(), "the stop leaves no queued relaunch: {text}");
        assert!(!env.old_alive(), "the stop ended the process");
        // A queue written after the stop — the straggler the look exists for — never fires.
        let records = env.root.join("_global/fleetd-front/seats");
        let doc = crate::relaunchqueue::record("me", &[], "lead", "t", "h", "/exit", &Default::default(), false);
        crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("its queued relaunch was dropped") && s.contains("stopped on purpose")), "{said:?}");
        assert!(!env.queued() && env.events().iter().all(|e| !e.starts_with("start ")), "{:?}", env.events());
    }

    /// What still keeps such a seat from being called dead: a waiter under a program the census has no name for, and a
    /// chat beat newer than the look that found its process gone.
    #[test]
    fn a_waiter_under_a_live_program_or_a_later_chat_beat_still_holds_a_seat_off_dead() {
        let env = pi_closed("pi-held");
        proc_entry(&env, 600, "some-agent", 1);
        assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::UNKNOWN, "its waiter's parent may be the seat");
        *env.census.lock().unwrap() = Census::default();
        assert_eq!(env.duty.verdict("me").unwrap().0.state, crate::state::CRASHED, "control: nothing of it is left");
        env.duty.refresh_processes(&Census::default(), &Default::default());
        let beat = env.root.join("chat/state/seen").join(format!(".seen.{}", crate::gather::seat_key("me")));
        fs::File::options().write(true).open(beat).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.state == crate::state::UNKNOWN && v.reason.contains("seen in chat"), "{}: {}", v.state, v.reason);
        // The same seat named a guest runs on another computer: no process of it here is neither a crash nor unknown.
        let gates = env.root.join("remote-seat/gates");
        fs::create_dir_all(&gates).unwrap();
        fs::write(gates.join("me.json"), "{}").unwrap();
        let path = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        settings["seats.guest_sessions"] = json!(["me=3"]);
        fs::write(&path, settings.to_string()).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.state == crate::state::ELSEWHERE && v.reason.contains("last heard from 0m ago"), "{}: {}", v.state, v.reason);
        let (rc, text) = env.seat(&["list"]);
        assert!(rc == 0 && text.contains(crate::state::ELSEWHERE) && !text.contains(crate::state::CRASHED), "{text}");
        let (rc, text) = env.seat(&["where", "me"]);
        assert!(rc == 0 && text.contains("— runs on another computer;") && !text.contains("not running"), "{text}");
        // The computer the fleet keeps for it is its gate file's `run.node`, the file the wake command reads, named by
        // `seat where` and by the reason every reader of the verdict reads (the capacity board's live word comes from
        // the same classifier).
        fs::write(gates.join("me.json"), json!({"run": {"node": "node-a"}}).to_string()).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.reason.contains("runs on node-a;") && v.reason.contains("it has no window there"), "{}: {}", v.state, v.reason);
        let (rc, text) = env.seat(&["where", "me"]);
        assert!(rc == 0 && text.contains("— runs on node-a;"), "{text}");
        // While it says it waits, a session of it stands there.
        fs::write(gates.join("me.facts.json"), json!({"v": 1, "state": "waiting", "since": 0}).to_string()).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.reason.contains("it reads its messages itself; if it is gone") && !v.reason.contains("no window"), "{}: {}", v.state, v.reason);
        fs::remove_file(gates.join("me.facts.json")).unwrap();
        // A gate that holds no node names itself, never a name invented.
        fs::write(gates.join("me.json"), json!({"run": {"login": "someone"}}).to_string()).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.reason.contains("would not say which"), "{}: {}", v.state, v.reason);
        // The gate file alone makes a guest, which no message starts and no start here opens.
        settings["seats.guest_sessions"] = json!([]);
        fs::write(&path, settings.to_string()).unwrap();
        fs::write(gates.join("me.json"), json!({"project": "p", "room": "r"}).to_string()).unwrap();
        let (v, _) = env.duty.verdict("me").unwrap();
        assert!(v.state == crate::state::ELSEWHERE && v.reason.starts_with("runs on another computer; its sessions are started there"), "{}: {}", v.state, v.reason);
        let (rc, text) = env.seat(&["start", "me"]);
        assert!(rc != 0 && text.contains("me runs on another computer"), "{text}");
        assert!(matches!(env.duty.guest_start("me"), super::TypeAs::Refused(ref why) if why.contains("nothing here starts")));
        fs::remove_file(gates.join("me.json")).unwrap();
        assert_ne!(env.duty.verdict("me").unwrap().0.state, crate::state::ELSEWHERE, "control: no gate, no guest");
    }

    /// The waker's crash pass brings a closed pi seat back once, on its launcher's own line, though its waiter runs on.
    #[test]
    fn the_crash_pass_resumes_a_pi_seat_whose_program_ended() {
        let env = pi_closed("pi-crash-pass");
        let now = crate::record::now_epoch();
        let cfg = crate::wake::boot::PassConfig { btime: Some(now), now, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let (rows, _) = crate::waketick::mass_crash_acts(&env.duty, "a-boot", &cfg, &["me".to_owned()], false);
        let seen = env.host.seen.lock().unwrap();
        assert_eq!(seen.starts.len(), 1, "{rows:?}");
        assert!(seen.starts[0].line.contains("pi_local.py seat"), "{}", seen.starts[0].line);
    }

    /// TOOTH: a pi relaunch's plan names its drain (its family's `/quit`) and its first turn typed into the new pane, and
    /// `--first-turn` is taken for a family whose argv carries none: it is typed, never put on argv.
    #[test]
    fn a_pi_relaunch_plan_names_its_drain_and_its_typed_first_turn() {
        let env = pi("pi-plan", json!({}));
        let (rc, text) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("drain: a live process waits for its turn to end") && text.contains("/quit"), "{text}");
        assert!(text.contains("first turn (typed into its new pane") && text.contains("boot-brief --rearm"), "{text}");
        let (rc, text) = env.relaunch(&["--dry-run", "--first-turn", "HELLO-PI"]);
        assert_eq!(rc, 0, "--first-turn is taken for pi: {text}");
        let mut lines = text.lines();
        assert!(!lines.next().unwrap_or("").contains("HELLO-PI"), "the typed turn never rides argv: {text}");
        assert!(text.contains("first turn (typed into its new pane") && text.contains("HELLO-PI"), "{text}");
        let (rc, text) = env.relaunch(&["--dry-run", "--now"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("drain: none (--now): Escape, then /quit"), "{text}");
        assert!(env.events().is_empty(), "a plan types nothing: {:?}", env.events());
    }

    #[test]
    fn a_relaunched_pi_seat_gets_its_first_turn_typed_and_ends_listening() {
        let mut env = pi("pi-listen", json!({"beacons.rearm_verify_s": 20}));
        env.duty.timings.pane_busy_s = Some(0.05);
        turn_ended(&env);
        let (rc, text) = env.relaunch(&["--now"]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        assert!(text.contains("first turn: typed into pane pane-new once it reads between turns"), "{text}");
        assert!(
            env.wait_seen(Duration::from_secs(15), |s| s.events.iter().any(|e| e.contains("boot-brief --rearm"))),
            "its first turn was never typed: {:?}",
            env.events()
        );
        let ev = env.events();
        let quit = index(&ev, "send \"/quit\" enter=true").unwrap_or_else(|| panic!("pi's exit was not typed: {ev:?}"));
        let start = index(&ev, "start").unwrap_or_else(|| panic!("nothing was started: {ev:?}"));
        let typed = ev.iter().position(|e| e.contains("Back after a restart") && !e.contains("fleet chat wait"))
            .unwrap_or_else(|| panic!("its first turn was not typed: {ev:?}"));
        assert!(quit < start && start < typed, "exit, start, then the typed first turn: {ev:?}");
        assert_eq!(env.host.seen.lock().unwrap().sent_to.last().map(String::as_str), Some("pane-new"), "typed into the new pane");
        let (verdict, facts) = env.duty.verdict("me").expect("the verdict reads");
        assert_eq!(verdict.state, crate::state::LISTENING, "{:?}", facts.details);
    }

/// TOOTH: the box read right after a typed first turn was still empty and read as "taken", the Enter was lost, and
/// the line stood there; the next line fleet typed went in glued to it, and where no line followed the agent never
/// began.
    #[test]
    fn a_first_turn_left_standing_in_its_box_gets_its_enter_again() {
        let mut env = pi("pi-lost-enter", json!({"beacons.rearm_verify_s": 20}));
        env.duty.timings.pane_busy_s = Some(0.2);
        turn_ended(&env);
        let line = "read your room and answer what is asked of you there";
        let (rc, text) = env.relaunch(&["--now", "--first-turn", line]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        assert!(env.wait_seen(Duration::from_secs(15), |s| s.events.iter().any(|e| e.contains(line))), "never typed: {:?}", env.events());
        env.host.seen.lock().unwrap().screen = format!("────────\n❯ {line}\n────────\n");
        assert!(env.wait_seen(Duration::from_secs(10), |s| s.events.iter().any(|e| e == "send \"\" enter=true")),
            "its Enter was not typed again: {:?}", env.events());
    }

    /// A person's first message lay 2 min 27 s.
    #[test]
    fn a_first_turn_over_before_a_look_holds_nothing_back() {
        let mut env = pi("pi-short-turn", json!({"beacons.rearm_verify_s": 30}));
        env.duty.timings.pane_busy_s = Some(20.0); // Fifteen of these pass what a test waits.
        turn_ended(&env);
        let line = "read your room and answer what is asked of you there";
        let (rc, text) = env.relaunch(&["--now", "--first-turn", line]);
        assert_eq!(rc, 0, "{text} {:?}", env.events());
        assert!(env.wait_seen(crate::testwait::HANG, |s| s.events.iter().any(|e| e.contains(line))), "never typed: {:?}", env.events());
        env.host.seen.lock().unwrap().screen = format!("❯ {line}\n\nready\n\n────────\n❯ \n────────\n");
        let log = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
        crate::testwait::until("the first turn is let go", || fs::read_to_string(&log).unwrap_or_default().contains("first turn typed into pane"));
        assert!(!env.events().iter().any(|e| e == "send \"\" enter=true"), "an Enter into an empty box: {:?}", env.events());
    }

    #[test]
    fn a_start_answers_its_clis_resume_directory_question_once() {
        let asks = " Resume this session from which directory?\n \u{276d} 1 Session's original directory\n   2 Use current directory once\n   3 Remember current directory\n \u{2191}\u{2193} select \u{b7} \u{21b5} confirm \u{b7} esc cancel\n";
        let knobs = json!({"seats.blocking_prompts": ["Resume this session from which directory? => 3 enter"]});
        for (words, screen, answered) in [
            (&["resume", "me", "--no-first-turn"][..], asks, true),
            (&["relaunch", "me", "--no-drain", "--no-first-turn"][..], asks, true),
            (&["resume", "me", "--no-first-turn"][..], "devin> ready\n", false),
        ] {
            let mut env = Env::new("cli-prompt", "", false, true, knobs.clone());
            env.duty.timings.blocking_prompt_watch_s = Some(0.2);
            env.duty.timings.pane_busy_s = Some(0.05);
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            *env.census.lock().unwrap() = Census::default();
            env.host.seen.lock().unwrap().screen = screen.to_owned();
            let (rc, text) = env.seat(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            assert!(text.contains("CLI prompts: pane pane-new is watched"), "{words:?}: {text}");
            let answer = "send \"3\\r\" enter=false";
            let log_path = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
            if answered {
                assert!(
                    env.wait_seen(crate::testwait::HANG, |s| s.events.iter().any(|e| e == answer)),
                    "{words:?}: answer was never typed: {:?}",
                    env.events()
                );
            }
            let want_log = if answered { "answered `3 enter`" } else { "no known question of its own" };
            let mut log = String::new();
            let _ = crate::testwait::seen(|| {
                log = fs::read_to_string(&log_path).unwrap_or_default();
                log.contains(want_log)
            });
            let sent = env.events().iter().filter(|e| *e == answer).count();
            assert_eq!(sent, usize::from(answered), "{words:?}: {:?}", env.events());
            if answered {
                assert_eq!(env.host.seen.lock().unwrap().sent_to.last().map(String::as_str), Some("pane-new"), "answered in the new pane");
                assert!(log.contains("answered `3 enter`"), "{words:?}: its outcome is logged: {log}");
            } else {
                assert!(log.contains("no known question of its own"), "{words:?}: prompt watch must finish cleanly: {log}");
            }
        }
    }

    /// TOOTH: `fleet seat rehome` moved a seat onto another account's home, and the `fleet seat resume` after it came up at "This session belongs to another account".
    // danger: login: a conversation is copied into an account its owner never shared it with, and no undo takes it back.
    #[test]
    fn a_start_after_a_rehome_answers_claude_codes_account_question() {
        let page = " This session belongs to another account\n\n Started as    another account\n Logged in as  seat-x@example.com\n\n \u{276f} Exit Claude Code\n   Change login\n   Copy to seat-x@example.com and continue\n\n enter to confirm \u{b7} esc to exit\n";
        let drifted: &str = &page.replace("Copy to seat-x@example.com and continue", "Share with seat-x@example.com");
        let knobs = |never: &Value, order: &[&str], row: &str| json!({"autoswitch.account_copy_never": never,
            "switchrule.fallback_order": order, "seats.blocking_prompts": [row]});
        let both: &[&str] = &["seat-a@example.com", "seat-x@example.com"];
        let named = "This session belongs to another account";
        let sharing = "This session belongs to another account => option: Share with";
        let down = "send \"\\u{1b}[B\" enter=false";
        for (words, rehomed, never, order, row, page, want_log) in [
            (&["resume", "me", "--no-first-turn"][..], true, json!([]), both, named, page, "Down on \"Exit Claude Code\" was sent"),
            (&["relaunch", "me", "--no-drain", "--no-first-turn"][..], true, json!([]), both, named, page, "Down on \"Exit Claude Code\" was sent"),
            (&["resume", "me", "--no-first-turn"][..], true, json!([]), &both[..1], named, page, "seat-x@example.com is named neither in switchrule.fallback_order nor in autoswitch.account_copy_shared"),
            (&["resume", "me", "--no-first-turn"][..], true, json!([]), &both[1..], named, page, "seat-a@example.com is named neither in switchrule.fallback_order nor in autoswitch.account_copy_shared"),
            (&["resume", "me", "--no-first-turn"][..], true, json!([]), &[], sharing, drifted, "which no row answers: a person answers it"),
            (&["resume", "me", "--no-first-turn"][..], true, json!(["project-x"]), both, named, page, "autoswitch.account_copy_never names project-x"),
            (&["resume", "me", "--no-first-turn"][..], true, json!("project-x"), both, named, page, "did not read (autoswitch.account_copy_never); nothing copied"),
            (&["resume", "me", "--no-first-turn"][..], false, json!([]), both, named, page, "no home a rehome moved it from"),
        ] {
            let mut env = Env::new("account-copy", "", false, true, knobs(&never, order, row));
            env.duty.timings.blocking_prompt_watch_s = Some(0.2);
            env.duty.timings.pane_busy_s = Some(0.05);
            fs::remove_dir_all(&env.host.old_proc).unwrap();
            *env.census.lock().unwrap() = Census::default();
            let (old, new) = (env.root.join("home-a"), env.root.join("home-b"));
            for (home, email) in [(&old, "seat-a@example.com"), (&new, "seat-x@example.com")] {
                fs::create_dir_all(home).unwrap();
                fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": email}}).to_string()).unwrap();
            }
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc["config_home"] = json!(new.to_string_lossy());
            doc["project"] = json!("project-x");
            if rehomed { doc["rehomed_from"] = json!(old.to_string_lossy()); }
            // The transcript the rehome carries, which a relaunch tops up from the home it left before it starts.
            let talk = old.join("projects").join(env.root.join("repo").to_string_lossy().replace(['/', '.'], "-"));
            fs::create_dir_all(&talk).unwrap();
            fs::write(talk.join(format!("{SID}.jsonl")), "{\"type\":\"user\"}\n").unwrap();
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            env.host.seen.lock().unwrap().screen = page.to_owned();
            let (rc, text) = env.seat(words);
            assert_eq!(rc, 0, "{words:?}: {text}");
            let log_path = env.root.join("_global/fleetd-front/seats/me.relaunch.log");
            let mut log = String::new();
            let _ = crate::testwait::seen(|| {
                log = fs::read_to_string(&log_path).unwrap_or_default();
                log.contains(want_log)
            });
            assert!(log.contains(want_log), "{words:?} rehomed={rehomed} never={never:?}: {log}\n{:?}", env.events());
            let sent: Vec<String> = env.events().into_iter().filter(|e| e.starts_with("send ") && e.ends_with("enter=false")).collect();
            let want: Vec<String> = if want_log.starts_with("Down") { vec![down.to_owned()] } else { vec![] };
            assert_eq!(sent, want, "{words:?} rehomed={rehomed} never={never:?} order={order:?}: one arrow toward the copy, or nothing: {log}");
            assert!(!env.root.join("_global/.state/account-question-told/me.json").exists(), "a start notes no telling, so its lead is told as of every such page");
        }
    }


    /// The page a typed `/exit` opens while background work runs (a `seats.blocking_prompts` row, named only).
    use crate::cliprompt::tests::CLAUDE_EXIT_DIALOG as EXIT_DIALOG;

    fn tline(rec: Value) -> String {
        format!("{rec}\n")
    }

    fn launched(tool_id: &str, name: &str, given: Value, result: Value) -> String {
        tline(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": tool_id, "name": name, "input": given}]}}))
            + &tline(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": tool_id, "content": "ok"}]}, "toolUseResult": result}))
    }

    fn ended_notice(tool_id: &str) -> String {
        let prompt = format!("<task-notification>\n<task-id>x</task-id>\n<tool-use-id>{tool_id}</tool-use-id>\n<status>completed</status>\n<summary></summary>\n</task-notification>");
        tline(json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": prompt, "commandMode": "task-notification"}}))
    }

    /// `me` moved off the account whose home is `old`: its record still names that home as the one it left.
    fn moved_from(env: &Env, old: &std::path::Path) {
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["rehomed_from"] = json!(old.to_string_lossy());
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    #[test]
    fn a_restart_after_an_account_change_carries_a_conversation_from_another_folder() {
        let env = Env::claude("carry-byid", &quiet_session());
        let born = env.root.join("home-old/projects/-born-elsewhere");
        fs::create_dir_all(&born).unwrap();
        fs::write(born.join(format!("{SID}.jsonl")), quiet_session()).unwrap();
        moved_from(&env, &env.root.join("home-old"));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let (rc, text) = env.seat(&["relaunch", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.root.join("cfg/projects/-born-elsewhere").join(format!("{SID}.jsonl")).is_file(), "{text}");
    }

    /// A start refusal known beforehand is said before anything is typed: the agent runs on, its ask stays queued.
    #[test]
    fn a_restart_whose_start_would_be_refused_types_nothing_and_stays_queued() {
        for words in [&["relaunch", "me"][..], &["relaunch", "me", "--now"][..]] {
            let env = Env::claude("look-first", &quiet_session());
            moved_from(&env, &env.root.join("home-gone"));
            let (rc, plan) = env.seat(&[words, &["--dry-run"]].concat());
            assert!(rc == 0 && plan.contains("would be refused") && plan.contains("is not on disk"), "{words:?}: {plan}");
            let (rc, text) = env.seat(words);
            assert!(rc == 1 && text.contains("is not on disk") && text.contains("it stays queued"), "{words:?}: {text}");
            assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: nothing typed, stopped or started");
            let doc = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").expect("the ask is kept");
            assert!(doc["held"].as_str().is_some_and(|why| why.contains("is not on disk")), "{doc:?}");
            env.tick();
            assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: a look types nothing either");
            assert!(env.queued(), "{words:?}");
        }
    }

    /// danger: refusal: an exit typed for a start its code-mode render refuses leaves the agent down until a hand fixes it.
    #[test]
    fn a_restart_asks_the_code_mode_refusal_before_typing_exit() {
        let check_refused = |seed: &dyn Fn() -> Env| {
            for words in [&["relaunch", "me"][..], &["relaunch", "me", "--now"][..]] {
                let env = seed();
                let (rc, plan) = env.seat(&[words, &["--dry-run"]].concat());
                assert!(rc == 0 && plan.contains("would be refused") && plan.contains("code-mode"), "{words:?}: {plan}");
                let (rc, text) = env.seat(words);
                assert!(rc == 1 && text.contains("code-mode") && text.contains("it stays queued"), "{words:?}: {text}");
                assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: nothing typed, stopped or started");
            }
        };
        // 1. Non-object `env` in settings.json on a code-mode seat.
        check_refused(&|| {
            let env = Env::claude("code-mode-env-first", &quiet_session());
            let spath = env.root.join("_global/settings.json");
            let mut settings: Value = serde_json::from_slice(&fs::read(&spath).unwrap()).unwrap();
            settings["seatconfig.code_mode_seats"] = json!(["me"]);
            fs::write(&spath, settings.to_string()).unwrap();
            fs::write(env.root.join("cfg/settings.json"), json!({"env": "not-an-object"}).to_string()).unwrap();
            env
        });
        // 2. Unlisted symlinked config_home (refused by home::config_dir inside converge_seat_code_mode).
        check_refused(&|| {
            let env = Env::claude("code-mode-link-first", &quiet_session());
            let link = env.root.join("cfg-link");
            std::os::unix::fs::symlink(env.root.join("cfg"), &link).unwrap();
            let rpath = env.root.join("_global/fleetd-front/seats/me.json");
            let mut rec: Value = serde_json::from_slice(&fs::read(&rpath).unwrap()).unwrap();
            rec["config_home"] = json!(link);
            fs::write(&rpath, serde_json::to_vec(&rec).unwrap()).unwrap();
            env
        });
        // 3. Dry run on a valid code-mode seat refuses nothing and writes nothing to settings.json.
        let env = Env::claude("code-mode-dry-clean", &quiet_session());
        let spath = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&spath).unwrap()).unwrap();
        settings["seatconfig.code_mode_seats"] = json!(["me"]);
        fs::write(&spath, settings.to_string()).unwrap();
        let before = fs::read_to_string(env.root.join("cfg/settings.json")).ok();
        let (rc, plan) = env.seat(&["relaunch", "me", "--dry-run"]);
        assert!(rc == 0 && !plan.contains("would be refused"), "valid code-mode seat must plan clean: {plan}");
        assert_eq!(fs::read_to_string(env.root.join("cfg/settings.json")).ok(), before, "dry-run must write nothing");
    }

    /// danger: refusal: an exit typed for a start its guide refuses leaves the agent down until a hand starts it.
    #[test]
    fn a_restart_asks_the_guide_refusal_first_and_goes_past_its_warning() {
        let seeded = || Env::claude("guide-first", &quiet_session());
        for words in [&["relaunch", "me"][..], &["relaunch", "me", "--now"][..]] {
            let env = seeded();
            fs::create_dir_all(env.root.join("cfg/CLAUDE.md")).unwrap();
            let (rc, plan) = env.seat(&[words, &["--dry-run"]].concat());
            assert!(rc == 0 && plan.contains("would be refused") && plan.contains("seat guide"), "{words:?}: {plan}");
            let (rc, text) = env.seat(words);
            assert!(rc == 1 && text.contains("seat guide") && text.contains("it stays queued"), "{words:?}: {text}");
            assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: nothing typed, stopped or started");
        }
        let env = seeded();
        fs::write(env.root.join("cfg/CLAUDE.md"), "one\r\ntwo\n").unwrap();
        let (rc, plan) = env.seat(&["relaunch", "me", "--dry-run"]);
        assert!(rc == 0 && !plan.contains("would be refused"), "a warning refuses no restart: {plan}");
    }

    /// danger: reached-people: an exit typed into an agent whose folder its home never trusted leaves it at a page nobody presses.
    #[test]
    fn a_restart_into_a_folder_its_home_never_trusted_types_nothing() {
        for words in [&["relaunch", "me"][..], &["relaunch", "me", "--now"][..]] {
            let env = Env::claude("never-trusted", &quiet_session());
            fs::write(env.root.join("cfg/.claude.json"), json!({"projects": {}}).to_string()).unwrap();
            let (rc, plan) = env.seat(&[words, &["--dry-run"]].concat());
            assert!(rc == 0 && plan.contains("would be refused") && plan.contains("folder trust"), "{words:?}: {plan}");
            let (rc, text) = env.seat(words);
            assert!(rc == 1 && text.contains("folder trust") && text.contains("--approve-start"), "{words:?}: {text}");
            assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: nothing typed, stopped or started");
        }
    }

    /// danger: refusal: a restart refused for another program's write that the start would have waited out.
    /// The hook file changes under the ask's read while it is asked; the ask holds no lock, so only that read can fail.
    #[test]
    fn a_restart_asked_while_another_program_writes_the_hook_file_is_not_refused() {
        use std::os::unix::fs::FileExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let env = Env::claude("hooks-written", &quiet_session());
        let path = env.root.join("cfg/settings.json");
        let text = json!({"pad": "x".repeat(900_000)}).to_string();
        fs::write(&path, &text).unwrap();
        let (file, len) = (fs::OpenOptions::new().write(true).open(&path).unwrap(), text.len() as u64);
        let done = AtomicBool::new(false);
        let refused = std::thread::scope(|scope| {
            // A space after the document comes and goes: the file is whole at every read, and never the same one.
            scope.spawn(|| while !done.load(Ordering::Relaxed) {
                file.write_all_at(b" ", len).unwrap();
                file.set_len(len).unwrap();
            });
            let refused = (0..40).map(|_| env.seat(&["relaunch", "me", "--dry-run"])).find(|(rc, plan)| *rc != 0 || plan.contains("would be refused"));
            done.store(true, Ordering::Relaxed);
            refused
        });
        assert_eq!(refused, None);
    }

    /// danger: refusal: an exit typed for a start its folder trust refuses leaves the agent down until a hand starts
    /// it. RED ON MAIN: the folder's row says no, which no seed overwrites. Asked and again right before the exit,
    /// nothing is typed, and the refusal names the folder above it that the home does trust.
    #[test]
    fn a_restart_its_folder_trust_would_refuse_types_nothing_and_names_a_folder_the_home_trusts() {
        let approve = |env: &Env, accepted: bool| {
            let work = fs::canonicalize(env.root.join("repo")).unwrap();
            let above = work.parent().unwrap().to_path_buf();
            let mut projects = serde_json::Map::new();
            projects.insert(work.display().to_string(), json!({"hasTrustDialogAccepted": accepted}));
            projects.insert(above.display().to_string(), json!({"hasTrustDialogAccepted": true}));
            fs::write(env.root.join("cfg/.claude.json"), json!({"projects": projects}).to_string()).unwrap();
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc["minted_home"] = json!({"config_home": env.root.join("cfg"), "cwd": work});
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            format!("--cwd {}", above.display())
        };
        for words in [&["relaunch", "me"][..], &["relaunch", "me", "--now"][..]] {
            let env = Env::claude("trust-first", &quiet_session());
            let way = approve(&env, false);
            let (rc, plan) = env.seat(&[words, &["--dry-run"]].concat());
            assert!(rc == 0 && plan.contains("would be refused") && plan.contains("folder trust"), "{words:?}: {plan}");
            let (rc, text) = env.seat(words);
            assert!(rc == 1 && text.contains("folder trust") && text.contains(&way), "{words:?}: {text}");
            assert_eq!(env.events(), Vec::<String>::new(), "{words:?}: nothing typed, stopped or started");
            assert!(env.queued(), "{words:?}: the ask is kept");
        }
        // Accepted when asked, refused by the time its helper ends: the look right before the exit types nothing.
        let running = quiet_session() + &launched("toolu_a", "Agent", json!({"description": "a lane"}), json!({"isAsync": true, "status": "async_launched", "agentId": "a1"}));
        let env = Env::claude("trust-again", &running);
        approve(&env, true);
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(env.events(), Vec::<String>::new(), "it waits for its helper: {text}");
        approve(&env, false);
        env.transcript(&(running + &tline(json!({"type": "queue-operation", "content": "<task-notification>\n<task-id>a1</task-id>\n<tool-use-id>toolu_a</tool-use-id>\n<status>completed</status>\n</task-notification>"}))));
        env.tick();
        let said = env.tick();
        assert_eq!(env.events(), Vec::<String>::new(), "nothing typed: {said:?}");

        // A live seat in an untrusted OLD folder with a pending_move to NEW is NOT locked in OLD: NEW is the folder its
        // restart will open, so a non-declined NEW passes the pre-exit check while an explicitly declined NEW still refuses.
        let env = Env::claude("trust-pending-move", &quiet_session());
        approve(&env, false);
        let work = fs::canonicalize(env.root.join("repo")).unwrap();
        let dest = env.root.join("repo-moved");
        let rec_path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
        doc["pending_move"] = json!({"from": work, "to": dest, "asked_at": "2026-12-25T05:00:00Z", "by": "owner"});
        fs::write(&rec_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let (rc, plan) = env.seat(&["relaunch", "me", "--dry-run"]);
        assert!(rc == 0 && !plan.contains("folder trust"), "pending move to non-declined NEW must not refuse on OLD: {plan}");
        let (rc, text) = env.seat(&["relaunch", "me"]);
        assert_eq!(rc, 0, "pending move to non-declined NEW must not lock live seat in OLD: {text}");

        // If NEW itself is explicitly declined in .claude.json, the pre-exit check still refuses before typing anything.
        let env = Env::claude("trust-pending-move-declined", &quiet_session());
        approve(&env, false);
        let work = fs::canonicalize(env.root.join("repo")).unwrap();
        let dest = env.root.join("repo-moved-no");
        let cfg_path = env.root.join("cfg/.claude.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
        cfg["projects"][dest.display().to_string()] = json!({"hasTrustDialogAccepted": false});
        fs::write(&cfg_path, cfg.to_string()).unwrap();
        let rec_path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
        doc["pending_move"] = json!({"from": work, "to": dest, "asked_at": "2026-12-25T05:00:00Z", "by": "owner"});
        fs::write(&rec_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let (rc, text) = env.seat(&["relaunch", "me"]);
        assert!(rc == 1 && text.contains("folder trust"), "explicitly declined pending move target must still refuse: {text}");
        assert_eq!(env.events(), Vec::<String>::new(), "declined pending move target must type nothing");
    }

    /// danger: refusal: a refused restart must not spin every tick, spam relaunch.log or seat_tell, stall helper offers,
    /// keep --now on its turn-end retry, or silently accept a stale other-folder transcript / corrupt settings.json before /exit.
    #[test]
    fn refused_restart_does_not_spin_or_keep_now_and_catches_stale_fallback_and_bad_hooks() {
        // 1. hold_refused + turn_end: strips --now, sets TAKEN_BACK (not promised), does not spin/spam log or seat_tell on idle ticks.
        let mut env = Env::claude("refused-spin", &quiet_session());
        let tells: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tells_w = Arc::clone(&tells);
        env.duty.seat_tell = Some(Arc::new(move |to, _body, key| {
            tells_w.lock().unwrap().push((to.to_owned(), key.to_owned()));
            Ok(())
        }));
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let hooks_dir = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&hooks_dir).unwrap();
        fs::write(hooks_dir.join("counters.json"), json!({"call-at": now - 35.0, "turn-ended-at": now - 30.0}).to_string()).unwrap();
        moved_from(&env, &env.root.join("home-gone"));

        let (rc, text) = env.seat(&["relaunch", "me", "--now", "probe"]);
        assert_eq!(rc, 1, "{text}");
        let seats_dir = env.root.join("_global/fleetd-front/seats");
        let doc = crate::relaunchqueue::read(&seats_dir, "me").expect("queued");
        let qargs: Vec<&str> = doc["args"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(!qargs.contains(&"--now"), "queued turn-end retry must strip --now: {qargs:?}");
        assert!(!crate::relaunchqueue::promised(&seats_dir, "me"), "refused restart must not stall helper offers as promised");
        let log_path = seats_dir.join("me.relaunch.log");
        let log_before = fs::read_to_string(&log_path).unwrap_or_default().lines().count();
        let tells_before = tells.lock().unwrap().len();
        assert!(tells_before >= 1, "expected initial refusal notice");

        for _ in 0..3 {
            env.tick();
        }
        assert_eq!(env.events(), Vec::<String>::new(), "idle ticks must type nothing");
        let log_after = fs::read_to_string(&log_path).unwrap_or_default().lines().count();
        assert_eq!(log_after, log_before, "idle ticks at same turn end must not spam relaunch.log");
        assert_eq!(tells.lock().unwrap().len(), tells_before, "idle ticks on same day must not re-invoke seat_tell");

        // 2. Stale other-folder transcript whose mtime predates counters.json turn-ended-at must be refused before /exit.
        let env2 = Env::claude("stale-other", &quiet_session());
        let old_other = env2.root.join("home-old/projects/-old-room");
        fs::create_dir_all(&old_other).unwrap();
        let stale_file = old_other.join(format!("{SID}.jsonl"));
        fs::write(&stale_file, quiet_session()).unwrap();
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        fs::OpenOptions::new().write(true).open(&stale_file).unwrap().set_modified(two_hours_ago).unwrap();
        let hdir2 = env2.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&hdir2).unwrap();
        fs::write(hdir2.join("counters.json"), json!({"call-at": now - 35.0, "turn-ended-at": now - 30.0}).to_string()).unwrap();
        moved_from(&env2, &env2.root.join("home-old"));
        let (rc2, text2) = env2.seat(&["relaunch", "me"]);
        assert_eq!(rc2, 1, "stale other-folder transcript must refuse before /exit: {text2}");
        assert!(text2.contains("stale"), "refusal should explain stale other-folder transcript: {text2}");
        assert_eq!(env2.events(), Vec::<String>::new(), "must not type /exit when fallback transcript is stale");

        // 3. Plain draining Claude relaunch with corrupt settings.json must refuse BEFORE typing /exit.
        let env3 = Env::claude("bad-hooks-drain", &quiet_session());
        fs::write(env3.root.join("cfg/settings.json"), r#"{"hooks": "not rows"}"#).unwrap();
        let (rc3, text3) = env3.seat(&["relaunch", "me"]);
        assert_eq!(rc3, 1, "corrupt settings.json must refuse plain relaunch before typing /exit: {text3}");
        assert_eq!(env3.events(), Vec::<String>::new(), "must not type /exit when hooks check fails");
    }

    /// The seat's own waiter and a finished call: nothing an exit would cut.
    fn quiet_session() -> String {
        launched("toolu_waiter", "Bash", json!({"command": "fleet chat wait --seat me"}), json!({"backgroundTaskId": "b1"}))
            + &launched("toolu_ls", "Bash", json!({"command": "ls"}), json!({"stdout": "x"}))
    }

    fn agent_running() -> String {
        launched("toolu_lane", "Agent", json!({"description": "a builder lane"}), json!({"isAsync": true, "status": "async_launched"}))
    }

    impl Env {
        /// `me` as a claude seat whose session transcript holds `transcript`, its turn running (its exit does not end it).
        fn claude(tag: &str, transcript: &str) -> Env {
            let mut env = Env::new(tag, "", false, false, json!({}));
            // Over the guarded host every production typer gets (crate::host::Typing): a plain send into a pane at a
            // seats.blocking_prompts question is refused, so only the key door's answer types there.
            let (built, global) = (env.host.clone(), env.root.join("_global"));
            env.duty.host_fn = Some(Arc::new(move |_| {
                let settings = super::TimedHostSettings {
                    inner: super::DutyHostSettings { global: &global, state_root: &global.join("fleetd-front") },
                    pane_tail_ttl_s: None,
                    submit_settle_s: Some(0.0),
                };
                Ok(Box::new(crate::host::Typing::over(Box::new(built.clone()), global.clone(), &settings)) as Box<dyn PaneHost>)
            }));
            let cfg = env.root.join("cfg");
            fs::create_dir_all(cfg.join("projects/p")).unwrap();
            let repo = env.root.join("repo");
            fs::write(
                cfg.join(".claude.json"),
                json!({"projects": {repo.to_string_lossy().as_ref(): {"hasTrustDialogAccepted": true}}}).to_string(),
            ).unwrap();
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let m = doc.as_object_mut().unwrap();
            for k in ["cli", "agent_cmd"] { m.remove(k); }
            m.insert("harness".into(), json!("claude-native"));
            m.insert("family".into(), json!("claude"));
            m.insert("config_home".into(), json!(cfg.to_string_lossy()));
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            env.transcript(transcript);
            env.screen(crate::cliprompt::tests::CLAUDE_BOX);
            env
        }
        fn transcript(&self, text: &str) {
            fs::write(self.root.join("cfg/projects/p").join(format!("{SID}.jsonl")), text).unwrap();
        }
        fn screen(&self, text: &str) {
            self.host.seen.lock().unwrap().screen = text.to_owned();
        }
        fn queued(&self) -> bool {
            self.root.join("_global/fleetd-front/seats/me.relaunch.queued").exists()
        }
        fn tick(&self) -> Vec<String> {
            self.duty.queued_relaunches_as_kernel()
        }
        /// The queued exit ran: the seat's process is gone and the pane is back at a shell.
        fn exit(&self) {
            self.end_old_proc();
            *self.census.lock().unwrap() = Census::default();
            self.screen("");
        }
    }

    #[test]
    fn a_now_relaunch_whose_home_refuses_its_hook_install_stops_nothing() {
        let env = Env::new("now-hooks-refuse", "", true, true, json!({}));
        let cfg = env.root.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("settings.json"), r#"{"hooks": "not rows", "model": "opus"}"#).unwrap();
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let m = doc.as_object_mut().unwrap();
        for k in ["cli", "agent_cmd"] { m.remove(k); }
        m.insert("harness".into(), json!("claude-native"));
        m.insert("family".into(), json!("claude"));
        m.insert("config_home".into(), json!(cfg.to_string_lossy()));
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let (rc, text) = env.relaunch(&["--now", "probe"]);
        let ev = env.events();
        let outcome = json!({
            "rc": rc,
            "refused_by_hook_install": text.contains("hooks field is not an object"),
            "exit_typed": ev.iter().any(|e| e.contains("\"/exit\"")),
            "old_process_stopped": !env.old_alive(),
            "panes_started": ev.iter().filter(|e| e.starts_with("start")).count(),
        });
        assert_eq!(outcome, json!({"rc": 1, "refused_by_hook_install": true, "exit_typed": false, "old_process_stopped": false, "panes_started": 0}), "{text} {ev:?}");
        assert!(text.contains("no session was started"), "{text}");
    }

    /// RED ON MAIN: a plain relaunch of a running claude seat types its exit, with no Escape, and queues; it stays
    /// queued and visible while the turn runs, confirms the exit dialog the ended turn shows, and starts the seat again
    /// once its process is gone.
    #[test]
    fn a_plain_relaunch_of_a_running_claude_seat_queues_its_exit_and_fires_at_the_turn_end() {
        let env = Env::claude("queue", &quiet_session());
        let (rc, text) = env.relaunch(&[]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(text.contains("queued") && text.contains("/exit"), "{text}");
        assert_eq!(ev, vec!["send \"/exit\" enter=true".to_owned()], "only the exit is typed, no Escape, no stop, no start: {ev:?}");
        assert!(env.queued());
        let (_, status) = env.seat(&["status", "me"]);
        assert!(status.contains("[relaunch queued at"), "status shows the queue until it fires: {status}");

        // The turn still runs: the look does nothing, and says nothing.
        assert!(env.tick().is_empty());
        assert_eq!(env.events().len(), 1, "{:?}", env.events());

        // The turn ends into Claude Code's exit dialog (the waiter shell runs): confirmed with Enter, nothing started yet.
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
        assert!(env.events().iter().any(|e| e == "send \"\\r\" enter=false"), "{:?}", env.events());
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
        assert!(env.queued());

        // The process ends: the next look starts the seat once, and the queue is gone. The record keeps the restart, as its
        // asker asked it, for the reads made before the new process answers.
        let records = env.root.join("_global/fleetd-front/seats");
        let asked = crate::relaunchqueue::read(&records, "me").unwrap();
        env.exit();
        let said = env.tick();
        let kept = env.duty.register().get_map("me").unwrap().unwrap()[crate::wake::relaunch::RESTARTED].clone();
        assert_eq!(kept["by"], asked["by"], "{kept} {asked:?}");
        assert!((kept["since"].as_f64().unwrap() - asked[crate::relaunchqueue::TYPED_AT].as_f64().unwrap()).abs() < 2.0, "{kept} {asked:?}");
        let ev = env.events();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
        assert!(ev.iter().any(|e| e == "start old_alive=false"), "{ev:?}");
        assert!(!env.queued());
        assert!(env.tick().is_empty());
    }

    /// A Claude Code session's timers as a lead's transcript holds them: the carry Claude Code wrote at a compaction (two recurring jobs, one past its maxAgeMs, one durable), then a CronCreate of the LOOP, a one-shot still owed, a one-shot that fired, a CronDelete of a carried job and a durable CronCreate.
    fn timers_session() -> String {
        let day = 86_400_000i64;
        let born = fleetd_infra::time::UtcTimestamp::now().map_or(0, |t| (t.as_unix_f64() * 1000.0) as i64) - day;
        let carry = json!({"type": "attachment", "attachment": {"type": "session_cron_carry", "tasks": [
            {"id": "8b526a4b", "cron": "13 * * * *", "prompt": "HOURLY :13 held-list check: drive or drop every row; re-read its \"STILL RUNNING\" register", "createdAt": born, "recurring": true, "maxAgeMs": 30 * day},
            {"id": "4f99766e", "cron": "17 * * * *", "prompt": "HOURLY :17 journal reflection", "createdAt": born, "recurring": true, "maxAgeMs": 30 * day},
            {"id": "0bad0bad", "cron": "5 * * * *", "prompt": "AGED-OUT-JOB", "createdAt": 1000, "recurring": true, "maxAgeMs": day},
            {"id": "d0d0d0d0", "cron": "9 * * * *", "prompt": "DURABLE-CARRIED-JOB", "createdAt": born, "recurring": true, "durable": true}]}});
        quiet_session()
            + &tline(carry)
            + &launched("toolu_c1", "CronCreate", json!({"cron": "3,33 * * * *", "prompt": "LOOP: read loop.md\nand do its NOW list", "recurring": true}),
                        json!({"id": "d168b24c", "humanSchedule": "3,33 * * * *", "recurring": true, "durable": false, "maxAgeMs": 30 * day}))
            + &launched("toolu_c2", "CronCreate", json!({"cron": "30 23 21 12 *", "prompt": "ONE-SHOT: read the land queue", "recurring": false}),
                        json!({"id": "aa11bb22", "humanSchedule": "Dec 21 at 11:30pm", "recurring": false, "durable": false}))
            + &launched("toolu_c3", "CronCreate", json!({"cron": "0 * * * *", "prompt": "FIRED-ONE-SHOT", "recurring": false}),
                        json!({"id": "f1f1f1f1", "recurring": false, "durable": false}))
            + &tline(json!({"type": "system", "subtype": "scheduled_task_fire", "taskId": "f1f1f1f1"}))
            + &launched("toolu_d1", "CronDelete", json!({"id": "4f99766e"}), json!({"id": "4f99766e"}))
            + &launched("toolu_c4", "CronCreate", json!({"cron": "7 * * * *", "prompt": "DURABLE-CREATED-JOB", "durable": true}),
                        json!({"id": "d2d2d2d2", "recurring": true, "durable": true}))
    }

    #[test]
    fn relaunch_timers_keep_a_job_after_a_failed_delete() {
        let history = timers_session()
            + &tline(json!({"type":"assistant", "message":{"content":[{"type":"tool_use", "name":"CronDelete", "id":"del", "input":{"id":"8b526a4b"}}]}}))
            + &tline(json!({"type":"user", "message":{"content":[{"type":"tool_result", "tool_use_id":"del", "is_error":true, "content":"cancelled"}]}}))
            + &tline(json!({"type":"assistant", "message":{"content":[{"type":"tool_use", "name":"CronCreate", "id":"add", "input":{"cron":"3 * * * *", "prompt":"check pending rows"}}]}}))
            + &tline(json!({"type":"user", "message":{"content":[{"type":"tool_result", "tool_use_id":"add", "content":"Created job cc33dd44"}]}}))
            + &tline(json!({"type":"assistant", "message":{"content":[{"type":"tool_use", "name":"CronCreate", "id":"bad", "input":{"cron":"4 * * * *", "prompt":"refused create job"}}]}}))
            + &tline(json!({"type":"user", "message":{"content":[{"type":"tool_result", "tool_use_id":"bad", "is_error":true, "content":"Created job ee55ff66 failed"}]}}));
        let env = Env::claude("timer-delete", &history);
        let (rc, plan) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{plan}");
        assert!(plan.contains("HOURLY :13 held-list"), "a failed delete did not stop the job: {plan}");
        assert!(!plan.contains("HOURLY :17 journal"), "a successful delete stopped the job: {plan}");
        assert!(plan.contains("check pending rows"), "the text-only create result names the created job: {plan}");
        assert!(!plan.contains("refused create job"), "a failed create did not arm a job: {plan}");
    }

    /// RED ON MAIN: a lead's relaunch confirmed Claude Code's exit dialog on "Exit and stop tasks", which ended its three session timers, and it came back with CronList empty and nothing saying so for 2 h 15 min.
    #[test]
    fn a_relaunch_names_each_session_timer_its_exit_stops_in_its_first_turn() {
        let env = Env::claude("timers", &timers_session());
        let want: Vec<String> = [
            json!({"cron": "13 * * * *", "prompt": "HOURLY :13 held-list check: drive or drop every row; re-read its \"STILL RUNNING\" register", "recurring": true}),
            json!({"cron": "3,33 * * * *", "prompt": "LOOP: read loop.md\nand do its NOW list", "recurring": true}),
            json!({"cron": "30 23 21 12 *", "prompt": "ONE-SHOT: read the land queue", "recurring": false}),
        ].iter().map(|t| t.to_string()).collect();
        let gone = ["HOURLY :17 journal", "AGED-OUT-JOB", "DURABLE-CARRIED-JOB", "FIRED-ONE-SHOT", "DURABLE-CREATED-JOB"];
        let (rc, plan) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{plan}");
        assert!(plan.contains("first turn: Back after a restart") && plan.contains("Run CronList"), "the plan's first turn names the timers: {plan}");
        for w in &want { assert!(plan.contains(w.as_str()), "the plan's first turn names {w}: {plan}"); }
        for g in gone { assert!(!plan.contains(g), "{g} is not named: {plan}"); }

        // The live relaunch: its exit is queued, the dialog confirmed, and Claude Code's exit writes the carry it stopped.
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
        // Claude Code's exit carry lists the recurring jobs only; the one-shot is just named `ended`.
        let tasks: Vec<Value> = ["8b526a4b", "d168b24c"].iter().zip(&want)
            .map(|(id, w)| { let mut t: Value = serde_json::from_str(w).unwrap(); t["id"] = json!(id); t }).collect();
        env.transcript(&(timers_session() + &tline(json!({"type": "attachment", "attachment": {"type": "session_cron_carry", "tasks": tasks, "ended": ["8b526a4b", "d168b24c", "aa11bb22"]}}))));
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {:?}", env.events());
        let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
        assert!(line.contains("--resume") && line.contains("Run CronList"), "the start resumes and names its timers: {line}");
        for w in &want { assert!(line.contains(w.as_str()), "the start's first turn names {w}: {line}"); }
        for g in gone { assert!(!line.contains(g), "{g} is not named: {line}"); }
    }

    // danger: lost-data: a restart that goes on from a copy must keep the old conversation and the way back to it.
    #[test]
    fn a_relaunch_past_the_limit_goes_on_from_a_small_copy_and_keeps_the_way_back() {
        let id = |v: Value| tline(v);
        let history = id(json!({"type": "user", "uuid": "a", "sessionId": SID, "message": {"content": "x".repeat(400)}}))
            + &id(json!({"type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null, "sessionId": SID}))
            + &id(json!({"type": "user", "uuid": "c", "parentUuid": "b", "sessionId": SID, "message": {"content": "SINCE"}}));
        for (words, copies) in [(&["--small-copy-over", "100"][..], true), (&[][..], false), (&["--small-copy-over", "100000000"][..], false), (&["--small-copy-over", "100", "--session", SID][..], false)] {
            let env = Env::claude("small-copy", &history);
            let project = env.root.join("cfg/projects/p");
            fs::create_dir_all(project.join(SID).join("subagents")).unwrap();
            fs::write(project.join(SID).join("subagents/agent-a1.meta.json"), "{}").unwrap();
            env.exit();
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 0, "{text}");
            let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
            let session = env.duty.register().get_map("me").unwrap().unwrap().get("session").and_then(Value::as_str).unwrap_or("").to_owned();
            assert_eq!(fs::read_to_string(project.join(format!("{SID}.jsonl"))).unwrap(), history, "{words:?}: the old file is untouched");
            if copies {
                assert!(session != SID && line.contains(&format!("--resume {session}")), "{session}: {line}");
                assert!(fs::read_to_string(project.join(format!("{session}.jsonl"))).unwrap().contains("SINCE"), "{text}");
                assert!(project.join(&session).join("subagents/agent-a1.meta.json").is_file(), "its helpers go on from their own files");
                assert!(line.contains(&format!("--session {SID}")) && text.contains(&format!("--session {SID}")), "the way back is said: {text}");
            } else {
                assert!(line.contains(&format!("--resume {SID}")), "{words:?}: {line}");
                assert_eq!(fs::read_dir(&project).unwrap().count(), 2, "{words:?}: no copy was made");
            }
            let _ = fs::remove_dir_all(&env.root);
        }
    }

    // danger: lost-data: a timer its seat does not set again is a check that never runs.
    /// A seat holds 19 timers of some hundred words each. Past `fleet_wake.relaunch_timers_inline_bytes` they stand in
    /// a file the first turn names, ready to set in one loop.
    #[test]
    fn a_relaunch_with_long_timers_names_a_file_that_holds_each_one_whole() {
        let env = Env::claude("timers-long", &timers_session());
        let (rc, plan) = env.relaunch(&["--dry-run"]);
        assert!(rc == 0 && plan.contains("LOOP: read loop.md"), "a short list stays in the first turn: {plan}");
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let long_prompt = format!("LOOP: read loop.md\nand do its NOW list {}", "x".repeat(4200));
        env.transcript(&(timers_session() + &tline(json!({"type": "attachment", "attachment": {"type": "session_cron_carry", "tasks": [
            {"id": "long1", "cron": "*/5 * * * *", "prompt": long_prompt, "recurring": true},
            {"id": "long3", "cron": "*/15 * * * *", "prompt": "LOOP: read loop.md\nand do its NOW list", "recurring": true}
        ], "ended": []}}))));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        env.screen(EXIT_DIALOG);
        env.tick();
        env.exit();
        env.tick();
        let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
        let file = path.with_file_name("me.relaunch.timers");
        assert!(line.contains(&file.display().to_string()) && !line.contains("LOOP: read loop.md"), "the first turn names the file, not the prompts: {line}");
        let held: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let prompts: Vec<&str> = held.iter().filter_map(|t| t["prompt"].as_str()).collect();
        assert_eq!(prompts.len(), 3, "{held:?}");
        assert!(prompts.contains(&"LOOP: read loop.md\nand do its NOW list") && held.iter().all(|t| t["cron"].is_string() && t["recurring"].is_boolean()), "{held:?}");
    }

    // danger: lost-data: a watch no restart names is never set again, and what it watched for is missed.
    #[test]
    fn a_resume_names_each_watch_its_last_process_still_ran_with_the_call_that_sets_it_again() {
        use fleetd_infra::time::UtcTimestamp;
        let now = UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as i64);
        let call = |id: &str, name: &str, input: Value, result: Value, ago: i64| {
            let at = UtcTimestamp::from_unix_parts(now - ago, 0).unwrap().format_utc_seconds();
            tline(json!({"type": "assistant", "timestamp": at, "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &tline(json!({"type": "user", "timestamp": at, "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": result}))
        };
        let watch = |id: &str, command: &str, persistent: bool, ago: i64| call(id, "Monitor", json!({"command": command, "persistent": persistent, "timeout_ms": 600_000}), json!({"taskId": id, "timeoutMs": 600_000, "persistent": persistent}), ago);
        let shell = |id: &str, command: &str| call(id, "Bash", json!({"command": command, "run_in_background": true}), json!({"backgroundTaskId": id}), 60);
        let notice = |id: &str, status: &str| tline(json!({"type": "queue-operation", "content": format!("<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n</task-notification>")}));
        let history = watch("earlier", "WATCH-OF-AN-EARLIER-PROCESS", true, 7_200)
            + &watch("kept", "WATCH-PERSISTENT", true, 1_800)
            + &watch("fresh", "WATCH-WITHIN-ITS-TIMEOUT", false, 60)
            + &watch("aged", "WATCH-TIMED-OUT", false, 1_800)
            + &watch("own", "fleet chat wait --seat me --follow", true, 60)
            + &watch("stop", "WATCH-STOPPED-BY-THE-SEAT", true, 60)
            + &call("t1", "TaskStop", json!({"task_id": "stop"}), json!({"task_id": "stop"}), 30)
            + &shell("job", "SHELL-RUNNING")
            + &shell("done", "SHELL-COMPLETED")
            + &notice("done", "completed")
            // What the end of the process itself writes ends nothing.
            + &notice("job", "killed")
            + &notice("kept", "stopped");
        let env = Env::claude("watches", &history);
        let record = json!({"config_home": env.root.join("cfg"), "started_at": now - 3_600}).as_object().unwrap().clone();
        let said = super::relaunch::stopped_timers(&record, SID, None).unwrap_or_default();
        for want in ["- Monitor {\"command\":\"WATCH-PERSISTENT\"", "WATCH-WITHIN-ITS-TIMEOUT", "- Bash {\"command\":\"SHELL-RUNNING\""] { assert!(said.contains(want), "{want}: {said}"); }
        for gone in ["EARLIER-PROCESS", "TIMED-OUT", "chat wait", "STOPPED-BY-THE-SEAT", "SHELL-COMPLETED"] { assert!(!said.contains(gone), "{gone}: {said}"); }
        // A plain resume says it too, not only a relaunch.
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["session"] = json!(SID);
        doc["started_at"] = json!(now - 3_600);
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        env.exit();
        let (rc, text) = env.seat(&["resume", "me"]);
        let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
        assert_eq!(rc, 0, "{text}");
        assert!(line.contains("WATCH-PERSISTENT"), "{line}");
        let _ = fs::remove_dir_all(&env.root);
    }

    /// RED ON MAIN: the exit's carry lists recurring jobs only. One row each: recurring, one-shot ahead, fired, deleted
    /// (then copied forward by a compaction), past, and one whose time fell into the restart.
    #[test]
    fn a_restart_names_the_one_shots_its_exit_carry_leaves_out() {
        use fleetd_infra::time::{UtcTimestamp, Zone};
        let (now, zone) = (UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as i64), Zone::local());
        let at = |s: i64| {
            let (_, month, day) = zone.date_at(s);
            let of_day = s.saturating_add(zone.offset_at(s)).rem_euclid(86_400);
            format!("{} {} {day} {month} *", of_day / 60 % 60, of_day / 3_600)
        };
        let stamp = |s: i64| UtcTimestamp::from_unix_parts(s, 0).unwrap().format_utc_seconds();
        let day = 86_400;
        let rows = [("r0", at(now + day), "KEPT-RECURRING", true), ("a1", at(now + day), "ONE-SHOT-AHEAD", false),
                    ("f1", at(now + 2 * day), "ONE-SHOT-FIRED", false), ("d1", at(now + 3 * day), "ONE-SHOT-DELETED", false),
                    ("p1", at(now - 2 * day), "ONE-SHOT-PAST", false), ("m1", at(now - 60), "ONE-SHOT-IN-RESTART", false)];
        let tasks = |ids: &[&str]| rows.iter().filter(|r| ids.contains(&r.0))
            .map(|(id, cron, prompt, recurring)| json!({"id": id, "cron": cron, "prompt": prompt, "recurring": recurring, "createdAt": (now - 3 * day) * 1000}))
            .collect::<Vec<_>>();
        let carry = |ids: &[&str], s: i64| tline(json!({"type": "attachment", "timestamp": stamp(s), "attachment": {"type": "session_cron_carry", "tasks": tasks(ids), "ended": ids}}));
        let history = carry(&["r0", "a1", "f1", "d1", "p1", "m1"], now - 3 * day + 60)
            + &tline(json!({"type": "system", "subtype": "scheduled_task_fire", "taskId": "f1"}))
            + &launched("toolu_del", "CronDelete", json!({"id": "d1"}), json!({"id": "d1"}))
            + &launched("toolu_copy", "CronCreate", json!({"cron": rows[3].1, "prompt": rows[3].2, "recurring": false}), json!({"id": "d1", "recurring": false}))
            + &carry(&["r0"], now - 90);
        let env = Env::claude("one-shots", &history);
        let record = json!({"config_home": env.root.join("cfg")}).as_object().unwrap().clone();
        let said = |bound: u64| super::relaunch::stopped_timers_with_bound(&record, SID, bound, None).unwrap_or_default();
        let all = said(1 << 30);
        let (armed, missed) = all.split_once("MISSED").unwrap_or((&all, ""));
        assert!(armed.contains("KEPT-RECURRING") && armed.contains("ONE-SHOT-AHEAD"), "{all}");
        assert!(missed.contains("ONE-SHOT-IN-RESTART") && !armed.contains("ONE-SHOT-IN-RESTART"), "{all}");
        for gone in ["ONE-SHOT-FIRED", "ONE-SHOT-DELETED", "ONE-SHOT-PAST"] { assert!(!all.contains(gone), "{gone}: {all}"); }
        assert!(!all.contains("older timers may exist"), "{all}");
        let cut = said(carry(&["r0"], now - 90).len() as u64 + 10);
        assert!(cut.contains("KEPT-RECURRING") && cut.contains("older timers may exist"), "{cut}");
        let _ = fs::remove_dir_all(&env.root);
    }

    /// Fault 4: `armed_now` must not report pre-`/exit` session timers armed/carried before `record["started_at"]`,
    /// while keeping timers armed or carried at/after `started_at` and still ending fired one-shots.
    #[test]
    fn armed_now_ignores_pre_restart_timers_and_keeps_current_process_timers() {
        use fleetd_infra::time::{UtcTimestamp, Zone};
        let (now, zone) = (UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as i64), Zone::local());
        let stamp = |s: i64| UtcTimestamp::from_unix_parts(s, 0).unwrap().format_utc_seconds();
        let at_cron = |s: i64| {
            let (_, month, day) = zone.date_at(s);
            let of_day = s.saturating_add(zone.offset_at(s)).rem_euclid(86_400);
            format!("{} {} {day} {month} *", of_day / 60 % 60, of_day / 3_600)
        };
        let cron_call = |tid: &str, jid: &str, cron: &str, prompt: &str, recurring: bool, s: i64| {
            let ts = stamp(s);
            tline(json!({"type": "assistant", "timestamp": ts, "message": {"content": [{"type": "tool_use", "id": tid, "name": "CronCreate", "input": {"cron": cron, "prompt": prompt, "recurring": recurring}}]}}))
                + &tline(json!({"type": "user", "timestamp": ts, "message": {"content": [{"type": "tool_result", "tool_use_id": tid, "content": format!("Created job {jid}")}]}, "toolUseResult": {"id": jid, "recurring": recurring}}))
        };
        let pre_carry = tline(json!({
            "type": "attachment", "timestamp": stamp(now - 600),
            "attachment": {"type": "session_cron_carry", "tasks": [
                {"id": "j_pre", "cron": "*/15 * * * *", "prompt": "PRE-EXIT-CRON", "recurring": true, "createdAt": (now - 3600) * 1000}
            ]}
        }));
        let post_carry = tline(json!({
            "type": "attachment", "timestamp": stamp(now - 30),
            "attachment": {"type": "session_cron_carry", "tasks": [
                {"id": "j_carried", "cron": "0 * * * *", "prompt": "CARRIED-POST-START", "recurring": true, "createdAt": (now - 3600) * 1000},
                {"id": "j_post", "cron": "*/5 * * * *", "prompt": "POST-RESTART-CRON", "recurring": true, "createdAt": (now - 120) * 1000}
            ]}
        }));
        let history = cron_call("tu_pre", "j_pre", "*/15 * * * *", "PRE-EXIT-CRON", true, now - 3600)
            + &pre_carry
            + &cron_call("tu_post", "j_post", "*/5 * * * *", "POST-RESTART-CRON", true, now - 120)
            + &cron_call("tu_fire", "j_fire", &at_cron(now + 86_400), "POST-RESTART-FIRED", false, now - 100)
            + &tline(json!({"type": "system", "subtype": "scheduled_task_fire", "timestamp": stamp(now - 60), "taskId": "j_fire"}))
            + &cron_call("tu_fire2", "j_fire2", &at_cron(now + 86_400), "POST-RESTART-FIRED-NOTS", false, now - 90)
            + &tline(json!({"type": "system", "subtype": "scheduled_task_fire", "taskId": "j_fire2"}));
        let env = Env::claude("armed-now-relaunch", &history);
        let record = json!({
            "harness": "claude-native",
            "session": SID,
            "config_home": env.root.join("cfg"),
            "started_at": (now - 300) as f64
        })
        .as_object()
        .unwrap()
        .clone();
        let got = super::relaunch::armed_now(&record).expect("armed_now reads");
        let prompts: Vec<&str> = got.armed.iter().map(|(t, _)| t.prompt.as_str()).collect();
        assert!(!prompts.contains(&"PRE-EXIT-CRON"), "pre-/exit timer leaked as armed: {prompts:?}");
        assert!(prompts.contains(&"POST-RESTART-CRON"), "post-restart timer missing: {prompts:?}");
        assert!(!prompts.contains(&"POST-RESTART-FIRED"), "fired one-shot still listed: {prompts:?}");
        assert!(!prompts.contains(&"POST-RESTART-FIRED-NOTS"), "untimestamped fired one-shot still listed: {prompts:?}");
        // A post-restart carry (e.g., compaction after SIGTERM resume) still keeps timers it names even if createdAt < started_at.
        let env2 = Env::claude("armed-now-carry", &(history + &post_carry));
        let record2 = json!({
            "harness": "claude-native",
            "session": SID,
            "config_home": env2.root.join("cfg"),
            "started_at": (now - 300) as f64
        })
        .as_object()
        .unwrap()
        .clone();
        let got2 = super::relaunch::armed_now(&record2).expect("armed_now reads with post-start carry");
        let prompts2: Vec<&str> = got2.armed.iter().map(|(t, _)| t.prompt.as_str()).collect();
        assert!(prompts2.contains(&"CARRIED-POST-START"), "post-restart carried timer missing: {prompts2:?}");
        assert!(prompts2.contains(&"POST-RESTART-CRON"), "post-restart timer missing after carry: {prompts2:?}");
        assert!(!prompts2.contains(&"PRE-EXIT-CRON"), "pre-/exit timer leaked after carry: {prompts2:?}");
        let _ = fs::remove_dir_all(&env.root);
        let _ = fs::remove_dir_all(&env2.root);
    }

    /// /exit ends every in-process background agent, so a live one (by the transcript, or its row under the pane's
    /// footer) never has the exit typed over it: the relaunch is ACCEPTED and queued with nothing typed, does not fire
    /// while the work runs, and fires (types the exit) at the first look that reads the seat between turns with none
    /// running. The plan says the same.
    #[test]
    fn live_background_work_queues_the_drain_with_nothing_typed_and_it_fires_once_the_work_ends() {
        let env = Env::claude("busy", &(quiet_session() + &agent_running()));
        let records = env.root.join("_global/fleetd-front/seats");
        let (rc, plan) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{plan}");
        assert!(plan.contains("live background work") && plan.contains("agent a builder lane") && plan.contains("queued with nothing typed"), "the plan reads what the ask reads: {plan}");
        assert!(env.events().is_empty() && !env.queued(), "a plan types and queues nothing: {:?}", env.events());

        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("queued") && text.contains("live background work") && text.contains("agent a builder lane") && text.contains("nothing was typed"), "{text}");
        assert!(env.events().is_empty(), "nothing typed over the work: {:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("the drain is queued");
        assert_eq!(doc.get(crate::relaunchqueue::TURN_END), Some(&json!(true)), "{doc:?}");
        assert!(doc.get(crate::relaunchqueue::WAITS).and_then(Value::as_str).is_some_and(|w| w.contains("agent a builder lane")), "{doc:?}");
        let (_, status) = env.seat(&["status", "me"]);
        assert!(status.contains("[relaunch queued at") && status.contains("agent a builder lane") && status.contains("nothing typed"), "status says what it waits on: {status}");

        // Mid-turn: nothing typed.
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("its turn has not ended")), "{said:?}");
        assert!(env.events().is_empty(), "{:?}", env.events());

        // Between turns, the agent still runs: nothing typed, said once.
        turn_ended(&env);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("live background work") && s.contains("agent a builder lane")), "{said:?}");
        assert!(env.tick().is_empty(), "a hold is said once");
        assert!(env.events().is_empty(), "{:?}", env.events());

        // Its footer's agent row alone holds it too, and its running time moving is no new hold to say.
        env.transcript(&(quiet_session() + &agent_running() + &ended_notice("toolu_lane")));
        env.screen("  ⏵⏵ bypass permissions on · 2 background tasks\n  ● main\n  ◯ builder  Polling the gate  2h 38m 27s");
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("agent row \"◯ builder Polling the gate\"")), "{said:?}");
        env.screen("  ⏵⏵ bypass permissions on · 2 background tasks\n  ● main\n  ◯ builder  Polling the gate  2h 39m 3s");
        assert!(env.tick().is_empty(), "the row's clock moving is the same hold");
        assert!(env.events().is_empty(), "{:?}", env.events());

        // The work has ended and the seat is between turns: the look types the exit, as a drain with nothing to wait on does.
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("fired at its turn end")), "{said:?}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned()], "{:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("the typed queue stands until its process is gone");
        assert!(doc.get(crate::relaunchqueue::TURN_END).is_none() && doc.get(crate::relaunchqueue::WAITS).is_none(), "{doc:?}");

        // Then as every typed drain: the exit dialog is confirmed and the seat starts once its process is gone.
        env.screen(EXIT_DIALOG);
        assert!(env.tick().iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")));
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
        assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).count(), 1, "{:?}", env.events());
        assert!(!env.queued());
    }

    /// RED: a queue typed clear whose seat started an agent before its turn ended meets the exit dialog with that agent
    /// running. The dialog no longer stays up: Esc backs it out through the key door, nothing of the work is ended, and
    /// the queue becomes a turn-end one that waits on that work with nothing more typed, said in its status. Once the
    /// work ends, the exit is typed again and the dialog it opens is confirmed.
    #[test]
    fn work_at_the_exit_dialog_backs_it_out_and_the_relaunch_waits_in_the_queue() {
        let env = Env::claude("busy-after", &quiet_session());
        let records = env.root.join("_global/fleetd-front/seats");
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        env.transcript(&(quiet_session() + &agent_running()));
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("Esc backed it out") && s.contains("agent a builder lane")), "{said:?}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned(), "send \"\\u{1b}\" enter=false".to_owned()], "one Esc and no Enter: {:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("the relaunch stays queued");
        assert_eq!(doc.get(crate::relaunchqueue::TURN_END), Some(&json!(true)), "{doc:?}");
        assert!(doc.get(crate::relaunchqueue::WAITS).and_then(Value::as_str).is_some_and(|w| w.contains("agent a builder lane")), "{doc:?}");
        let (_, status) = env.seat(&["status", "me"]);
        assert!(status.contains("[relaunch queued at") && status.contains("agent a builder lane") && status.contains("nothing typed"), "status says what it waits on: {status}");

        // Back at its box, between turns, the agent still running: nothing typed, said once.
        env.screen("  ⏵⏵ bypass permissions on · 2 background tasks · ↓ to manage");
        turn_ended(&env);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("live background work") && s.contains("agent a builder lane")), "{said:?}");
        assert!(env.tick().is_empty(), "a hold is said once");
        assert_eq!(env.events().len(), 2, "{:?}", env.events());

        // The agent ends: the exit is typed again, and the dialog it opens is confirmed on its option.
        env.transcript(&(quiet_session() + &agent_running() + &ended_notice("toolu_lane")));
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("fired at its turn end")), "{said:?}");
        assert_eq!(env.events().last().map(String::as_str), Some("send \"/exit\" enter=true"), "{:?}", env.events());
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
        assert_eq!(env.events().last().map(String::as_str), Some("send \"\\r\" enter=false"), "{:?}", env.events());
        env.exit();
        assert!(env.tick().iter().any(|s| s.contains("queued relaunch fired")));
        assert!(!env.queued());
    }

    /// RED: no exit is typed into a pane whose answer cannot be read back. The relaunch waits with nothing typed and
    /// says why, over `--force` too, and types once the pane reads.
    #[test]
    fn no_exit_is_typed_into_a_pane_too_narrow_to_read_and_the_queue_says_why() {
        for words in [&[][..], &["--force"][..]] {
            let env = Env::claude("narrow-ask", &(quiet_session() + if words.is_empty() { String::new() } else { agent_running() }.as_str()));
            env.host.seen.lock().unwrap().narrow = Some(Narrow::Stays);
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 0, "{text}");
            assert!(env.events().is_empty() && env.queued(), "queued with nothing typed: {text} {:?}", env.events());
            assert!(text.contains("too narrow to read"), "{text}");
            let (_, status) = env.seat(&["status", "me"]);
            assert!(status.contains("[relaunch queued at") && status.contains("nothing typed") && status.contains("too narrow to read"), "{status}");

            // Its turn ends and the pane is still narrow: nothing typed, said once.
            turn_ended(&env);
            let said = env.tick();
            assert!(said.iter().any(|s| s.contains("too narrow to read")), "{said:?}");
            assert!(env.tick().is_empty() && env.events().is_empty(), "a hold is said once and types nothing: {:?}", env.events());

            // The pane takes the grid: the exit is typed, after the fit.
            env.host.seen.lock().unwrap().narrow = Some(Narrow::Fits("  \u{23f5}\u{23f5} bypass permissions on \u{b7} 1 shell".into()));
            let said = env.tick();
            assert!(said.iter().any(|s| s.contains("fired at its turn end")), "{said:?}");
            assert_eq!(env.events(), vec!["fit".to_owned(), "send \"/exit\" enter=true".to_owned()], "{said:?}");
        }
    }

    /// A narrow pane is fitted before its exit is typed, and what it then shows is what the ask judges by.
    #[test]
    fn a_narrow_pane_is_fitted_first_and_the_work_it_then_shows_holds_the_exit() {
        let env = Env::claude("narrow-fits", &quiet_session());
        env.host.seen.lock().unwrap().narrow = Some(Narrow::Fits("  \u{23f5}\u{23f5} bypass permissions on\n  \u{25cf} main\n  \u{25ef} builder  Polling the gate  2h 38m 27s".into()));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!((rc, env.events()), (0, vec!["fit".to_owned()]), "{text}");
        assert!(text.contains("agent row \"\u{25ef} builder Polling the gate\"") && text.contains("fleet set it to 120x40"), "{text}");
    }

    /// The queued exit was typed and its process runs on in a pane that went narrow after: the look fits it, reads the
    /// dialog, and [`background_work`] alone judges it: none runs confirms, an agent backs it out. Widening confirms nothing.
    #[test]
    fn a_typed_exit_in_a_pane_gone_narrow_is_fitted_and_its_dialog_judged_by_the_one_reader() {
        for (work, key) in [(false, "\r"), (true, "\u{1b}")] {
            let env = Env::claude("narrow-dialog", &quiet_session());
            assert_eq!(env.relaunch(&[]).0, 0);
            if work { env.transcript(&(quiet_session() + &agent_running())); }
            env.screen("  Backgroun\n  d work is\n  running\n");
            env.host.seen.lock().unwrap().narrow = Some(Narrow::Fits(EXIT_DIALOG.to_owned()));
            let said = env.tick();
            assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned(), "fit".to_owned(), format!("send {key:?} enter=false")], "{said:?}");
        }
    }

    /// A pane that stays narrow never waits in silence: its status says why, no key goes, and the reason is dropped once the
    /// pane reads. A dialog read there all the same is backed out with Esc, no work proven: a narrow screen proves none.
    #[test]
    fn a_typed_exit_in_a_pane_that_stays_narrow_says_so_and_never_confirms() {
        let env = Env::claude("narrow-stays", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        env.host.seen.lock().unwrap().narrow = Some(Narrow::Stays);
        env.screen("  Backgroun\n  d work is\n  running\n");
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("too narrow to read")), "{said:?}");
        assert!(env.tick().is_empty(), "said once");
        let status = env.seat(&["status", "me"]).1;
        assert!(status.contains("held:") && status.contains("too narrow to read"), "{status}");
        assert_eq!(env.events().len(), 1, "no key: {:?}", env.events());

        // Readable again and mid-turn: the old reason is gone from the status.
        env.host.seen.lock().unwrap().narrow = None;
        env.screen("  \u{23f5}\u{23f5} bypass permissions on \u{b7} 1 shell");
        env.tick();
        let status = env.seat(&["status", "me"]).1;
        assert!(status.contains("[relaunch queued at") && !status.contains("too narrow"), "{status}");

        env.host.seen.lock().unwrap().narrow = Some(Narrow::Stays);
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("Esc backed it out") && s.contains("too narrow to read")), "{said:?}");
        assert_eq!(env.events().last().map(String::as_str), Some("send \"\\u{1b}\" enter=false"), "{:?}", env.events());
        assert!(!env.events().iter().any(|e| e.contains("\\r")), "{:?}", env.events());
    }

    /// Review tooth: if the exit dialog leaves the screen while `queued_dialog` checks background work or settles
    /// presence, no stray Escape may be sent into the live pane and the queue must not flip to `turn_end`.
    #[test]
    fn queued_dialog_never_sends_stray_escape_when_exit_dialog_leaves_before_key() {
        let env = Env::claude("dialog-left-before-esc", &quiet_session());
        let records = env.root.join("_global/fleetd-front/seats");
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        env.transcript(&(quiet_session() + &agent_running()));
        env.screen(EXIT_DIALOG);
        env.host.seen.lock().unwrap().screen_on_draft = Some(crate::cliprompt::tests::CLAUDE_BOX.to_owned());
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("Esc was not typed") && s.contains("left the screen")), "{said:?}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned()], "no stray Escape sent: {:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("queue stays intact");
        assert!(doc.get(crate::relaunchqueue::TURN_END).is_none(), "queue must not flip to turn_end when Esc was not sent: {doc:?}");
    }

    /// RED: its only background work was a stale marker, a helper launched before its harness started whose transcript
    /// no census reads running. That is no work an exit ends, so the dialog its queued `/exit` opened is confirmed on
    /// its option, through the key door: now that the dialog is a named `seats.blocking_prompts` question, a plain send
    /// of Enter into it is refused and the seat would sit there deaf.
    #[test]
    fn the_exit_dialog_over_stale_only_work_is_confirmed_through_the_key_door() {
        let stale = tline(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_old", "name": "Agent", "input": {"description": "an old helper"}}]}}))
            + &tline(json!({"type": "user", "timestamp": "2026-12-18T10:00:00Z", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_old", "content": "ok"}]},
                            "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "a-old"}}));
        let mut env = Env::claude("dialog-stale", &(quiet_session() + &stale));
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 3600.0;
        env.duty.background_census = Some(crate::foldswitch::Censuses {
            // Its transcript is past DEFAULT_LIVE_MAX_AGE_S (4 h): the census reads it not running.
            alive: Arc::new(|_, _| Some(false)),
            settle: Arc::new(|_, _| Some(Vec::new())),
            started: Arc::new(move |_| Some(started)),
        });
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned()], "a stale marker holds nothing: {text}");
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned(), "send \"\\r\" enter=false".to_owned()], "{:?}", env.events());
        env.exit();
        assert!(env.tick().iter().any(|s| s.contains("queued relaunch fired")));
        assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).count(), 1, "{:?}", env.events());
    }

    /// RED: the exit was typed over running helpers, the page it opened listed 27 things, and no look read it for 9
    /// minutes. The queue record alone, whoever wrote it, has the next look answer the page; with no record of ours
    /// nothing is pressed; and `--now` reads the same page.
    #[test]
    fn a_long_exit_dialog_is_answered_from_the_queue_record_alone_and_never_without_one() {
        for page in [crate::cliprompt::tests::CLAUDE_EXIT_DIALOG_LONG.to_owned(), crate::cliprompt::tests::claude_exit_dialog_of_60()] {
            let env = Env::claude("dialog-long", &(quiet_session() + &agent_running()));
            env.screen(&page);
            assert!(env.tick().is_empty() && env.events().is_empty(), "a page fleet did not open: {:?}", env.events());

            env.screen(crate::cliprompt::tests::CLAUDE_BOX);
            let (rc, text) = env.relaunch(&["--force"]);
            assert_eq!((rc, env.events()), (0, vec!["send \"/exit\" enter=true".to_owned()]), "{text}");
            let printed = format!("● Here is the file:\n{}", page.lines().map(|s| format!("  {s}\n")).collect::<String>());
            env.screen(&printed);
            let report = env.tick();
            assert_eq!(env.events().len(), 1, "an indented file is not a prompt: {:?} {report:?}", env.events());
            env.screen(&page);
            let said = env.tick();
            assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
            assert_eq!(env.events().last().map(String::as_str), Some("send \"\\r\" enter=false"), "{:?}", env.events());

            let env = Env::claude("now-dialog-long", &quiet_session());
            env.host.seen.lock().unwrap().dialog_on_exit = Some(page);
            let (rc, text) = env.relaunch(&["--now", "probe"]);
            assert!(rc == 0 && !env.old_alive(), "{text} {:?}", env.events());
        }
    }

    /// RED (the same seat: its log said nothing for 9 minutes, then "nothing said why"): an exit typed into an ended turn that
    /// has not ended the process, with no page fleet reads in the pane, is said once, in the log and the status.
    /// A lost exit is typed once more, at the turn's end only; the second loss is the call for a person.
    #[test]
    fn a_typed_exit_that_was_lost_is_typed_once_more_at_the_turns_end_and_then_said() {
        let env = Env::claude("exit-unread", &quiet_session());
        let records = env.root.join("_global/fleetd-front/seats");
        let exits = || env.events().iter().filter(|e| e.contains("/exit")).count();
        let age = || {
            let mut doc = crate::relaunchqueue::read(&records, "me").unwrap();
            doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(crate::record::now_epoch() - 90.0));
            crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        };
        let unknown = "  A page fleet does not know\n  > 1. Go on\n    2. Go back\n";
        assert_eq!(env.relaunch(&[]).0, 0);
        let now = crate::record::now_epoch();
        let dir = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("counters.json"), json!({"call-at": now, "turn-opened-at": now}).to_string()).unwrap();
        age();
        env.tick();
        assert_eq!(exits(), 1, "a running turn takes no second exit: {:?}", env.events());
        turn_ended(&env);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("waits again")), "{said:?}");
        let said = env.tick();
        assert_eq!(exits(), 2, "typed once more: {said:?} {:?}", env.events());
        env.screen(unknown);
        assert!(env.tick().is_empty(), "an exit just typed is given its time");
        age();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("no exit question fleet reads")), "{said:?}");
        assert!(env.tick().is_empty(), "said once");
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        env.tick();
        assert_eq!(exits(), 2, "never a third: {:?}", env.events());
        assert!(env.seat(&["status", "me"]).1.contains("no exit question fleet reads"));
    }

    // danger: revert: a person pressed Stay on the exit question and fleet types the exit again over that answer
    #[test]
    fn a_stay_on_the_exit_question_is_never_typed_over() {
        let ask = |tag: &str| {
            let env = Env::claude(tag, &quiet_session());
            assert_eq!(env.relaunch(&[]).0, 0);
            env
        };
        let age = |env: &Env| {
            let records = env.root.join("_global/fleetd-front/seats");
            let mut doc = crate::relaunchqueue::read(&records, "me").unwrap();
            doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(crate::record::now_epoch() - 90.0));
            crate::relaunchqueue::write(&records, "me", &doc).unwrap();
        };
        let exits = |env: &Env| env.events().iter().filter(|e| e.contains("/exit")).count();
        let stays = |env: &Env| {
            env.screen(crate::cliprompt::tests::CLAUDE_BOX);
            for _ in 0..3 { env.tick(); }
            assert!(exits(env) == 1 && env.queued() && env.old_alive(), "{:?}", env.events());
        };
        // A look saw the question and could not answer it; later it is gone.
        let env = ask("stay-seen");
        env.screen(EXIT_DIALOG);
        env.host.seen.lock().unwrap().refuse_text = Some("\r".into());
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("was not confirmed")), "{said:?}");
        env.host.seen.lock().unwrap().refuse_text = None;
        age(&env);
        turn_ended(&env);
        stays(&env);
        assert!(env.seat(&["status", "me"]).1.contains("no exit question fleet reads"));
        // No look saw it until the one right before the second typing.
        let env = ask("stay-late");
        age(&env);
        turn_ended(&env);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("waits again")), "{said:?}");
        env.screen(EXIT_DIALOG);
        env.tick();
        assert_eq!(exits(&env), 1, "{:?}", env.events());
        stays(&env);
    }

    /// Sibling of the queued dialog: `--now` confirms the exit dialog its `/exit` opens on the dialog's option through
    /// the key door; a plain Enter into it, now a named seats.blocking_prompts question, is refused, and `--now` would
    /// wait out the relaunch exit wait and refuse with the old process still running.
    #[test]
    fn a_now_relaunch_confirms_the_exit_dialog_through_the_key_door() {
        let env = Env::claude("now-dialog", &quiet_session());
        env.host.seen.lock().unwrap().dialog_on_exit = Some(EXIT_DIALOG.to_owned());
        let (rc, text) = env.relaunch(&["--now", "probe"]);
        let ev = env.events();
        assert_eq!(rc, 0, "{text} {ev:?}");
        assert!(ev.iter().any(|e| e == "send \"\\r\" enter=false"), "{ev:?}");
        assert!(!env.old_alive(), "{ev:?}");
        assert_eq!(ev.iter().filter(|e| e.starts_with("start")).count(), 1, "{ev:?}");
    }

    #[test]
    fn dry_run_on_a_claude_seat_with_mcp_servers_plans_without_refusing_or_writing() {
        let env = Env::claude("dry-mcp", &(quiet_session() + &agent_running()));
        let global = env.root.join("_global");
        let standard = global.join("mcp/standard.json");
        fs::create_dir_all(standard.parent().unwrap()).unwrap();
        fs::write(&standard, json!({"mcpServers": {"agent-service": {"type": "http", "url": "https://agentmint.invalid/mcp"}}}).to_string()).unwrap();
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["mcp.standard_inventory"] = json!(standard.to_string_lossy());
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let published = global.join(crate::projection::LAUNCHES_DIR).join("me/servers.json");

        let (rc, plan) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "a plan must not refuse on MCP projection: {plan}");
        assert!(plan.contains("plan (nothing changed)") && plan.contains("agent a builder lane"), "{plan}");
        assert!(!published.exists(), "a plan must write no MCP projection file");
    }

    #[test]
    fn reasking_drain_while_exit_is_already_typed_and_work_started_preserves_the_exit_dialog_queue() {
        let env = Env::claude("reask-typed", &quiet_session());
        let records = env.root.join("_global/fleetd-front/seats");
        env.screen("  ⏵⏵ bypass permissions on · 1 shell · ↓ to manage");
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned()]);

        // Subagent starts mid-turn, and another caller asks a draining relaunch again.
        env.transcript(&(quiet_session() + &agent_running()));
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(env.events(), vec!["send \"/exit\" enter=true".to_owned()], "no second /exit typed: {:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("typed queue preserved");
        assert!(doc.get(crate::relaunchqueue::TURN_END).is_none(), "typed queue must not become turn_end: {doc:?}");

        // Turn ends into the exit dialog while the subagent runs: the typed queue reaches it, and backs it out.
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("exit dialog") && s.contains("Esc backed it out") && s.contains("agent a builder lane")), "{said:?}");
        assert!(!env.events().iter().any(|e| e.contains("\\r")), "{:?}", env.events());
        let doc = crate::relaunchqueue::read(&records, "me").expect("still queued");
        assert_eq!(doc.get(crate::relaunchqueue::TURN_END), Some(&json!(true)), "{doc:?}");
    }

    #[test]
    fn relaunch_by_kernel_does_not_walk_census_a_second_time_on_refusal_or_queue() {
        let mut env = Env::claude("kernel-census", &(quiet_session() + &agent_running()));
        let walks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&walks);
        let census = Arc::clone(&env.census);
        env.duty.census_fn = Some(Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            census.lock().unwrap().clone()
        }));

        let (rc, line) = env.duty.relaunch_by_kernel("me", &["--expect-pid".into(), "4242".into()]);
        assert_eq!(rc, Some(1), "{line}");
        assert_eq!(walks.swap(0, Ordering::SeqCst), 1, "refused kernel ask must walk census once, not twice");

        let (rc, line) = env.duty.relaunch_by_kernel("me", &[]);
        assert_eq!(rc, Some(0), "{line}");
        assert_eq!(walks.swap(0, Ordering::SeqCst), 1, "queued kernel ask must walk census once, not twice");
    }

    /// The start the queue fires reads them; the ask reads none of it.
    #[test]
    fn a_queued_kernel_ask_reads_no_more_over_a_long_transcript_than_a_short_one() {
        let read = |lines: usize| {
            let filler = tline(json!({"type": "attachment", "attachment": {"type": "note", "text": "the front of the environment ".repeat(40)}}));
            let env = Env::claude(&format!("ask-cost-{lines}"), &(quiet_session() + &filler.repeat(lines)));
            // The pane shows the seat's own agent row, so the transcript is not asked what runs.
            env.screen("  ⏵⏵ bypass permissions on · 1 background task\n  ● main\n  ◯ builder  Polling the gate  2m 3s");
            let (from, at) = (fleetd_infra::proc::thread_read_bytes(), Instant::now());
            let (rc, line) = env.duty.relaunch_by_kernel("me", &[]);
            let took = from.zip(fleetd_infra::proc::thread_read_bytes()).map(|(a, b)| b - a);
            assert_eq!(rc, Some(0), "{line}");
            assert!(line.contains("queued"), "{line}");
            eprintln!("METRIC queued ask over {lines} lines: read {took:?} bytes, {:.1} ms", at.elapsed().as_secs_f64() * 1000.0);
            let _ = fs::remove_dir_all(&env.root);
            took
        };
        let (Some(short), Some(long)) = (read(1), read(20_000)) else { panic!("this host does not read a thread's bytes") };
        assert!(long <= short + (64 << 10), "a queued ask read {long} bytes over a long transcript and {short} over a short one");
    }

    /// The timer scan keeps only the records that arm, end, fire or carry a timer: a transcript that merely holds the
    /// letters of "cron" (front, environment) is not decoded line by line at each start.
    #[test]
    fn the_timer_scan_keeps_only_timer_records() {
        let env = Env::claude("timer-scan", &timers_session());
        let path = env.root.join("cfg/projects/p").join(format!("{SID}.jsonl"));
        let want = crate::fold::armed_timers(&super::relaunch::timer_records(&path, u64::MAX >> 1).unwrap(), 0);
        assert!(!want.is_empty());
        let filler = tline(json!({"type": "user", "message": {"content": "the front environment's scheduler is recurring"}})).repeat(500);
        env.transcript(&(filler.clone() + &timers_session() + &filler));
        let got = super::relaunch::timer_records(&path, u64::MAX >> 1).unwrap();
        assert_eq!(crate::fold::armed_timers(&got, 0), want);
        assert!(got.len() < 100, "{} records were decoded for {} timers", got.len(), want.len());
        let _ = fs::remove_dir_all(&env.root);
    }

    // danger: release: prevents seats.relaunch.timers from leaking tens of MiB of unprojected transcript Values past the box_fleetd_mb release gate
    #[test]
    fn timer_records_projects_minimal_fields_drops_false_positives_and_bounds_cache() {
        use fleetd_infra::time::UtcTimestamp;
        let now = UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as i64);
        let at = UtcTimestamp::from_unix_parts(now - 60, 0).unwrap().format_utc_seconds();
        let big = "Z".repeat(32 * 1024);

        let mut body = String::new();
        // 40 large false-positive lines mentioning timer keywords in prose/file reads (not actual timer/watch records).
        for i in 0..40 {
            let kw = ["CronCreate", "CronDelete", "session_cron_carry", "scheduled_task_fire", "scheduledTaskId"][i % 5];
            body.push_str(&tline(json!({
                "type": "user",
                "timestamp": at,
                "message": {"content": format!("reading code mentioning {kw} #{i} {big}")},
            })));
        }
        // 20 large <task-notification> lines: 10 non-terminal (killed/stopped, ignored) + 10 completed with huge <result>.
        for i in 0..10 {
            body.push_str(&tline(json!({
                "type": "queue-operation",
                "content": format!("<task-notification>\n<task-id>bg_live_{i}</task-id>\n<status>killed</status>\n<result>{big}</result>\n</task-notification>"),
            })));
            body.push_str(&tline(json!({
                "type": "queue-operation",
                "content": format!("<task-notification>\n<task-id>bg_done_{i}</task-id>\n<status>completed</status>\n<result>{big}</result>\n</task-notification>"),
            })));
        }
        // Real CronCreate with huge thinking block + text-only fallback job id in a huge tool_result content.
        body.push_str(&tline(json!({
            "type": "assistant",
            "timestamp": at,
            "message": {"content": [
                {"type": "thinking", "thinking": big, "signature": "sig"},
                {"type": "tool_use", "id": "tu_cc_fb", "name": "CronCreate", "input": {"cron": "*/11 * * * *", "prompt": "FALLBACK-JOB", "recurring": true}}
            ]}
        })));
        body.push_str(&tline(json!({
            "type": "user",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "tu_cc_fb", "content": format!("Created job fb_99\n{big}")}
            ]},
            "toolUseResult": {"stdout": big}
        })));
        // Real CronCreate with toolUseResult.id + huge toolUseResult blob.
        body.push_str(&tline(json!({
            "type": "assistant",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_use", "id": "tu_cc_tur", "name": "CronCreate", "input": {"cron": "*/13 * * * *", "prompt": "TUR-JOB", "recurring": true}}
            ]}
        })));
        body.push_str(&tline(json!({
            "type": "user",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "tu_cc_tur", "content": big}
            ]},
            "toolUseResult": {"id": "tur_13", "recurring": true, "durable": false, "stdout": big}
        })));
        // Real background Bash (running vs completed) with huge stdout on tool_result & toolUseResult.
        body.push_str(&tline(json!({
            "type": "assistant",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_use", "id": "tu_bg_live", "name": "Bash", "input": {"command": "LIVE-BG-CMD", "run_in_background": true}},
                {"type": "tool_use", "id": "tu_bg_done", "name": "Bash", "input": {"command": "DONE-BG-CMD", "run_in_background": true}}
            ]}
        })));
        body.push_str(&tline(json!({
            "type": "user",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "tu_bg_live", "content": big}
            ]},
            "toolUseResult": {"backgroundTaskId": "bg_live_0", "stdout": big}
        })));
        body.push_str(&tline(json!({
            "type": "user",
            "timestamp": at,
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "tu_bg_done", "content": big}
            ]},
            "toolUseResult": {"backgroundTaskId": "bg_done_0", "stdout": big}
        })));
        body.push_str(&tline(json!({
            "type": "queue-operation",
            "content": format!("<task-notification>\n<task-id>bg_done_0</task-id>\n<status>completed</status>\n<result>{big}</result>\n</task-notification>"),
        })));

        let env = Env::claude("timer-mem-proj", &body);
        let path = env.root.join("cfg/projects/p").join(format!("{SID}.jsonl"));
        let got = super::relaunch::timer_records(&path, 128 << 20).unwrap();

        // Exact behavioral parity for armed_timers + stopped_timers (including text-fallback job id & watches).
        let timers = crate::fold::armed_timers(&got, 0);
        assert!(timers.iter().any(|t| t.id == "fb_99" && t.prompt == "FALLBACK-JOB"), "fallback job missing: {timers:?}");
        assert!(timers.iter().any(|t| t.id == "tur_13" && t.prompt == "TUR-JOB"), "toolUseResult job missing: {timers:?}");
        let record = json!({"config_home": env.root.join("cfg"), "started_at": now - 3_600}).as_object().unwrap().clone();
        let said = super::relaunch::stopped_timers(&record, SID, None).unwrap_or_default();
        assert!(said.contains("FALLBACK-JOB") && said.contains("TUR-JOB") && said.contains("LIVE-BG-CMD"), "{said}");
        assert!(!said.contains("DONE-BG-CMD"), "completed watch must not be named: {said}");

        // False positives and non-terminal notifications dropped; retained payloads compact (< 32 KiB total).
        let got_heap = fleetd_infra::heap::bytes_of(&got);
        assert!(
            got.len() <= 20,
            "false-positive prose and non-terminal notifications must not be kept (got {} rows)",
            got.len()
        );
        assert!(
            got_heap < 32 * 1024,
            "projected timer_records heap must stay < 32 KiB on >2 MiB noisy transcript (got {got_heap} B)"
        );

        let _ = fs::remove_dir_all(&env.root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timer_records_warm_incremental_cache_skips_rereading_transcript() {
        let filler = tline(json!({"type": "user", "message": {"content": "x".repeat(2000)}})).repeat(1800);
        let body = filler + &timers_session();
        let env = Env::claude("timer-cache-rchar", &body);
        let path = env.root.join("cfg/projects/p").join(format!("{SID}.jsonl"));
        let file_len = fs::metadata(&path).unwrap().len();
        assert!(file_len > 3_000_000, "fixture must be > 3 MB (got {file_len})");

        let cold = super::relaunch::timer_records(&path, 128 << 20).unwrap();
        let want = crate::fold::armed_timers(&cold, 0);
        assert!(!want.is_empty());

        // 4 warm calls on unchanged >3 MB transcript must read < 64 KiB total (not ~14+ MB).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            let warm = super::relaunch::timer_records(&path, 128 << 20).unwrap();
            assert_eq!(crate::fold::armed_timers(&warm, 0), want);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "4 warm timer_records calls on a {file_len}-byte transcript read {warm_rchar} bytes (must be < 64 KiB)"
        );

        // Appending a new CronCreate is observed incrementally without re-reading the whole transcript.
        let added = launched(
            "toolu_inc1",
            "CronCreate",
            json!({"cron": "*/7 * * * *", "prompt": "INC-TIMER", "recurring": true}),
            json!({"id": "inc1", "humanSchedule": "*/7 * * * *", "recurring": true, "durable": false}),
        );
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(added.as_bytes()).unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after_inc = super::relaunch::timer_records(&path, 128 << 20).unwrap();
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        let inc_timers = crate::fold::armed_timers(&after_inc, 0);
        assert!(inc_timers.iter().any(|t| t.prompt == "INC-TIMER"), "appended timer missing: {inc_timers:?}");
        assert!(inc_rchar < 64 * 1024, "incremental tail scan read {inc_rchar} bytes");

        // Tighter bound trims older records; wider bound re-scans accurately.
        let tight = super::relaunch::timer_records(&path, added.len() as u64 + 64).unwrap();
        let tight_timers = crate::fold::armed_timers(&tight, 0);
        assert!(tight_timers.iter().any(|t| t.prompt == "INC-TIMER"));
        assert!(tight_timers.len() < inc_timers.len(), "tighter bound should exclude older timers");
        let wide = super::relaunch::timer_records(&path, 128 << 20).unwrap();
        assert_eq!(crate::fold::armed_timers(&wide, 0), inc_timers);

        // Truncation/rewrite invalidates cache cleanly.
        env.transcript(&added);
        let rew = super::relaunch::timer_records(&path, 128 << 20).unwrap();
        assert_eq!(crate::fold::armed_timers(&rew, 0).len(), 1);

        // Symlink swap still fails closed via open_own.
        let target = env.root.join("other.jsonl");
        fs::write(&target, &added).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(super::relaunch::timer_records(&path, 128 << 20).is_err(), "symlink must fail closed");

        let _ = fs::remove_dir_all(&env.root);
    }

    /// `--force` queues over live work and confirms the dialog without waiting on it.
    #[test]
    fn force_queues_over_live_background_work() {
        let env = Env::claude("force", &(quiet_session() + &agent_running()));
        let (rc, text) = env.relaunch(&["--force"]);
        assert_eq!(rc, 0, "{text}");
        env.screen(EXIT_DIALOG);
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
    }

    /// A queue another start overtook (the seat already runs a new process) is dropped, never fired over it.
    #[test]
    fn a_queue_overtaken_by_another_start_is_dropped() {
        let env = Env::claude("overtaken", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        let _ = fs::remove_dir_all(&env.host.old_proc);
        let mut census = Census::default();
        let mut row = env.census.lock().unwrap().rows[0].clone();
        row.pid = 999;
        census.rows.push(row);
        census.by_seat.insert("me".into(), vec![999]);
        *env.census.lock().unwrap() = census;
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("already runs again")), "{said:?}");
        assert!(!env.queued());
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
    }

    /// RED ON MAIN: a relaunch's record names the pane its start made, by `--now` and by the queued fire alike, so
    /// `seat where` names the new handle, never the closed one.
    #[test]
    fn a_relaunch_binds_the_record_to_the_new_pane() {
        let handle_of = |env: &Env| {
            let (rc, text) = env.seat(&["where", "me", "--json"]);
            assert_eq!(rc, 0, "{text}");
            serde_json::from_str::<Value>(&text).unwrap()["handle"].as_str().unwrap_or_default().to_owned()
        };
        let env = Env::new("bind-now", "", true, false, json!({}));
        assert_eq!(handle_of(&env), "pane-1");
        let (rc, text) = env.relaunch(&["--now", "plugin dirs"]);
        assert_eq!(rc, 0, "{text}");
        assert_eq!(handle_of(&env), "pane-new", "--now binds the new pane");

        let env = Env::claude("bind-queued", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        env.exit();
        assert!(env.tick().iter().any(|s| s.contains("fired")));
        assert_eq!(handle_of(&env), "pane-new", "the queued fire binds the new pane");
    }

    /// RED ON MAIN: a seat whose record names a process that is gone, while the census proves its program running and
    /// its own hooks saw a call a minute ago, reads mid-turn, not between.
    #[test]
    fn a_stale_recorded_pid_does_not_close_a_live_seats_turn() {
        let env = Env::claude("stale-pid", &quiet_session());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["session_pid"] = json!(133062);
        doc["session_pid_identity"] = json!("proc:1");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let hooks = env.root.join("_global/.state/reflex-state").join(SID);
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("counters.json"), json!({"turn-opened-at": now - 1000.0, "call-at": now - 60.0, "turn-ended-at": now - 2200.0}).to_string()).unwrap();
        let (rc, text) = env.seat(&["state", "me", "--json"]);
        assert_eq!(rc, 0, "{text}");
        let seen: Value = serde_json::from_str(&text).unwrap();
        let seen = seen["seen"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>();
        assert!(seen.contains(&"program=running"), "the census proves it running: {seen:?}");
        assert!(seen.contains(&"turn=mid"), "a gone recorded pid must not close a live seat's turn: {seen:?}");
    }
    #[test]
    fn a_typed_resume_whose_first_turn_is_refused_records_the_switch_and_says_do_not_resume_again() {
        let env = Env::claude("resume-first-refused", &quiet_session());
        env.host.seen.lock().unwrap().refuse_text = Some("[fleet switch]".into());
        let placed = super::CliAnswer { lines: Vec::new(), notes: Vec::new(), rc: 0 };
        let ans = super::switch_resume(&env.duty, "lead", "me", "old-sid", "new-sid", &Ok(None), placed, false);
        let text = format!("{:?} {:?}", ans.lines, ans.notes);
        assert!(env.host.seen.lock().unwrap().events.iter().any(|e| e.contains("/resume new-sid")), "the resume went in: {text}");
        assert!(!text.contains("Nothing else changed"), "a typed resume never says nothing changed: {text}");
        assert!(text.contains("do not resume again"), "{text}");
        let doc = crate::foldswitch::read(&env.duty.global_dir, "me").expect("the switch record is written once /resume is typed");
        assert_eq!(doc.get("lead_session").and_then(Value::as_str), Some("new-sid"));
    }

    /// RED ON MAIN: a wake into a pane Orca calls `terminal_handle_stale` rebinds the seat once (`fleet seat rebind
    /// --apply`'s path) and types the line once more into the pane its process holds: one typed line, no refusal for
    /// the lead.
    #[test]
    fn a_stale_handle_is_rebound_once_and_the_wake_goes_in() {
        let env = Env::claude("stale-wake", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        *env.panes.lock().unwrap() = vec![PaneInfo { handle: "pane-2".into(), alive: true, leader: Some(LEADER), title: None }];
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(ref s) if s.contains("rebound -> pane-2")), "{typed:?}");
        assert_eq!(env.host.seen.lock().unwrap().sent_to, vec!["pane-2".to_owned()], "exactly one line, into the live pane");
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-2"));

        // A stale refusal no rebind can cure (no live pane holds the seat) is answered as it was, typed nowhere.
        let env = Env::claude("stale-nowhere", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Refused(ref w) if w.contains("terminal_handle_stale") && w.contains("a rebind did not move it")), "{typed:?}");
        assert!(env.host.seen.lock().unwrap().sent_to.is_empty());
    }

    /// THE DOOR. `fleet seat type` and every resident pass behind it type nothing while the question shows and answer
    /// HELD, the answer a pass spends nothing on, so the line goes in once the question is gone. `fleet seat key` is a
    /// person's own answer, and works.
    #[test]
    fn a_line_for_a_seat_at_its_clis_question_is_held_and_goes_in_once_it_is_answered() {
        let mut env = Env::claude("asking", &quiet_session());
        let (double, global) = (env.host.clone(), env.duty.global_dir.clone());
        env.duty.host_fn = Some(Arc::new(move |_| {
            let settings = super::DutyHostSettings { global: &global, state_root: &global };
            Ok(Box::new(crate::host::Typing::over(Box::new(double.clone()), global.clone(), &settings)) as Box<dyn PaneHost>)
        }));
        env.screen(crate::cliprompt::tests::CLAUDE_ACCOUNT);
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert_eq!(env.events(), Vec::<String>::new(), "{typed:?}");
        assert!(matches!(&typed, super::TypeAs::Held(why) if why.contains("This session belongs to another account")), "{typed:?}");
        let (rc, said) = env.seat(&["key", "me", "enter"]);
        assert_eq!((rc, env.events()), (0, vec!["send \"\\r\" enter=false".to_owned()]), "{said}");
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(_)), "{typed:?}");
        assert!(env.events().last().is_some_and(|e| e.contains("re-arm your wait") && e.ends_with("enter=true")), "{:?}", env.events());
    }

    // danger: refusal: an agent one Esc cut hears nothing and answers its goal check for hours, or a line for it is refused.
    /// A cut turn holds no line and no restart; past `seats.hand_stop_wait_min` with nobody's word the agent is told once.
    #[test]
    fn an_agent_cut_by_esc_can_be_written_to_and_is_told_once_to_carry_on() {
        let env = Env::claude("cut-by-esc", &quiet_session());
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        let (now, record) = (crate::record::now_epoch(), || env.duty.register().get_map("me").unwrap().unwrap());
        let said = |ago: f64, text: &str| format!("{}\n", json!({"type": "user", "timestamp": crate::record::epoch_ts(now - ago).unwrap(), "message": {"role": "user", "content": text}}));
        let cut = |ago: f64| quiet_session() + &said(ago, "[Request interrupted by user for tool use]");
        let told = || env.duty.carry_on_after_esc("me", &record(), now);
        env.transcript(&cut(540.0));
        assert!(told().is_none() && env.events().is_empty(), "nine minutes: {:?}", env.events());
        let wake = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(wake, super::TypeAs::Sent(_)), "a cut holds no line: {wake:?}");
        let (rc, answer) = env.seat(&["type", "me", "--text", "read row 1"]);
        assert_eq!(rc, 0, "nor another agent's: {answer}");
        let before = env.events().len();
        env.transcript(&(cut(660.0) + &said(5.0, "go on")));
        assert!(told().is_none(), "his word is there");
        env.transcript(&(cut(660.0) + &said(5.0, "[from beacons] re-arm your wait")));
        assert!(told().is_none(), "a turn runs");
        assert_eq!(env.events().len(), before);
        env.transcript(&cut(660.0));
        let sent = told();
        assert!(matches!(sent, Some(super::TypeAs::Sent(_))), "{sent:?}");
        let line = env.events().last().cloned().unwrap_or_default();
        assert!(line.contains("[from seat-health] Your turn was cut by Esc at") && line.contains("Carry on"), "{line}");
        env.transcript(&(cut(660.0) + &said(1.0, "[from seat-health] Your turn was cut by Esc at 04:57 PST") + &format!("{}\n", json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": []}}))));
        assert!(told().is_none(), "once");
        // An Escape fleet pressed itself leaves the same entry.
        env.transcript(&cut(660.0));
        let handle = record()["handle"].as_str().unwrap().to_owned();
        fleetd_infra::panetyped::record(&env.duty.global_dir, "orca/send", Some(&handle), crate::atrest::ESCAPE, now - 661.0).unwrap();
        assert!(told().is_none(), "fleet's own Escape");
    }

    // danger: refusal: an ask for a seat at its pace rest never reaches it, or a line goes in through a wall's rest or a person's.
    /// The pace's asks go in through the one rest the pace wrote; every other line and every other rest is refused.
    #[test]
    fn an_ask_goes_in_through_the_paces_own_rest_and_through_no_other() {
        let env = Env::claude("past-rest", &quiet_session());
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        let now = crate::record::now_epoch();
        let put = |at: f64| super::seat_type_past_rest(&env.duty, "me", "fleet-autoswitch", "1 ask waits", at);
        let rest = |by: &str| crate::wake::rest::mark(&env.duty.global_dir, "me", "past the pace", by, "derived", Some(now + 3600.0), now).unwrap().at;
        let at = rest(crate::walldoor::BY);
        assert!(matches!(put(at), super::TypeAs::Held(_)), "a wall's rest");
        let at = rest("fleet-autoswitch");
        assert!(matches!(put(at - 1.0), super::TypeAs::Held(_)), "another rest of its own");
        assert!(matches!(super::seat_type_as(&env.duty, "me", "beacons", "re-arm"), super::TypeAs::Held(_)), "a plain line");
        assert!(env.events().is_empty(), "{:?}", env.events());
        let typed = put(at);
        assert!(matches!(typed, super::TypeAs::Sent(_)) && env.events().last().is_some_and(|e| e.contains("1 ask waits")), "{typed:?} {:?}", env.events());
    }

    // danger: reached-people: a seat stands at a page nobody recorded, fleet's lines wait there, and no lead hears of it or can answer it.
    /// Fleet's own line waits at an unknown page and its lead is shown the page; `fleet seat type` and `fleet seat key` go in.
    #[test]
    fn an_unknown_page_keeps_fleets_line_waiting_and_shows_the_lead_and_the_asked_doors_go_in() {
        let env = Env::claude("unknown-page", &quiet_session());
        let wake = || super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        env.screen("────────────────\n Let this helper use the browser?\n\n ❯ 1. Yes\n   2. No\n");
        let typed = wake();
        assert!(matches!(&typed, super::TypeAs::Held(why) if why.contains("Let this helper use the browser")) && env.events().is_empty(), "{typed:?} {:?}", env.events());
        let now = crate::record::now_epoch();
        assert!(env.duty.standing_pages(now, 300.0).is_empty(), "a page just met is no news yet");
        let told = env.duty.standing_pages(now, 0.0);
        assert!(told.len() == 1 && told[0].0 == "me" && told[0].2.contains("❯ 1. Yes") && told[0].2.contains("fleet seat key me"), "{told:?}");
        let (rc, said) = env.seat(&["type", "me", "--text", "go on"]);
        assert!(rc == 0 && env.events().last().is_some_and(|e| e.contains("go on") && e.ends_with("enter=true")), "{said} {:?}", env.events());
        let (rc, said) = env.seat(&["key", "me", "enter"]);
        assert_eq!((rc, env.events().last().map(String::as_str)), (0, Some("send \"\\r\" enter=false")), "{said}");
        env.screen(crate::cliprompt::tests::CLAUDE_BOX);
        assert!(matches!(wake(), super::TypeAs::Sent(_)) && env.duty.standing_pages(now, 0.0).is_empty(), "the kept line goes in once the box is back");

        // An agent that is over shows no page, and its entry is dropped: archived, closed, or its program ended.
        let global = env.duty.global_dir.clone();
        let met = || { env.screen(" Let this helper use the browser?\n\n ❯ 1. Yes\n"); wake(); assert_eq!(env.duty.standing_pages(now, 0.0).len(), 1); };
        met();
        crate::record::archive_mark(&global, "me", "test seat until passed", "fleet-console", "auto-archive", now).expect("archive");
        assert!(env.duty.standing_pages(now, 0.0).is_empty(), "an archived agent");
        crate::record::archive_end(&global, "me", "owner", "owner", None, now).expect("unarchive");
        assert!(env.duty.standing_pages(now, 0.0).is_empty(), "its entry was dropped, not hidden");
        met();
        let closed = [(crate::wake::rest::CLOSED.to_owned(), json!({"pane": "pane-1"}))].into_iter().collect();
        crate::wake::rest::mark_with(&global, "me", "done", "lead", "owner", None, now, closed).expect("close");
        assert!(env.duty.standing_pages(now, 0.0).is_empty(), "a closed agent");
        crate::wake::rest::end(&global, "me", "lead", "owner", None, now).expect("end the rest");
        met();
        env.census.lock().unwrap().rows.clear();
        env.census.lock().unwrap().by_seat.clear();
        assert!(env.duty.standing_pages(now, 0.0).is_empty(), "an agent whose program ended");
    }

    #[test]
    fn a_page_at_a_sleeping_expert_raises_no_alarm_and_an_awake_seat_still_raises_one() {
        let env = Env::claude("page-asleep", &quiet_session());
        let now = crate::record::now_epoch();
        let write = |seat: &str, rec: Value| {
            let mut map = rec.as_object().unwrap().clone();
            crate::record::put_map(&env.duty.register(), seat, &mut map).unwrap();
        };
        let rec = |seat: &str| json!({"seat": seat, "harness": "claude-native", "pane_host": "double", "handle": "pane-1"});
        // Both seats run a process: standing_pages reads the program fact too, and a seat with no process at all is over
        // before its record is read.
        write("awake", rec("awake"));
        write("sleeping", {
            let mut r = rec("sleeping");
            // The sleeping expert: its goal ended and its seat was stopped on purpose.
            r["expert"] = json!({"topic": "fleetd front", "sid": SID, "until": now - 3600.0});
            r["stopped"] = json!({"by": "fleet-demokd-expert", "at": crate::wake::rest::epoch_ts(now - 3600.0)});
            r
        });
        let proc_of = |pid: i32, comm: &str| {
            let dir = env.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
        };
        let row = |pid: i32, seat: &str| Row {
            pid, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some(seat.into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-1".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        proc_of(901, "claude");
        proc_of(902, "claude");
        let mut census = Census::default();
        census.rows.push(row(901, "awake"));
        census.rows.push(row(902, "sleeping"));
        census.by_seat.insert("awake".into(), vec![901]);
        census.by_seat.insert("sleeping".into(), vec![902]);
        // An expert past its end that nobody stopped still runs: it is no sleeping one.
        write("ended", {
            let mut r = rec("ended");
            r["expert"] = json!({"topic": "fleetd front", "sid": SID, "until": now - 3600.0});
            r
        });
        proc_of(903, "claude");
        census.rows.push(row(903, "ended"));
        census.by_seat.insert("ended".into(), vec![903]);
        *env.census.lock().unwrap() = census;
        let page = "────────────────\n Let this helper use the browser?\n\n ❯ 1. Yes\n   2. No\n";
        env.screen(page);
        // One automatic line meets the page in each seat's pane: the page starts standing in both.
        for seat in ["sleeping", "awake", "ended"] {
            assert!(matches!(super::seat_type_as(&env.duty, seat, "beacons", "re-arm your wait"), super::TypeAs::Held(why) if why.contains(crate::host::UNKNOWN_PAGE)), "{seat}: the page stands");
        }
        // One pass over the standing pages, read at the same instant for both seats.
        let told = env.duty.standing_pages(now, 0.0);
        // CONTROL (must not change): the awake seat's page alarms, with its screen and its answer door.
        let awake = told.iter().find(|(seat, _, _)| seat == "awake");
        assert!(awake.is_some() && awake.unwrap().2.contains("❯ 1. Yes") && awake.unwrap().2.contains("fleet seat key awake"), "{told:?}");
        // The sleeping expert: the same page raises no alarm.
        assert!(told.iter().all(|(seat, _, _)| seat != "sleeping"), "a page at a sleeping expert raises no alarm: {told:?}");
        assert!(told.iter().any(|(seat, _, _)| seat == "ended"), "an ended expert that was not stopped alarms: {told:?}");
    }

    #[test]
    fn a_stale_handle_adopted_without_moving_panes_is_not_retried() {
        let env = Env::claude("stale-adopted-same", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        {
            let mut census = env.census.lock().unwrap();
            census.by_seat.clear();
            let row = &mut census.rows[0];
            row.seat = None;
            row.session = Some(SID.into());
            row.pane = None;
            row.leader = None;
        }
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(
            matches!(typed, super::TypeAs::Refused(ref w) if w.contains("terminal_handle_stale") && w.contains("a rebind did not move it") && w.contains("adopted process")),
            "{typed:?}"
        );
        assert_eq!(
            env.host.seen.lock().unwrap().send_attempts,
            vec!["pane-1".to_owned()],
            "unchanged stale handle after R::Adopted must not trigger a second send attempt"
        );
        assert!(env.host.seen.lock().unwrap().sent_to.is_empty());
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-1"));

        // When R::Adopted moves the record to a different live pane, `seat_type_as` retries once into the new pane.
        let env = Env::claude("stale-adopted-moved", &quiet_session());
        env.host.seen.lock().unwrap().stale = Some("pane-1".into());
        {
            let mut census = env.census.lock().unwrap();
            census.by_seat.clear();
            let row = &mut census.rows[0];
            row.seat = None;
            row.session = Some(SID.into());
            row.pane = None;
            row.leader = Some(LEADER);
        }
        *env.panes.lock().unwrap() = vec![PaneInfo { handle: "pane-2".into(), alive: true, leader: Some(LEADER), title: None }];
        let typed = super::seat_type_as(&env.duty, "me", "beacons", "re-arm your wait");
        assert!(matches!(typed, super::TypeAs::Sent(ref s) if s.contains("adopted process")), "{typed:?}");
        assert_eq!(env.host.seen.lock().unwrap().send_attempts, vec!["pane-1".to_owned(), "pane-2".to_owned()]);
        assert_eq!(env.host.seen.lock().unwrap().sent_to, vec!["pane-2".to_owned()]);
        let (_, text) = env.seat(&["where", "me", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["handle"], json!("pane-2"));
    }

    #[test]
    fn queued_dialog_confirms_exit_dialog_only_once_when_scrollback_persists() {
        let env = Env::claude("dialog-once", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        env.screen(EXIT_DIALOG);
        let first = env.tick();
        assert!(first.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{first:?}");
        assert_eq!(env.events().iter().filter(|e| *e == "send \"\\r\" enter=false").count(), 1, "{:?}", env.events());

        let second = env.tick();
        assert!(second.is_empty(), "a 2nd tick over persistent dialog scrollback must stay quiet: {second:?}");
        assert_eq!(env.events().iter().filter(|e| *e == "send \"\\r\" enter=false").count(), 1, "Enter must not be resent: {:?}", env.events());
    }

    #[test]
    fn rebind_started_with_unchanged_handle_clears_stale_session_pid() {
        use crate::wake::rebind::{record_start, Launch};
        let env = Env::claude("rebind-same-handle", &quiet_session());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["session_pid"] = json!(133062);
        doc["session_pid_identity"] = json!("proc:1");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let prior = env.duty.register().get_map("me").unwrap().unwrap();
        let launch = Launch { handle: "pane-1", pane_key: None, by: "relaunch", asked_by: None, session: Some(SID), role: None, started: None };
        record_start(&env.duty.register(), "me", &prior, &launch, None).expect("an unchanged handle still publishes the start");
        let after = env.duty.register().get_map("me").unwrap().unwrap();
        assert_eq!(after.get("handle").and_then(Value::as_str), Some("pane-1"), "{after:?}");
        assert!(after.get("session_pid").is_none_or(Value::is_null), "stale session_pid must be cleared: {after:?}");
        assert!(after.get("session_pid_identity").is_none_or(Value::is_null), "stale session_pid_identity must be cleared: {after:?}");
        assert_eq!(after.get("session").and_then(Value::as_str), Some(SID), "the start's session is published: {after:?}");
        assert_eq!(after.get("started_by").and_then(Value::as_str), Some("relaunch"), "{after:?}");
        // A competing start that moved the record in between is never rolled back.
        let err = record_start(&env.duty.register(), "me", &prior, &launch, None).unwrap_err();
        assert!(err.contains("changed"), "{err}");
    }

    /// A stop and at once a start: the waker's look clears the ended process between the start's read of the record and its
    /// write, or binds the new one where the start proved none, as under a host whose panes no process names. The start is still
    /// the record's; a process on another talk refuses it.
    #[test]
    fn a_start_is_recorded_though_the_live_set_look_cleared_the_ended_process_meanwhile() {
        use crate::wake::rebind::{record_start, Launch};
        let own = || Some(crate::wake::rebind::Proven { pid: 999, identity: "proc:77".into(), session: None });
        for (now, proven, goes) in [
            (json!([null, null, "s-1"]), None, Some(json!(null))), (json!([4242, "proc:7", "s-1"]), None, Some(json!(4242))), (json!([4242, "proc:7", "s-2"]), None, None),
            (json!([4242, "proc:7", "s-1"]), own(), Some(json!(999))),
        ] {
            let env = Env::claude("rebind-cleared-pid", &quiet_session());
            let register = env.duty.register();
            let set = |row: &Value| register.update_map("me", |r| { for (at, k) in ["session_pid", "session_pid_identity", "session"].iter().enumerate() { r.insert((*k).into(), row[at].clone()); } true }).unwrap();
            assert!(set(&json!([133062, "proc:1", "s-0"])));
            let prior = register.get_map("me").unwrap().unwrap();
            assert!(set(&now));
            let launch = Launch { handle: "pane-1", pane_key: None, by: "spawn", asked_by: None, session: Some("s-1"), role: None, started: None };
            let said = record_start(&register, "me", &prior, &launch, proven);
            assert_eq!(said.is_ok(), goes.is_some(), "{now}: {said:?}");
            let after = register.get_map("me").unwrap().unwrap();
            assert_eq!(after.get("started_by") == Some(&json!("spawn")), goes.is_some(), "{after:?}");
            assert!(goes.is_none_or(|pid| after["session_pid"] == pid && after["session"] == json!("s-1")), "{after:?}");
        }
    }

    /// A start that comes while a stop still ends the process is told of the stop, never that the agent runs.
    #[test]
    fn a_start_during_a_stop_is_told_that_the_seat_is_being_stopped() {
        let env = Env::claude("start-in-stop", &quiet_session());
        let held = env.duty.hold_start("me", &format!("{}admin", super::start::STOPS)).unwrap();
        for verb in ["spawn", "stop"] {
            let (rc, text) = env.seat(&[verb, "me"]);
            assert!(rc == 1 && text.contains("me is being stopped, asked by admin at ") && !text.contains("still running"), "{verb}: {text}");
        }
        drop(held);
        let held = env.duty.hold_start("me", "admin").unwrap();
        let (_, text) = env.seat(&["spawn", "me"]);
        assert!(text.contains("a start or relaunch of me that admin at ") && text.contains("asked is still running"), "{text}");
        drop(held);
    }

    #[test]
    fn queued_relaunch_with_empty_pids_is_removed_instead_of_spinning() {
        let env = Env::claude("empty-pids", &quiet_session());
        assert_eq!(env.relaunch(&[]).0, 0);
        let qpath = env.root.join("_global/fleetd-front/seats/me.relaunch.queued");
        let mut doc: Value = serde_json::from_slice(&fs::read(&qpath).unwrap()).unwrap();
        doc["pids"] = json!([]);
        fs::write(&qpath, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(env.queued());

        let said = env.tick();
        assert!(!env.queued(), "an empty-pids queue file must be removed on tick: {said:?}");
        assert!(said.iter().any(|s| s.contains("named no process") && s.contains("removed")), "{said:?}");
        assert!(!env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
        assert!(env.tick().is_empty(), "subsequent ticks stay quiet once removed");
    }


    const OTHER: &str = "0b0b0b0b-2222-4333-8444-555566667777";

    /// Another live process of this box, which is not the seat's.
    fn stranger(env: &Env, pid: i32) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), fs::read_to_string(env.host.old_proc.join("stat")).unwrap().replace(&OLD_PID.to_string(), &pid.to_string())).unwrap();
    }

    /// TOOTH: `--expect-pid` names the one process the ask is about (the memory bound and the stale-binary pass send it).
    #[test]
    fn expect_pid_that_is_not_the_seats_live_process_stops_nothing() {
        for (kind, words) in [("claude", &["--now", "why"][..]), ("claude", &["--no-drain"]), ("claude", &[]), ("claude", &["--force"]),
                              ("vendor", &["--now", "why"]), ("vendor", &["--no-drain"]), ("vendor", &[])] {
            for (pid, want) in [("4242", "me runs as pid 888 now, not the process 4242 that was asked about"), ("777", "process 777 is not running")] {
                let env = if kind == "claude" { Env::claude("expect-other", &quiet_session()) } else { Env::new("expect-other", "", true, true, json!({})) };
                stranger(&env, 4242);
                let (rc, text) = env.relaunch(&[words, &["--expect-pid", pid]].concat());
                assert_eq!(rc, 1, "{kind} {words:?} {pid}: {text}");
                assert!(text.contains(want), "{kind} {words:?} {pid}: {text}");
                assert!(env.events().is_empty() && !env.queued() && env.old_alive(), "{kind} {words:?} {pid}: {:?}", env.events());
            }
        }
    }

    #[test]
    fn a_now_relaunch_holds_expect_pid_where_prior_dropped_it() {
        let mut outcome = Map::new();
        for (case, value) in [("another_pid", "2147480000"), ("not_a_pid", "abc")] {
            let env = Env::new("expect-digest", "", true, true, json!({}));
            let (rc, _) = env.relaunch(&["--now", "probe", "--expect-pid", value]);
            let typed = env.events().iter().any(|e| e.contains("\"/exit\""));
            outcome.insert(case.into(), json!({"rc": rc, "exit_typed": typed, "old_process_stopped": !env.old_alive()}));
        }
        assert_eq!(Value::Object(outcome), json!({"another_pid": {"rc": 1, "exit_typed": false, "old_process_stopped": false},
                                                  "not_a_pid": {"rc": 2, "exit_typed": false, "old_process_stopped": false}}));
    }

    /// TOOTH: a value that is no process id is refused as usage, on a plan too, before the seat is read.
    #[test]
    fn expect_pid_wants_a_process_id() {
        let env = Env::claude("expect-word", &quiet_session());
        for bad in ["abc", "", "0", "-5", "1.5", "99999999999999"] {
            for words in [&["--now"][..], &["--dry-run"], &[]] {
                let (rc, text) = env.relaunch(&[words, &["--expect-pid", bad]].concat());
                assert_eq!(rc, 2, "{words:?} {bad:?}: {text}");
                assert!(text.contains("--expect-pid wants a process id, not "), "{words:?} {bad:?}: {text}");
            }
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    /// The process that was asked about is replaced, at once and through the queue: the queued exit ends it, and the fire
    /// that finds it gone starts the seat instead of refusing the process its own exit ended.
    #[test]
    fn expect_pid_that_is_the_seats_live_process_is_replaced() {
        let env = Env::new("expect-now", "", true, true, json!({}));
        let (rc, text) = env.relaunch(&["--now", "why", "--expect-pid", "888"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());

        let env = Env::claude("expect-queue", &quiet_session());
        let (rc, text) = env.relaunch(&["--expect-pid", "888", "--why", "stale binary"]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.queued(), "{text}");
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
        assert!(env.events().iter().any(|e| e.starts_with("start")) && !env.queued(), "{:?}", env.events());
    }

    /// A relaunch lost with its resident after its stop is finished on replay: its `--expect-pid` was held before the stop,
    /// and that process is the one the lost relaunch ended.
    #[test]
    fn a_lost_relaunch_with_expect_pid_is_finished_once_its_process_is_gone() {
        let env = Env::claude("expect-lost", &quiet_session());
        let doc = json!({"seat": "me", "args": ["me", "--now", "why", "--expect-pid", "888"], "by": "lead", "at": "2026-12-15T12:00:00Z", "how": "now",
                         "resident": {"pid": 2_147_480_000_i64, "born": 1}});
        fs::write(env.root.join("_global/fleetd-front/seats/me.aabbcc.relaunch.pending"), serde_json::to_vec(&doc).unwrap()).unwrap();
        env.exit();
        let said = env.duty.lost_relaunches_as_kernel();
        assert!(said.iter().any(|s| s.contains("relaunched again (rc 0)")), "{said:?}");
        assert!(env.events().iter().any(|e| e.starts_with("start")), "{:?}", env.events());
    }

    #[test]
    fn a_vendor_seat_whose_start_would_drop_its_session_is_refused() {
        let env = Env::new("no-resume", "", true, true, json!({}));
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc.as_object_mut().unwrap().remove("cli");
        doc["agent_cmd"] = json!("some-agent --tui");
        fs::write(&path, doc.to_string()).unwrap();
        for words in [&["--no-drain"][..], &[], &["--dry-run"]] {
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains(&format!("me holds session {SID} and its start would not resume it")) && text.contains("nothing was queued"), "{words:?}: {text}");
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    #[test]
    fn a_session_with_no_transcript_is_refused_before_anything_is_stopped() {
        let env = Env::claude("session-none", &quiet_session());
        for words in [&["--no-drain"][..], &["--now"], &[], &["--dry-run"]] {
            let (rc, text) = env.relaunch(&[words, &["--session", OTHER]].concat());
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains(&format!("no transcript for session {OTHER} under me's config home; nothing was queued")), "{words:?}: {text}");
            let (rc, text) = env.relaunch(&[words, &["--session", "not-an-id"]].concat());
            assert_eq!(rc, 2, "{words:?}: {text}");
            assert!(text.contains("--session wants a session id (a uuid), not "), "{words:?}: {text}");
        }
        let full = json!({"type": "assistant", "uuid": "a", "message": {"id": "m", "role": "assistant", "model": "claude-opus-4-1", "content": [{"type": "text", "text": "x"}],
                          "usage": {"input_tokens": 5, "cache_read_input_tokens": 990_000, "cache_creation_input_tokens": 0, "output_tokens": 10}}});
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), tline(full)).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("where Claude Code refuses every turn"), "{text}");
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), quiet_session()).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert_eq!(rc, 0, "{text}");
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());
    }

    /// A cold-file cleaner replaces an idle session's `<session>.jsonl` with `<session>.jsonl.zst`, and `claude --resume` then
    /// answers "No conversation found". The start puts the plain file back before it names the session on a launch line and
    /// keeps the packed one; a plan writes nothing; a packed file that does not decode refuses the start, naming it.
    #[test]
    fn a_resume_puts_a_packed_transcript_back_before_it_starts() {
        let session = fleetd_infra::transcript::packed_test_session();
        for (tag, bytes, starts) in [("whole", session, true), ("cut", &session[..session.len() / 2], false)] {
            let env = Env::claude(&format!("packed-{tag}"), "");
            env.exit();
            let plain = env.root.join("cfg/projects/p").join(format!("{SID}.jsonl"));
            let packed = plain.with_extension("jsonl.zst");
            fs::remove_file(&plain).unwrap();
            fs::write(&packed, bytes).unwrap();
            let agent = plain.with_extension("").join("subagents/agent-a1.jsonl");
            fs::create_dir_all(agent.parent().unwrap()).unwrap();
            fs::write(agent.with_extension("jsonl.zst"), session).unwrap();
            let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
            assert_eq!(agent.exists(), starts, "{tag}: its sub-agents come back with it");
            let started = env.events().iter().filter(|e| e.starts_with("start")).count();
            assert_eq!((rc == 0, started), (starts, usize::from(starts)), "{tag}: {text}");
            assert_eq!(fs::read(&packed).unwrap(), bytes, "{tag}: the packed copy stays until the resume is seen");
            if starts {
                let back = fs::read_to_string(&plain).unwrap();
                assert!(back.len() == 251_194 && back.ends_with("}\n") && back.contains("keep the blue door shut"), "{tag}: {} bytes", back.len());
                assert_eq!(fs::metadata(&plain).unwrap().modified().unwrap(), fs::metadata(&packed).unwrap().modified().unwrap(), "the session's age is kept");
            } else {
                assert!(!plain.exists() && text.contains(&packed.to_string_lossy().into_owned()) && text.contains("No session was started"), "{tag}: {text}");
            }
            assert_eq!(fs::read_dir(plain.parent().unwrap()).unwrap().count(), 2 + usize::from(starts), "{tag}: no scratch file is left");
        }
    }

    /// A relaunch onto a packed session judges it as the plain file it was, and its plan writes nothing.
    #[test]
    fn a_relaunch_plan_reads_a_packed_session_and_writes_nothing() {
        let session = fleetd_infra::transcript::packed_test_session();
        let env = Env::claude("packed-relaunch", &quiet_session());
        let folder = env.root.join("cfg/projects/p");
        fs::write(folder.join(format!("{OTHER}.jsonl.zst")), session).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert_eq!(rc, 0, "{text}");
        assert!(!folder.join(format!("{OTHER}.jsonl")).exists(), "a plan writes nothing");
        fs::write(folder.join(format!("{OTHER}.jsonl.zst")), &session[..4096]).unwrap();
        let (rc, text) = env.relaunch(&["--dry-run", "--session", OTHER]);
        assert!(rc == 1 && text.contains("did not read"), "{text}");
    }

    #[test]
    fn a_claude_seat_with_no_recorded_session_resumes_its_live_one_or_is_refused() {
        let unnamed = |tag: &str| {
            let env = Env::claude(tag, &quiet_session());
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc.as_object_mut().unwrap().remove("session");
            fs::write(&path, doc.to_string()).unwrap();
            env
        };
        let env = unnamed("session-unnamed");
        for words in [&["--no-drain"][..], &["--now"], &["--dry-run"], &[]] {
            let (rc, text) = env.relaunch(words);
            assert_eq!(rc, 1, "{words:?}: {text}");
            assert!(text.contains("me has no session on its record and no live process naming one") && text.contains("would start a fresh session"), "{words:?}: {text}");
        }
        assert!(env.events().is_empty() && !env.queued(), "{:?}", env.events());

        let env = unnamed("session-live");
        {
            let mut census = env.census.lock().unwrap();
            let row = &mut census.rows[0];
            (row.cli, row.kind, row.session, row.session_via) = ("claude", Kind::Anthropic, Some(SID.into()), Some("harness"));
        }
        let (rc, text) = env.relaunch(&["--dry-run"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains(&format!("--resume {SID}")), "{text}");
        let (rc, text) = env.relaunch(&["--force"]);
        assert_eq!(rc, 0, "{text}");
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
        let line = env.host.seen.lock().unwrap().starts.last().map(|s| format!("{s:?}")).unwrap_or_default();
        assert!(line.contains(SID), "the fire resumes the session its process held: {line}");
    }

    /// TOOTH: a /clear or a fold's /resume moves a claude process onto another session in place. Its hook files the new
    /// one at once (the census's `session`), and the record took it only at the next live-set pass
    /// (`wake::rebind::refresh_process`), so a relaunch asked between them resumed the conversation the seat had left.
    /// The plan names the session the process is in, the relaunch writes it (the one left becomes `session_prev`) and
    /// the queued fire resumes it; a fold's transcript stamps the launch id in `session_id`, which nothing reads as the
    /// session. A compaction keeps its session and moves nothing.
    #[test]
    fn a_relaunch_after_an_in_place_session_switch_resumes_the_session_its_process_is_in() {
        const LEFT: &str = "0a1b2c3d-1111-4222-8333-444455556666";
        for (tag, recorded) in [("clear", LEFT), ("fold-resume", LEFT), ("compact", SID)] {
            let env = Env::claude(&format!("switch-{tag}"), &quiet_session());
            if tag == "fold-resume" {
                let stamped: String = quiet_session().lines().map(|l| {
                    let mut d: Value = serde_json::from_str(l).unwrap();
                    (d["sessionId"], d["session_id"]) = (json!(SID), json!(LEFT));
                    d.to_string() + "\n"
                }).collect();
                env.transcript(&stamped);
            }
            let path = env.root.join("_global/fleetd-front/seats/me.json");
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc["session"] = json!(recorded);
            fs::write(&path, doc.to_string()).unwrap();
            {
                let mut census = env.census.lock().unwrap();
                let row = &mut census.rows[0];
                (row.cli, row.kind, row.session, row.session_via) = ("claude", Kind::Anthropic, Some(SID.into()), Some("harness"));
            }
            let (rc, text) = env.relaunch(&["--dry-run", "--json"]);
            assert_eq!(rc, 0, "{tag}: {text}");
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["session"], json!(SID), "{tag}: the plan resumes the session its process is in: {text}");
            assert_eq!(recorded_session(&env, "me").as_deref(), Some(recorded), "{tag}: a plan writes nothing");
            let (rc, text) = env.relaunch(&["--force"]);
            assert_eq!(rc, 0, "{tag}: {text}");
            let rec = env.duty.register().get_map("me").unwrap().unwrap();
            assert_eq!(rec.get("session"), Some(&json!(SID)), "{tag}: {rec:?}");
            assert_eq!(rec.get("session_prev"), (recorded != SID).then_some(&json!(LEFT)), "{tag}: {rec:?}");
            env.exit();
            let said = env.tick();
            assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{tag}: {said:?}");
            let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
            assert!(line.contains(&format!("--resume {SID}")) && !line.contains(LEFT), "{tag}: the fire resumes the session its process is in: {line}");
        }
    }

    #[test]
    fn a_json_plan_is_json() {
        let env = Env::claude("plan-json", &quiet_session());
        let (rc, text) = env.relaunch(&["--dry-run", "--json", "--now", "stale tree"]);
        assert_eq!(rc, 0, "{text}");
        let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let keys: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
        for key in ["seat", "session", "moved_from", "how", "cwd", "env", "seat_env", "first_turn", "drain", "now", "why", "harness", "fab_jobs"] {
            assert!(keys.contains(&key), "{key}: {text}");
        }
        assert_eq!((&doc["seat"], &doc["session"], &doc["now"], &doc["drain"], &doc["why"]), (&json!("me"), &json!(SID), &json!(true), &json!(false), &json!("stale tree")), "{text}");
        assert!(doc["env"].as_array().is_some_and(|names| !names.is_empty() && names.iter().all(|n| n.as_str().is_some_and(crate::recipe::valid_env_name))), "{text}");
        assert!(env.events().is_empty(), "{:?}", env.events());
    }
    // ---- fleet chooses the session id of a family that cannot report one (opencode2) ----

    /// The session id shape opencode2 takes: `ses` then hex, 24 or more characters after the prefix.
    fn is_opencode_session(id: &str) -> bool {
        id.strip_prefix("ses_").is_some_and(|hex| hex.len() >= 24 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    }

    /// The opencode seat `seat` on this estate: the vendor CLI row with its own launch line, and a recorded session
    /// when `session` names one. Its seat-scoped store lives under `<global>/seats`, which a start's config render wants, and
    /// it holds its own key file: without one a hookless seat's spawn is refused.
    fn opencode_seat(env: &Env, seat: &str, session: Option<&str>) -> Value {
        let global = env.root.join("_global");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(global.join("keys")).unwrap();
        fs::write(global.join("keys").join(format!("{seat}.json")), "{\"public_key_hex\":\"0011223344556677\"}\n").unwrap();
        let work = env.root.join("repo");
        let mut rec = json!({"v": 2, "seat": seat, "harness": "vendor-cli", "cli": "opencode", "family": "opencode",
            "pane_host": "double", "handle": "pane-1", "worktree": work.to_string_lossy(),
            "agent_cmd": format!("cd {} && exec opencode --standalone --auto", work.display()),
            "model": "m1-free"});
        if let Some(s) = session { rec["session"] = json!(s); }
        fs::write(global.join("fleetd-front/seats").join(format!("{seat}.json")), rec.to_string()).unwrap();
        rec
    }

    fn recorded_session(env: &Env, seat: &str) -> Option<String> {
        env.duty.register().get_map(seat).unwrap().unwrap().get("session").and_then(Value::as_str).map(str::to_owned)
    }

    /// The line of each start the double was handed, in order.
    fn start_lines(env: &Env) -> Vec<String> {
        env.host.seen.lock().unwrap().starts.iter().map(|s| s.line.clone()).collect()
    }

    /// A FRESH start of a shaped family mints one id and names it BOTH on the line the pane runs and in the record's
    /// one start write: before this, an opencode seat's record named no session, so it could never come back by itself.
    #[test]
    fn opencode_a_fresh_start_mints_the_id_its_line_and_record_share() {
        let env = Env::new("oc-mint", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the record names the minted session");
        assert!(is_opencode_session(&id), "the row's shape with random hex: {id}");
        let line = start_lines(&env).remove(0);
        assert!(line.contains(&format!("--session {id}")), "the line resumes the id the record names ({id}): {line}");
    }

    /// The start enters its own seat, with no look at all, and leaves every other member as it stood.
    #[test]
    fn a_start_enters_its_seat_into_the_live_set_itself() {
        let env = Env::new("oc-live-by-start", "", false, true, json!({}));
        opencode_seat(&env, "oc", None);
        let sets = env.root.join("_global/.state/resume-live-set");
        fs::create_dir_all(&sets).unwrap();
        let path = sets.join(format!("{}.json", crate::waketick::host_boot_id().unwrap()));
        let other = json!({"session": "s-1", "via": "live", "last_live": crate::wake::rest::epoch_ts(crate::record::now_epoch() - 60.0)});
        fs::write(&path, json!({"v": 1, "seats": {"other": other}}).to_string()).unwrap();
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let set: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(set["seats"]["oc"]["via"], "live", "{set}");
        assert_eq!(set["seats"]["other"], other, "{set}");
    }

    /// A machine or box that stops soon after a start still brings the seat back: the next boot reads the live set, so a
    /// start has it written at the waker's next look, not one `seats.live_set_every_s` later.
    #[test]
    fn a_started_seat_stands_in_the_live_set_at_the_wakers_next_look() {
        let mut env = Env::new("oc-live-at-start", "", false, true, json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 3600}));
        opencode_seat(&env, "oc", None);
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            let mut census = Census::default();
            if !seen.lock().unwrap().starts.is_empty() {
                census.rows.push(Row {
                    pid: 901, ppid: LEADER, starttime: 77, comm: "opencode".into(), kind: Kind::Anthropic, cli: "opencode",
                    seat: Some("oc".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                    cwd: None, pane: Some("pane-1".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
                });
                census.by_seat.insert("oc".into(), vec![901]);
            }
            census
        }));
        let global = env.root.join("_global");
        let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &global.join("fleetd-front"), None)));
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
        crate::testwait::until("the waker's first look", || bones.job(crate::waketick::TICK).is_some_and(|j| j.runs >= 1));
        let req = json!({"op": WORDS_OP, "words": ["seat", "spawn", "oc", "--no-first-turn"]});
        let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        let ans = duty.call(&call).unwrap();
        assert_eq!(ans["rc"], 0, "{ans}");
        let path = global.join(".state").join("resume-live-set").join(format!("{}.json", crate::waketick::host_boot_id().unwrap()));
        crate::testwait::until("the started seat in this boot's live set", || {
            let _ = bones.ask(crate::waketick::TICK);
            fs::read_to_string(&path).is_ok_and(|t| t.contains("\"oc\""))
        });
        bones.stop();
    }

    #[test]
    fn a_start_puts_the_seat_on_its_team_and_then_says_nothing() {
        let env = Env::new("oc-team", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        let mut rec = opencode_seat(&env, "oc", None);
        rec["project"] = json!("acme");
        fs::write(env.root.join("_global/fleetd-front/seats/oc.json"), rec.to_string()).unwrap();
        let repo = env.root.join("repo");
        fs::write(env.root.join("_global/registry.json"), json!({"projects": {"acme": {"path": repo}}}).to_string()).unwrap();
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("team: oc is now on the team of acme as builder (opencode), version 1"), "{text}");
        let (rc, text) = env.seat(&["resume", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        assert!(!text.contains(" team"), "{text}");
        // Taken off by hand, it stays off: only an agent nobody has started yet is put on by an opening.
        let authored = env.root.join("_global/registry-authored.json");
        let none = json!({"projects": {"acme": {"path": repo, "team": {"v": 2, "members": []}}}}).to_string();
        fs::write(&authored, &none).unwrap();
        let (rc, text) = env.seat(&["resume", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("oc is not on the team of acme"), "{text}");
        assert_eq!(fs::read_to_string(&authored).unwrap(), none);
    }

    /// The SECOND start of that seat resumes the id the first recorded, on its own line and with no other id.
    #[test]
    fn opencode_a_second_start_resumes_the_id_the_first_recorded() {
        let env = Env::new("oc-resume", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the first start recorded its minted session");
        let (rc, text) = env.seat(&["resume", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let lines = start_lines(&env);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains(&format!("--session {id}")), "the second start resumes {id}: {}", lines[1]);
        assert_eq!(recorded_session(&env, "oc").as_deref(), Some(id.as_str()), "the record keeps the one id");
    }

    /// TOOTH: an opencode seat's first turn on its line can stand unsent in its input box, and then every wake is held
    /// back. Both leave it off the line and type it, and a second start takes the line of the first over.
    #[test]
    fn opencode_a_seats_first_turn_is_typed_and_never_left_in_its_box() {
        let typed = "first turn: typed into pane pane-new once it reads between turns";
        let env = Env::new("oc-turn", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the first start recorded its minted session");
        let (rc, text) = env.seat(&["resume", "oc"]);
        assert_eq!((rc, text.matches(typed).count()), (0, 1), "{text}");
        let fresh = Env::new("oc-turn-fresh", "", false, true, json!({}));
        *fresh.census.lock().unwrap() = Census::default();
        opencode_seat(&fresh, "oc", None);
        let (rc, text) = fresh.seat(&["spawn", "oc", "--first-turn", "say hello"]);
        assert_eq!((rc, text.matches(typed).count()), (0, 1), "{text}");
        // The toy host reuses pane-new. Resume publishes a new launch, not a second
        // observer of the spawn. Only another observer of that resume is a duplicate.
        let (rc, text) = fresh.seat(&["resume", "oc"]);
        assert_eq!((rc, text.matches(typed).count()), (0, 1), "the start after a killed one types its own: {text}");
        let duplicate = super::arm_typed_turn(&fresh.duty, "oc", "pane-new", "duplicate");
        assert!(duplicate.contains("a line for this pane is already queued") && !duplicate.contains(typed), "{duplicate}");
        // A wake that comes in before it waits: it is held, and asked again by the next pass.
        let wake = super::seat_type_as(&fresh.duty, "oc", "beacons", "read room box");
        assert!(matches!(&wake, super::TypeAs::Held(why) if why.contains("first turn")), "{wake:?}");
        let lines = [start_lines(&env), start_lines(&fresh)].concat();
        assert!(lines.len() == 4 && lines[1].contains(&format!("--session {id}")), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains("--prompt") && !l.contains("say hello")), "{lines:?}");
    }

    /// A start slower than the 10 s a still window takes to read between turns: its first turn went into a window with no box and was lost.
    #[test]
    fn opencode_a_first_turn_waits_for_the_box_of_a_slow_start() {
        // danger: never-works-again: the agent is told nothing, and its log says it was
        let mut env = Env::new("oc-slow", "", false, true, json!({}));
        env.duty.timings.pane_busy_s = Some(0.05);
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        process(&env, 999, 1, 999, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        *env.census.lock().unwrap() = {
            let mut census = Census::default();
            census.rows.push(Row {
                pid: 999, ppid: 1, starttime: 50, comm: "opencode".into(), kind: Kind::Vendor, cli: "vendor",
                seat: Some("oc".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("oc".into(), vec![999]);
            census
        };
        {
            let mut seen = env.host.seen.lock().unwrap();
            (seen.screen_only, seen.screen) = (true, "\n\n".to_owned());
        }
        // The double's window is no turn reader's, so its hook record says what a still window does: between turns.
        let hooks = env.root.join("_global/.state/reflex-state").join(recorded_session(&env, "oc").unwrap());
        fs::create_dir_all(&hooks).unwrap();
        let now = crate::record::now_epoch();
        fs::write(hooks.join("counters.json"), json!({"call-at": now - 50.0, "turn-opened-at": now - 60.0, "turn-ended-at": now - 20.0}).to_string()).unwrap();
        let said = super::arm_typed_turn(&env.duty, "oc", "pane-new", "hello agent");
        assert!(said.contains("first turn: typed into pane pane-new once"), "{said}");
        let hello = |s: &Seen| s.events.iter().filter(|e| e.contains("hello agent")).count();
        assert!(!env.wait_seen(Duration::from_secs(2), |s| hello(s) > 0), "typed into a window with no box: {:?}", env.events());
        env.host.seen.lock().unwrap().screen = crate::cliprompt::tests::OPENCODE_251_IDLE.to_owned();
        assert!(env.wait_seen(crate::testwait::HANG, |s| hello(s) == 1), "it goes in once the box is there: {:?}", env.events());
    }

    /// A generic `harness: "vendor-cli"` seat with an unlisted `cli` has no known box grammar,
    /// so `arm_typed_turn` must not lock its first turn behind `Gated::unread_box` (`known == false`).
    #[test]
    fn generic_vendor_cli_first_turn_is_not_blocked_by_unread_box() {
        let mut env = Env::new("vendor-unlisted", "", false, true, json!({}));
        env.duty.timings.pane_busy_s = Some(0.05);
        let global = env.root.join("_global");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(global.join("keys")).unwrap();
        fs::write(global.join("keys/vc.json"), "{\"public_key_hex\":\"0011223344556677\"}\n").unwrap();
        let work = env.root.join("repo");
        let rec = json!({
            "v": 2, "seat": "vc", "harness": "vendor-cli", "cli": "unlisted-custom-cli",
            "pane_host": "double", "handle": "pane-vc", "worktree": work.to_string_lossy(),
            "agent_cmd": format!("cd {} && exec unlisted-custom-cli", work.display()),
            "session": "vc-session-1", "started_at": crate::record::now_epoch() - 120.0
        });
        fs::write(global.join("fleetd-front/seats/vc.json"), rec.to_string()).unwrap();
        process(&env, 998, 1, 998, &["/opt/bin/unlisted-custom-cli"], "/dev/pts/8");
        *env.census.lock().unwrap() = {
            let mut census = Census::default();
            census.rows.push(Row {
                pid: 998, ppid: 1, starttime: 50, comm: "unlisted-custom-cli".into(), kind: Kind::Vendor, cli: "vendor",
                seat: Some("vc".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: Some("pane-vc".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("vc".into(), vec![998]);
            census
        };
        {
            let mut seen = env.host.seen.lock().unwrap();
            (seen.screen_only, seen.screen) = (true, "\n\n".to_owned());
        }
        let hooks = env.root.join("_global/.state/reflex-state/vc-session-1");
        fs::create_dir_all(&hooks).unwrap();
        let now = crate::record::now_epoch();
        fs::write(hooks.join("counters.json"), json!({"call-at": now - 50.0, "turn-opened-at": now - 60.0, "turn-ended-at": now - 20.0}).to_string()).unwrap();
        let said = super::arm_typed_turn(&env.duty, "vc", "pane-vc", "hello generic vendor");
        assert!(said.contains("first turn typed into pane pane-vc") || said.contains("first turn: typed into pane pane-vc once"), "{said}");
        let hello = |s: &Seen| s.events.iter().filter(|e| e.contains("hello generic vendor")).count();
        assert!(env.wait_seen(Duration::from_secs(2), |s| hello(s) == 1), "generic vendor-cli should not block on unread_box: {:?}", env.events());
    }

    /// The mint is row data: only the opencode row names a shape. A family that names none (devin here) gets
    /// no session words.
    #[test]
    fn opencode_only_the_shaped_family_mints_and_another_family_gets_no_session_words() {
        // Seats started with no key, the operator's choice, so the pinned line names no key file.
        let env = Env::new("oc-shape", "", false, true, json!({"seats.key_dir": ""}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let line = start_lines(&env).remove(0);
        let id = line.split("--session ").nth(1).and_then(|w| w.split_whitespace().next()).unwrap_or_default();
        assert!(is_opencode_session(id), "the shaped family's fresh line carries a minted id: {line}");
        let (rc, text) = env.seat(&["spawn", "me", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let line = start_lines(&env).remove(1);
        assert!(line.contains("-u ANTHROPIC_API_KEY") && line.contains("-u ANTHROPIC_AUTH_TOKEN"), "a login of the shell went with the pane: {line}");
        assert!(!line.contains("--session") && !line.contains("ses_"), "a family with no shape gets no session words: {line}");
    }

    /// The boot pass brings a dead opencode seat back: its record names the id its fresh start minted, so the member
    /// reads Crashed and resumes on that id like every other family.
    #[test]
    fn opencode_the_boot_pass_resumes_a_dead_seat() {
        let mut env = Env::new("oc-boot", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["spawn", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("the fresh start recorded the id");
        // The seat the boot pass starts: one opencode process in the new pane, seen only once a start was handed over.
        let proc_dir = env.root.join("proc").join("999");
        fs::create_dir_all(&proc_dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(proc_dir.join("stat"), format!("999 (opencode) {}", stat.join(" "))).unwrap();
        let row = Row {
            pid: 999, ppid: LEADER, starttime: 77, comm: "opencode".into(), kind: Kind::Vendor, cli: "vendor",
            seat: Some("oc".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        };
        let seen = env.host.seen.clone();
        env.duty.census_fn = Some(Arc::new(move |_| {
            if seen.lock().unwrap().starts.len() < 2 { return Census::default(); }
            let mut census = Census::default();
            census.rows.push(row.clone());
            census.by_seat.insert("oc".into(), vec![row.pid]);
            census
        }));
        // The pre-boot live set names it, so its absence is expected and reads Crashed, not Asleep.
        let live_dir = env.root.join("_global/.state/resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join("before-the-cut.json"), json!({"seats": {"oc": {}}}).to_string()).unwrap();
        let cfgp = crate::wake::boot::PassConfig { btime: Some(1.0e9), now: 1.0e9, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let members = vec!["oc".to_owned()];
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        let step = crate::waketick::boot_acts(&env.duty, "boot-after-the-cut", None, &cfgp, &members, &mut hooks).unwrap_or_else(|why| panic!("{why}"));
        let row = step.rows.iter().find(|r| r.seat == "oc").unwrap_or_else(|| panic!("no row for oc: {:?}", step.rows));
        assert_eq!(row.action, crate::wake::boot::Action::Resumed, "{:?}", step.rows);
        let lines = start_lines(&env);
        assert!(lines.len() >= 2 && lines.last().unwrap().contains(&format!("--session {id}")), "the boot resume carries {id}: {lines:?}");
    }

    /// An opencode seat `oc` on its recorded session, whose process table is the real walk over this estate's /proc.
    fn opencode_on_a_real_walk(tag: &str) -> Env {
        let mut env = Env::new(tag, "", false, true, json!({}));
        env.duty.timings.start_confirm_s = Some(0.2);
        opencode_seat(&env, "oc", Some("ses_0123456789abcdef01234567"));
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        env.duty.census_fn = None;
        env
    }

    /// `pid`'s environ as a start of seat `name` in this fleet home leaves it.
    fn named(env: &Env, pid: i32, name: &str) {
        fs::write(env.duty.proc_root().join(pid.to_string()).join("environ"), format!("FLEET_HOME={}\0FLEET_CHAT_NAME={name}\0", env.root.display())).unwrap();
    }

    /// One process as /proc shows it, in the session `LEADER` leads, on a terminal with `front` in front.
    fn process(env: &Env, pid: i32, ppid: i32, front: i32, words: &[&str], stdin: &str) {
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        let comm = words[0].rsplit('/').next().unwrap();
        fs::write(dir.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {LEADER} 34839 {front} {}50 0 0", "0 ".repeat(13))).unwrap();
        fs::write(dir.join("cmdline"), words.join("\0") + "\0").unwrap();
        named(env, pid, "oc");
        for (name, target) in [("cwd", "/"), ("exe", words[0]), ("fd/0", stdin)] { std::os::unix::fs::symlink(target, dir.join(name)).unwrap(); }
    }

    /// RED ON MAIN: the record's cli says opencode, and the program it starts runs as `opencode2` with a headless
    /// `opencode serve` under it. A relaunch read the seat gone and started a second one beside it.
    #[test]
    fn a_relaunch_ends_a_live_cli_that_runs_under_its_familys_other_name() {
        let env = opencode_on_a_real_walk("oc-second-name");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode2", "--standalone"], "/dev/pts/9");
        process(&env, 890, OLD_PID, OLD_PID, &["/opt/opencode", "serve", "--stdio"], "pipe:[1]");
        let census = env.duty.walk_census();
        assert_eq!(census.by_seat.get("oc"), Some(&vec![OLD_PID]), "the walk names the seat's one main: {:?}", census.rows);
        let record = env.duty.register().get_map("oc").unwrap().unwrap();
        assert_eq!(crate::wake::relaunch::process_gone("oc", &record, &census, env.duty.proc_root()), crate::wake::relaunch::ProcessGone::Live);
        let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
        assert_eq!((rc, env.events()), (0, vec!["stop pane-1".to_owned(), "start old_alive=false".to_owned()]), "{text}");
    }

    /// The lineage of a rename: `old` a former name of `seat` (crate::rename writes it at `<global>/.state/actors.json`).
    fn renamed_from(env: &Env, seat: &str, old: &str) {
        let doc = json!({"by_name": {seat: "a1", old: "a1"}, "actors": {"a1": {"actor_id": "a1", "canonical_name": seat, "aliases": [old]}}});
        fs::write(crate::record::lineage_path(&env.root.join("_global")), doc.to_string()).unwrap();
    }

    /// RED ON THE PARENT: `--migrate-keyed` did not exist, so seats renamed before the keyed-state step kept stale
    /// entries in the files keyed by seat name. Two past renames (one seat renamed twice), three files, one conflict.
    #[test]
    fn migrate_keyed_moves_every_past_rename_once_and_reports_what_it_drops() {
        let env = opencode_on_a_real_walk("migrate-keyed");
        let global = env.root.join("_global");
        let doc = json!({"by_name": {"cur-a": "a1", "mid-a": "a1", "first-a": "a1", "cur-b": "a2", "old-b": "a2", "cur-c": "a3", "old-c": "a3"},
            "actors": {"a1": {"actor_id": "a1", "canonical_name": "cur-a", "aliases": ["mid-a", "first-a"]},
                       "a2": {"actor_id": "a2", "canonical_name": "cur-b", "aliases": ["old-b"]},
                       "a3": {"actor_id": "a3", "canonical_name": "cur-c", "aliases": ["old-c"]}}});
        fs::write(crate::record::lineage_path(&global), doc.to_string()).unwrap();
        let st = global.join(".state");
        fs::create_dir_all(st.join("powercompact")).unwrap();
        let rel = "powercompact/optin-seats.json";
        let before = json!({"first-a": {"n": 1}, "mid-a": 7, "old-b": true, "old-c": true, "cur-c": false, "keep": 3});
        fs::write(st.join(rel), before.to_string()).unwrap();
        let read = || -> Value { serde_json::from_slice(&fs::read(st.join(rel)).unwrap()).unwrap() };
        let backups = || fs::read_dir(st.join("powercompact")).unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".pre-migrate-keyed")).count();

        let (rc, dry) = env.words(&["seat", "rename", "--migrate-keyed"]);
        assert_eq!(rc, 0, "{dry}");
        assert!(dry.contains("first-a -> cur-a") && dry.contains("old-b -> cur-b"), "{dry}");
        assert!(dry.contains("mid-a (cur-a already has one)") && dry.contains("old-c (cur-c already has one)"), "{dry}");
        assert_eq!((read(), backups()), (before.clone(), 0), "a dry run changes nothing");

        let (rc, applied) = env.words(&["seat", "rename", "--migrate-keyed", "--apply"]);
        assert_eq!(rc, 0, "{applied}");
        assert_eq!(read(), json!({"cur-a": {"n": 1}, "cur-b": true, "cur-c": false, "keep": 3}));
        assert_eq!(backups(), 1, "{applied}");
        let bak: Value = serde_json::from_slice(&fs::read(st.join("powercompact/optin-seats.json.pre-migrate-keyed")).unwrap()).unwrap();
        assert_eq!(bak, before);

        let (rc, again) = env.words(&["seat", "rename", "--migrate-keyed", "--apply"]);
        assert_eq!((rc, backups()), (0, 1), "{again}");
        assert!(again.contains("no seat-keyed file names a former name") && !again.contains("wrote"), "{again}");
    }

    /// A chat half that knows no enrolled identity: the rename moves the record and the key alone.
    struct NoIdentity;
    impl crate::record::seams::ChatIdentityRename for NoIdentity {
        fn rename_identity(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), crate::Error> { Ok(()) }
        fn enrolled(&self, _: &str) -> Result<Option<(String, String)>, crate::Error> { Ok(None) }
        fn others(&self) -> Result<Vec<(String, String, String)>, crate::Error> { Ok(vec![]) }
        fn roster(&self) -> Result<crate::record::RosterView, crate::Error> { Ok(Default::default()) }
    }

    /// `fleet seat rename oc oc2 --apply` over the real walk, the seat resting: -> (the answer, old key, new key).
    fn rename_rested_oc(env: &mut Env) -> (String, PathBuf, PathBuf) {
        let global = env.root.join("_global");
        let text = rename_oc_to(env, "oc2", crate::rename::RenameSeams { chat: Some(Arc::new(NoIdentity)), ..Default::default() });
        (text, global.join("keys/oc.json"), global.join("keys/oc2.json"))
    }

    /// `fleet seat rename oc <new> --apply` over the real walk, the seat resting, with `seams` bound: -> the answer.
    fn rename_oc_to(env: &mut Env, new: &str, seams: crate::rename::RenameSeams) -> String {
        use std::os::unix::fs::PermissionsExt;
        let global = env.root.join("_global");
        fs::set_permissions(global.join("keys/oc.json"), fs::Permissions::from_mode(0o600)).unwrap();
        let rest = crate::lifecycle::rest_path_in(&crate::lifecycle::rest_dir(&global), "oc");
        fs::create_dir_all(rest.parent().unwrap()).unwrap();
        fs::write(&rest, json!({"v": 1, "seat": "oc", "by": "owner", "because": "pause", "at": 1.0}).to_string()).unwrap();
        env.duty.seams = seams;
        env.words(&["seat", "rename", "oc", new, "--apply"]).1
    }

    /// A chat half that knows the seat enrolled as oc in one project, and another identity labelled `.0` in another.
    struct EnrolledBeside(&'static str);
    impl crate::record::seams::ChatIdentityRename for EnrolledBeside {
        fn rename_identity(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), crate::Error> { Ok(()) }
        fn enrolled(&self, _: &str) -> Result<Option<(String, String)>, crate::Error> { Ok(Some(("oc".into(), "proj-a".into()))) }
        fn others(&self) -> Result<Vec<(String, String, String)>, crate::Error> {
            Ok(vec![
                ("0011223344556677".into(), "proj-a".into(), "oc".into()),
                ("8899aabbccddeeff".into(), "proj-b".into(), self.0.into()),
            ])
        }
        fn roster(&self) -> Result<crate::record::RosterView, crate::Error> { Ok(Default::default()) }
    }

    /// RED ON MAIN: a rename moved the seat's key, rooms and rows but not the entries the state files keyed by its name
    /// hold, so the renamed seat dropped out of power-compaction carry. The opt-in file's entry follows the seat.
    #[test]
    fn a_rename_moves_the_seats_entry_in_the_optin_file() {
        let mut env = opencode_on_a_real_walk("oc-rename-optin");
        let pc = env.root.join("_global/.state/powercompact");
        fs::create_dir_all(&pc).unwrap();
        fs::write(pc.join("optin-seats.json"), json!({"oc": {"max_carry_bytes": 4096}, "other": true}).to_string()).unwrap();
        let (text, _, _) = rename_rested_oc(&mut env);
        assert!(text.contains("fleet seat rename oc oc2: renamed"), "{text}");
        assert!(text.contains("seat-keyed files: 1"), "{text}");
        let doc: Value = serde_json::from_slice(&fs::read(pc.join("optin-seats.json")).unwrap()).unwrap();
        assert_eq!(doc, json!({"oc2": {"max_carry_bytes": 4096}, "other": true}), "{doc}");
    }

    /// REVIEW: settings readers match seat names whatever their case, so a new name another seat's record holds in
    /// another case, or another identity's label in any project, is taken; the rename refuses before any write.
    #[test]
    fn a_rename_refuses_a_name_taken_in_any_case_or_project() {
        let mut env = opencode_on_a_real_walk("oc-rename-taken");
        let seats = env.root.join("_global/fleetd-front/seats");
        fs::write(seats.join("other.json"), json!({"v": 2, "seat": "other", "family": "duck"}).to_string()).unwrap();
        let text = rename_oc_to(&mut env, "OTHER", crate::rename::RenameSeams { chat: Some(Arc::new(NoIdentity)), ..Default::default() });
        assert!(text.contains("refused") && text.contains("already names other"), "{text}");
        assert!(seats.join("oc.json").is_file() && !seats.join("OTHER.json").exists(), "{text}");
        let text = rename_oc_to(&mut env, "oc-two", crate::rename::RenameSeams { chat: Some(Arc::new(EnrolledBeside("OC-TWO"))), ..Default::default() });
        assert!(text.contains("another enrolled identity is named oc-two"), "{text}");
        assert!(seats.join("oc.json").is_file() && !seats.join("oc-two.json").exists(), "{text}");
    }

    /// REVIEW: a rename TO a registered family word is refused as one FROM it is: a setting's single-seat entry renamed
    /// to the family word would select the whole family.
    #[test]
    fn a_rename_refuses_a_family_word_for_the_new_name() {
        let mut env = opencode_on_a_real_walk("oc-rename-family");
        let moves: Arc<crate::rename::PlanMoves> = Arc::new(|_: &str, _: &str, _: &Value| Ok(Vec::new()));
        let seams = crate::rename::RenameSeams { chat: Some(Arc::new(NoIdentity)), moves: Some(moves), ..Default::default() };
        let text = rename_oc_to(&mut env, "OpenCode", seams);
        assert!(text.contains("refused") && text.contains("family"), "{text}");
        let seats = env.root.join("_global/fleetd-front/seats");
        assert!(seats.join("oc.json").is_file() && !seats.join("OpenCode.json").exists(), "{text}");
    }

    #[test]
    fn a_rename_types_its_notice_into_the_renamed_seats_pane() {
        let mut env = opencode_on_a_real_walk("oc-rename-pane-note");
        let noted = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let seen = Arc::clone(&noted);
        let note: crate::rename::PaneNote = Arc::new(move |seat: &str, text: &str| {
            seen.lock().unwrap().push((seat.to_owned(), text.to_owned()));
            Ok(())
        });
        let seams = crate::rename::RenameSeams {
            chat: Some(Arc::new(NoIdentity)),
            tell: Some(Arc::new(|_: &str, _: &str, _: &str| Ok(()))),
            note: Some(note),
            ..Default::default()
        };
        let text = rename_oc_to(&mut env, "oc2", seams);
        assert!(text.contains("fleet seat rename oc oc2: renamed"), "{text}");
        assert!(text.contains("pane: the rename notice was typed into oc2's pane"), "{text}");
        let noted = noted.lock().unwrap();
        assert_eq!(noted.len(), 1, "{noted:?}");
        assert_eq!(noted[0].0, "oc2", "the notice is typed under the NEW name: {noted:?}");
        assert!(noted[0].1.contains("oc2") && noted[0].1.contains("renamed oc -> oc2"), "{noted:?}");
    }

    #[test]
    fn a_rename_stands_when_its_pane_notice_is_held() {
        let mut env = opencode_on_a_real_walk("oc-rename-pane-held");
        let note: crate::rename::PaneNote = Arc::new(|_: &str, _: &str| Err("its input box holds text".to_owned()));
        let seams = crate::rename::RenameSeams {
            chat: Some(Arc::new(NoIdentity)),
            tell: Some(Arc::new(|_: &str, _: &str, _: &str| Ok(()))),
            note: Some(note),
            ..Default::default()
        };
        let text = rename_oc_to(&mut env, "oc2", seams);
        assert!(text.contains("fleet seat rename oc oc2: renamed"), "{text}");
        assert!(text.contains("pane: the rename notice was not typed into oc2's pane (its input box holds text); its inbox row stands"), "{text}");
    }

    /// REVIEW: the seat-key pass grants a held key what its name earns, and `seats.integrator_seat` names the seat that
    /// earns the integrator's verbs (identity.add, seats.manage, settings.set, settings.revert). A seat renamed itself
    /// onto that vacant name and its key was given them at the next pass, a grant no caller of `fleet seat grant` could
    /// make without the capability `seats.promote_by` names. Such a rename now asks that capability; one that earns
    /// nothing more does not.
    #[test]
    fn a_rename_onto_a_name_that_earns_more_asks_the_promote_capability() {
        use std::os::unix::fs::PermissionsExt;
        let env = opencode_on_a_real_walk("oc-rename-integrator");
        let global = env.root.join("_global");
        let mut settings: Value = serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap();
        settings["seats.integrator_seat"] = json!("hub-seat");
        fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        fs::set_permissions(global.join("keys/oc.json"), fs::Permissions::from_mode(0o600)).unwrap();
        let rest = crate::lifecycle::rest_path_in(&crate::lifecycle::rest_dir(&global), "oc");
        fs::create_dir_all(rest.parent().unwrap()).unwrap();
        fs::write(&rest, json!({"v": 1, "seat": "oc", "by": "owner", "because": "pause", "at": 1.0}).to_string()).unwrap();
        let mut env = env;
        env.duty.seams = crate::rename::RenameSeams { chat: Some(Arc::new(NoIdentity)), ..Default::default() };
        let seats = global.join("fleetd-front/seats");
        let seat_verbs = json!(["events.append", "meld.block", "session.open", "identity.bind", "identity.rename"]);
        let itself = json!({"name": "oc", "capabilities": seat_verbs});
        let expert = json!({"name": "steward", "capabilities": ["seats.manage", "settings.set"]});
        for caller in [&itself, &expert] {
            let (rc, text) = env.words_as(caller, &["seat", "rename", "oc", "hub-seat", "--apply"], None, Duration::from_secs(60));
            assert!(seats.join("oc.json").is_file() && !seats.join("hub-seat.json").exists(), "{caller} renamed oc onto the integrator's name: {text}");
            assert_eq!(rc, 1, "{caller}: {text}");
            assert!(text.contains("identity.add (rename onto hub-seat, a name whose key is given seats.manage, settings.set, settings.revert, identity.add that oc's is not): NOT held"), "{caller}: {text}");
        }
        let (rc, preview) = env.words_as(&itself, &["seat", "rename", "oc", "hub-seat"], None, Duration::from_secs(60));
        assert!(rc == 0 && preview.contains("authority: identity.add (rename onto hub-seat"), "the preview names the authority: {preview}");
        let integrator = json!({"name": "hub", "capabilities": ["identity.add", "seats.manage", "settings.set"]});
        // A renamed seat whose pane did not retitle answers 1 (no pane host is bound here); the record moved all the same.
        let (_, text) = env.words_as(&integrator, &["seat", "rename", "oc", "hub-seat", "--apply"], None, Duration::from_secs(60));
        assert!(text.contains("fleet seat rename oc hub-seat: renamed") && seats.join("hub-seat.json").is_file(), "a holder of identity.add may: {text}");
        let (_, text) = env.words_as(&json!({"name": "hub-seat", "capabilities": seat_verbs}), &["seat", "rename", "hub-seat", "oc", "--apply"], None, Duration::from_secs(60));
        assert!(text.contains("fleet seat rename hub-seat oc: renamed") && seats.join("oc.json").is_file(), "control: a rename onto a name earning less asks nothing: {text}");
    }

    /// RED ON MAIN: a rested seat renamed there and back kept the middle name as a hard link of its key, an alias for a
    /// name nobody held. The verb reads the seat's process through the duty's own census: with none, the old name's
    /// link goes once the new one stands.
    #[test]
    fn a_rename_of_a_rested_seat_with_no_process_leaves_no_key_under_the_old_name() {
        let mut env = opencode_on_a_real_walk("oc-rename-rested");
        let (text, old_key, new_key) = rename_rested_oc(&mut env);
        assert!(text.contains("fleet seat rename oc oc2: renamed"), "{text}");
        assert!(fs::symlink_metadata(&old_key).is_err(), "{text}");
        assert!(new_key.is_file(), "{text}");
    }

    /// The falsifier: the same rested seat with its process still running under the old name keeps the old link, which
    /// that process's FLEETD_KEY_FILE names.
    #[test]
    fn a_rename_of_a_rested_seat_whose_process_runs_keeps_the_old_key_link() {
        use std::os::unix::fs::MetadataExt;
        let mut env = opencode_on_a_real_walk("oc-rename-rested-live");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        let (text, old_key, new_key) = rename_rested_oc(&mut env);
        assert!(text.contains("fleet seat rename oc oc2: renamed"), "{text}");
        let (old, new) = (fs::metadata(&old_key).unwrap(), fs::metadata(&new_key).unwrap());
        assert_eq!((old.dev(), old.ino()), (new.dev(), new.ino()), "{text}");
    }

    /// RED ON MAIN: a seat renamed while it ran keeps the name its start froze in its environ, so the walk files its
    /// live process under the former name. `--now` read the seat by its new name alone, said "its process had already
    /// ended", and started a second CLI beside the live one. The seat's former names are its own: that process is ended
    /// first.
    #[test]
    fn a_relaunch_ends_the_live_process_a_seat_runs_under_its_former_name() {
        let env = opencode_on_a_real_walk("oc-renamed");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        named(&env, OLD_PID, "oc-before");
        renamed_from(&env, "oc", "oc-before");
        let census = env.duty.walk_census();
        assert_eq!((census.by_seat.get("oc"), census.by_seat.get("oc-before")), (Some(&vec![OLD_PID]), None), "the census files it under the seat's current name: {:?}", census.rows);
        let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
        assert_eq!((rc, env.events()), (0, vec!["stop pane-1".to_owned(), "start old_alive=false".to_owned()]), "{text}");
        let (rc, text) = env.words(&["seat", "status", "oc-before"]);
        assert!(rc == 0 && text.lines().any(|l| l.starts_with("oc ")), "the former name reads the seat it is now: {text}");
    }

    /// A relaunch intent its resident left behind, for `seat`: the resident is gone, so the replay reads it lost.
    fn lost_intent(env: &Env, seat: &str) {
        let doc = json!({"seat": seat, "args": [seat, "--no-drain", "--no-first-turn"], "by": "lead", "at": "2026-12-15T12:00:00Z", "how": "now",
                         "resident": {"pid": 2_147_480_000_i64, "born": 1}});
        fs::write(env.root.join(format!("_global/fleetd-front/seats/{seat}.aabbcc.relaunch.pending")), serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    /// RED: a seat renamed while it ran was read gone by every census reader but the three a relaunch, a stop and a
    /// start were moved to. The lost-relaunch replay asks the census whether the seat's process is gone; it read the
    /// renamed seat gone and relaunched it over its live process. The census files the process under the seat's current
    /// name, so every reader finds it.
    #[test]
    fn a_lost_relaunch_never_replays_over_a_seat_running_under_its_former_name() {
        let env = opencode_on_a_real_walk("oc-renamed-lost");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        named(&env, OLD_PID, "oc-before");
        renamed_from(&env, "oc", "oc-before");
        lost_intent(&env, "oc");
        let said = env.duty.lost_relaunches_as_kernel();
        assert!(said.iter().any(|s| s.contains("oc still runs")), "{said:?}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
    }

    /// RED: a former name whose own record does not read is not proven the seat's, so its process is not adopted; but
    /// the seat is not proven gone either. It reads UNKNOWN: nothing is stopped or started.
    #[test]
    fn a_renamed_seat_whose_former_names_record_does_not_read_is_never_read_gone() {
        let env = opencode_on_a_real_walk("oc-renamed-unread");
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        named(&env, OLD_PID, "oc-before");
        renamed_from(&env, "oc", "oc-before");
        fs::write(env.root.join("_global/fleetd-front/seats/oc-before.json"), "{not a record").unwrap();
        let census = env.duty.walk_census();
        let record = env.duty.register().get_map("oc").unwrap().unwrap();
        assert_eq!(crate::wake::relaunch::process_gone("oc", &record, &census, env.duty.proc_root()), crate::wake::relaunch::ProcessGone::Unknown, "{:?}", census.by_seat);
        // Its state says the same: a pass that goes by "stopped" would start a second CLI beside this one.
        let program = env.duty.programs_now(&["oc".to_owned()]).remove("oc").unwrap();
        assert!(program.as_ref().is_err_and(|why| why.contains("a former name of it")), "{program:?}");
        let (verdict, facts) = env.duty.verdict_with("oc", &census, env.duty.proc_root()).unwrap();
        assert!(facts.program == crate::Fact::Unknown && !crate::state::proven_stopped(verdict.state), "{verdict:?} {:?}", facts.details);
        let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
        assert!(rc != 0 && env.events().is_empty() && env.old_alive(), "{rc} {text} {:?}", env.events());
        lost_intent(&env, "oc");
        let said = env.duty.lost_relaunches_as_kernel();
        assert!(env.events().is_empty() && env.old_alive(), "{said:?} {:?}", env.events());
    }

    /// The falsifier: a former name that a seat record still holds is that seat's own, so its process is never ended for
    /// another seat's relaunch, and the census keeps it under that name for every reader.
    #[test]
    fn a_relaunch_never_ends_a_process_another_seat_runs_under_its_own_name() {
        let env = opencode_on_a_real_walk("oc-other-seat");
        opencode_seat(&env, "oc-before", None);
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode", "--standalone"], "/dev/pts/9");
        named(&env, OLD_PID, "oc-before");
        renamed_from(&env, "oc", "oc-before");
        let census = env.duty.walk_census();
        assert_eq!((census.by_seat.get("oc-before"), census.by_seat.get("oc")), (Some(&vec![OLD_PID]), None), "{:?}", census.rows);
        let _ = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
        assert!(env.events().iter().all(|e| !e.starts_with("stop")), "{:?}", env.events());
        assert!(env.old_alive(), "the other seat's process runs on");
    }

    /// Every answer names the form that works for the family, and a family with an exit text is still told `--now`.
    #[test]
    fn every_answer_names_the_relaunch_its_family_takes() {
        let mut env = opencode_on_a_real_walk("oc-advice");
        env.duty.timings.relaunch_drain_s = Some(0.0);
        process(&env, OLD_PID, 1, OLD_PID, &["/opt/bin/opencode2", "--standalone"], "/dev/pts/9");
        let works = "fleet seat relaunch oc --no-drain";
        let (rc, queued) = env.words(&["seat", "relaunch", "oc", "--no-first-turn"]);
        assert!(rc == 0 && queued.contains("queued") && queued.contains(works) && !queued.contains("--now"), "{queued}");
        let records = env.root.join("_global/fleetd-front/seats");
        let mut qdoc = crate::relaunchqueue::read(&records, "oc").expect("queued record written");
        let queued_at = qdoc[crate::relaunchqueue::QUEUED_AT].as_f64().unwrap();
        qdoc.insert(crate::relaunchqueue::QUEUED_AT.into(), json!(queued_at - 10.0));
        crate::relaunchqueue::write(&records, "oc", &qdoc).unwrap();
        let overdue = env.duty.queued_relaunches_as_kernel().join("\n");
        assert!(overdue.contains("stays queued") && overdue.contains(works) && !overdue.contains("--now"), "{overdue}");
        let (rc, refused) = env.words(&["seat", "relaunch", "oc", "--now", "why"]);
        assert!(rc == 1 && refused.contains("names no exit text") && refused.contains(works), "{refused}");
        assert!(env.events().is_empty(), "{:?}", env.events());

        let env = Env::new("dv-advice", "", true, true, json!({}));
        let (rc, queued) = env.relaunch(&[]);
        assert!(rc == 0 && queued.contains("fleet seat relaunch me --now \"WHY\"") && !queued.contains("--no-drain"), "{queued}");
    }

    /// The same CLI brought back with no seat name on it may be the seat, under either name: nothing starts beside it.
    #[test]
    fn a_relaunch_beside_a_nameless_cli_of_its_family_starts_nothing() {
        for cli in ["/opt/bin/opencode", "/opt/bin/opencode2"] {
            let env = opencode_on_a_real_walk("oc-nameless");
            process(&env, OLD_PID, 1, OLD_PID, &[cli, "--standalone"], "/dev/pts/9");
            fs::write(env.root.join("proc").join(OLD_PID.to_string()).join("environ"), "TERM=x\0").unwrap();
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events()), (1, vec![]), "{cli}: {text}");
            assert!(text.contains("a process no seat names may be this seat"), "{cli}: {text}");
        }
    }

    /// A live pane that runs a program fleet has no name for may be the seat: the relaunch says so and starts nothing, and
    /// the way out it names works.
    #[test]
    fn a_relaunch_over_an_unknown_program_in_the_seats_pane_starts_nothing() {
        for case in ["it leads the pane", "a shell started it", "only the host names it"] {
            let env = opencode_on_a_real_walk("oc-unknown-name");
            match case {
                "it leads the pane" => process(&env, LEADER, 1, LEADER, &["/opt/bin/newcli"], "/dev/pts/9"),
                "a shell started it" => {
                    process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9");
                    process(&env, OLD_PID, LEADER, OLD_PID, &["/opt/bin/newcli"], "/dev/pts/9");
                }
                _ => env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, agent: Some("newcli".into()), ..Pane::default() }),
            }
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events()), (1, vec![]), "{case}: {text}");
            assert!(text.contains("pane-1 is live on double, running newcli") && text.contains("UNKNOWN") && text.contains("fleet seat stop oc"), "{case}: {text}");
            // The pane is proven the seat's: by the mark its start left, or by its lasting key where the host names no leader.
            if case == "only the host names it" {
                env.duty.register().update_map("oc", |rec| { rec.insert("pane_key".into(), json!("tab:leaf")); true }).unwrap();
                env.host.seen.lock().unwrap().pane.as_mut().unwrap().pane_key = Some("tab:leaf".into());
            } else {
                environ(&env, LEADER, "ORCA_TERMINAL_HANDLE=pane-1\0");
            }
            stop_closes_pane_1(&env, case);
        }
    }

    /// `fleet seat stop oc` closes pane-1, which ends its leader too (`end_seat_pane` verifies that before saying stopped).
    fn stop_closes_pane_1(env: &Env, case: &str) {
        let leader = env.root.join("proc").join(LEADER.to_string());
        env.host.seen.lock().unwrap().at_end = Some(Box::new(move || { let _ = fs::remove_dir_all(&leader); }));
        let (rc, text) = env.words(&["seat", "stop", "oc"]);
        assert_eq!((rc, env.events()), (0, vec!["stop pane-1".to_owned()]), "{case}: {text}");
    }

    fn environ(env: &Env, pid: i32, words: &str) { fs::write(env.root.join("proc").join(pid.to_string()).join("environ"), words).unwrap(); }

    /// Seat `oc` with no process of its own, and a shell that leads the pane its record names (born 50).
    fn oc_beside_a_shell(tag: &str) -> Env {
        let env = opencode_on_a_real_walk(tag);
        process(&env, LEADER, 1, LEADER, &["/bin/bash"], "/dev/pts/9");
        fs::write(env.root.join("proc").join(LEADER.to_string()).join("comm"), "bash\n").unwrap();
        environ(&env, LEADER, "TERM=x\0");
        env
    }

    // danger: lost-data: a person's own program ended because its window has the name a seat's window had.
    /// RED ON MAIN: the seat's program was gone and its tmux name led by a person's shell; the stop took that shell's
    /// own birth as its proof, closed the window and would have signalled it.
    #[test]
    fn a_stop_close_or_park_never_ends_a_stranger_in_the_seats_old_pane() {
        let mut wrong = Vec::new();
        for case in ["no mark", "another pane's mark", "an argument that is the marked line", "a shell's argument after its line", "the recorded pid, born later", "another key", "another seat's program"] {
            for verb in ["stop", "close", "park"] {
                let env = oc_beside_a_shell("oc-stranger");
                let record = |key: &str, value: Value| env.duty.register().update_map("oc", |rec| { rec.insert(key.into(), value.clone()); true }).unwrap();
                match case {
                    "another pane's mark" => environ(&env, LEADER, "ORCA_TERMINAL_HANDLE=pane-10\0"),
                    "an argument that is the marked line" => fs::write(env.root.join("proc").join(LEADER.to_string()).join("cmdline"), "vim\0+\0export ORCA_TERMINAL_HANDLE=pane-1; x\0").unwrap(),
                    "a shell's argument after its line" => fs::write(env.root.join("proc").join(LEADER.to_string()).join("cmdline"), "bash\0-c\0vim $0\0export ORCA_TERMINAL_HANDLE=pane-1; x\0").unwrap(),
                    "the recorded pid, born later" => { record("session_pid", json!(LEADER)); record("session_pid_identity", json!("proc:49")); }
                    "another key" => {
                        record("pane_key", json!("tab:leaf"));
                        env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, leader: Some(i64::from(LEADER)), pane_key: Some("tab:other".into()), ..Pane::default() });
                    }
                    "another seat's program" => {
                        opencode_seat(&env, "oc-b", None);
                        fs::remove_dir_all(env.root.join("proc").join(LEADER.to_string())).unwrap();
                        process(&env, LEADER, 1, LEADER, &["/opt/bin/opencode"], "/dev/pts/9");
                        fs::write(env.root.join("proc").join(LEADER.to_string()).join("environ"), format!("FLEET_HOME={}\0FLEET_CHAT_NAME=oc-b\0ORCA_TERMINAL_HANDLE=pane-1\0", env.root.display())).unwrap();
                    }
                    _ => {}
                }
                let (rc, text) = match verb {
                    "stop" => env.words(&["seat", "stop", "oc"]),
                    "close" => env.words(&["seat", "close", "oc", "--because", "done", "--force"]),
                    _ => {
                        env.panes.lock().unwrap().push(PaneInfo { handle: "pane-1".into(), alive: true, leader: Some(LEADER), title: None });
                        let register = env.duty.register();
                        let rec = register.get_map("oc").unwrap().unwrap();
                        let _ = env.duty.park_stop("oc");
                        let said = super::lifecycle::end_seat_pane(&env.duty, "oc", &rec, "park", &|| Ok(()), false);
                        (i64::from(said.is_err()), said.err().unwrap_or_default())
                    }
                };
                let names = if case == "another seat's program" { "seat oc-b runs in it" } else { "process 100 (bash) leads it" };
                if rc != 1 || !env.events().is_empty() || !text.contains(names) { wrong.push(format!("{case}, {verb}: rc {rc} {:?}: {text}", env.events())); }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // danger: lost-data: a park closes whatever took the pane's place between its two looks.
    #[test]
    fn a_park_whose_pane_went_between_its_two_lists_closes_nothing() {
        let env = oc_beside_a_shell("oc-went");
        environ(&env, LEADER, "ORCA_TERMINAL_HANDLE=pane-1\0");
        env.panes.lock().unwrap().push(PaneInfo { handle: "pane-1".into(), alive: true, leader: Some(LEADER), title: None });
        env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-9".into(), alive: true, leader: Some(i64::from(LEADER)), ..Pane::default() });
        let register = env.duty.register();
        let (rec, records) = (register.get_map("oc").unwrap().unwrap(), env.root.join("_global/fleetd-front/seats"));
        let door = || crate::helperdoor::read(&records, "oc").is_some();
        let before = door();
        let park_said = env.duty.park_stop("oc");
        let end_said = super::lifecycle::end_seat_pane(&env.duty, "oc", &rec, "park", &|| Ok(()), false);
        assert!(park_said.is_ok() && end_said == Ok(None) && env.events().is_empty() && door() == before, "{park_said:?} {end_said:?} {:?}", env.events());
        assert_eq!(register.get_map("oc").unwrap().unwrap(), rec);
    }

    // danger: reached-people: a tmux name the seat's own dead window keeps lets no new start of the seat have it.
    /// The other side: a window fleet opened for the seat, whose program ended and left a shell, still closes.
    #[test]
    fn a_stop_closes_the_seats_own_leftover_pane() {
        for case in ["its environ has the mark", "its line has the mark", "the record names it", "the pane's lasting key"] {
            let env = oc_beside_a_shell("oc-leftover");
            let record = |key: &str, value: Value| env.duty.register().update_map("oc", |rec| { rec.insert(key.into(), value.clone()); true }).unwrap();
            let proc = env.root.join("proc").join(LEADER.to_string());
            match case {
                "its environ has the mark" => environ(&env, LEADER, "TERM=x\0ORCA_TERMINAL_HANDLE=pane-1\0"),
                "its line has the mark" => fs::write(proc.join("cmdline"), "bash\0-c\0export ORCA_TERMINAL_HANDLE=pane-1; opencode; exec bash\0").unwrap(),
                "the record names it" => { record("session_pid", json!(LEADER)); record("session_pid_identity", json!("proc:50")); }
                _ => {
                    record("pane_key", json!("tab:leaf"));
                    env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, leader: Some(i64::from(LEADER)), pane_key: Some("tab:leaf".into()), ..Pane::default() });
                }
            }
            stop_closes_pane_1(&env, case);
        }
    }

    /// A pane that could not be read is no pane proved empty: the relaunch names the read that failed and starts nothing.
    /// Each case hides the same live program, which the census has no name for.
    #[test]
    fn a_relaunch_over_a_pane_that_did_not_read_starts_nothing() {
        let mut wrong = Vec::new();
        for (case, says) in [("the list failed", "did not list its panes"), ("its foreground did not read", "what runs in front of it did not read"),
                             ("its host names no leader", "names no leader process")] {
            let env = opencode_on_a_real_walk("oc-unread");
            match case {
                "the list failed" => env.host.seen.lock().unwrap().list_fails = true,
                // The program in front is a pid /proc does not show.
                "its foreground did not read" => process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9"),
                _ => env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, shell: true, ..Pane::default() }),
            }
            for words in [&["--no-drain"][..], &[]] {
                let all = [&["seat", "relaunch", "oc", "--no-first-turn"], words].concat();
                let (rc, text) = env.words(&all);
                let refused = rc == 1 && env.events().is_empty() && text.contains(says) && text.contains("UNKNOWN") && text.contains("ask again");
                if !refused { wrong.push(format!("{case} {words:?}: rc {rc} {:?}: {}", env.events(), text.chars().take(120).collect::<String>())); }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The new pane's process, as the host's start leaves it: in the census, under the pane the start names.
    fn shows_in_its_new_pane(env: &Env) {
        let (census, proc_root) = (Arc::clone(&env.census), env.root.join("proc"));
        env.host.seen.lock().unwrap().on_start = Some(Box::new(move || {
            let dir = proc_root.join("7001");
            fs::create_dir_all(&dir).unwrap();
            let mut stat = vec!["S".to_owned(), "1".to_owned()];
            stat.extend((0..17).map(|_| "0".to_owned()));
            stat.extend(["90".to_owned(), "0".to_owned(), "0".to_owned()]);
            fs::write(dir.join("stat"), format!("7001 (devin) {}", stat.join(" "))).unwrap();
            let mut census = census.lock().unwrap();
            let mut row = census.rows[0].clone();
            (row.pid, row.ppid, row.starttime, row.pane, row.leader) = (7001, 7000, 90, Some("pane-new".into()), Some(7000));
            census.rows.push(row);
            census.by_seat.insert("me".into(), vec![OLD_PID, 7001]);
        }));
    }

    // danger: reached-people: a seat left running in two windows, two agents under one name.
    #[test]
    fn a_fold_onto_another_session_ends_the_seats_old_window_or_says_it_stands() {
        let mut failures = Vec::new();
        for (flag, proven, count) in [
            (None, true, Some(0)), (None, false, Some(0)), (None, true, None), (None, true, Some(1)),
            (Some("--force"), true, Some(0)), (Some("--force"), true, Some(1)), (Some("--force"), true, None),
            (Some("--no-drain"), true, Some(0)), (Some("--no-drain"), true, Some(1)), (Some("--no-drain"), true, None),
        ] {
            let mut env = Env::new("fold-old-window", "", true, true, json!({}));
            env.duty.helper_census = Some(crate::atrest::HelperCensus { claude_rows: Arc::new(|_| Ok(Vec::new())), devin_sessions: Arc::new(|_, _, _| Ok(Default::default())),
                seat_helpers: Arc::new(move |_, _, _| count.ok_or_else(|| "its sessions did not read".to_owned())) });
            shows_in_its_new_pane(&env);
            // Another process leads the pane the host lists: nothing proves it is the seat's.
            if !proven { env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, leader: Some(555), ..Pane::default() }); }
            let mut args = vec!["--session", OTHER, "--no-first-turn"];
            args.extend(flag);
            let (rc, text) = env.relaunch(&args);
            let log = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap();
            let ends = proven && count == Some(0);
            let says = match count {
                Some(0) if proven => "its old window was ended",
                Some(0) => "ITS OLD WINDOW STILL STANDS",
                Some(_) => "1 helper(s) of it run",
                None => "its helpers could not be counted",
            };
            let stops = env.events().iter().filter(|e| e.starts_with("stop ")).cloned().collect::<Vec<_>>();
            let expected = if ends { vec!["stop pane-1"] } else { Vec::new() };
            let alive = env.old_alive();
            if rc != 0 || !text.contains(says) || !log.contains(says) || stops != expected || alive == ends {
                failures.push(format!("{flag:?} proven={proven} count={count:?}: expected {says}, rc={rc} stops={stops:?} alive={alive}\n{text}\n{log}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_session_move_over_an_unreadable_pane_starts_nothing() {
        let env = Env::claude("session-unread-pane", &quiet_session());
        fs::write(env.root.join("cfg/projects/p").join(format!("{OTHER}.jsonl")), quiet_session()).unwrap();
        env.exit();
        env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-1".into(), alive: true, shell: true, ..Pane::default() });
        let (rc, text) = env.relaunch(&["--session", OTHER, "--no-first-turn"]);
        assert!(rc == 1 && env.events().is_empty() && text.contains("names no leader process") && text.contains("UNKNOWN"),
                "rc={rc} text={text} events={:?}", env.events());
    }

    /// The host gives a pane a new handle when it restarts; the record's lasting pane key still finds it.
    #[test]
    fn a_relaunch_finds_the_seats_pane_by_its_key_under_a_new_handle() {
        for (front, starts) in [("/opt/bin/newcli", 0), ("/bin/bash", 1)] {
            let env = opencode_on_a_real_walk("oc-new-handle");
            env.duty.register().update_map("oc", |rec| { rec.insert("pane_key".into(), json!("tab:leaf")); true }).unwrap();
            process(&env, LEADER, 1, LEADER, &[front], "/dev/pts/9");
            env.host.seen.lock().unwrap().pane = Some(Pane { handle: "pane-9".into(), alive: true, leader: Some(i64::from(LEADER)), pane_key: Some("tab:leaf".into()), ..Pane::default() });
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!((rc, env.events().len()), (1 - starts as i64, starts), "{front}: {text}");
            assert!(starts == 1 || text.contains("pane-9 is live on double, running newcli"), "{front}: {text}");
        }
    }

    /// A pane that is dead, or holds only a shell at its prompt (whatever agent its host last named there) or the very
    /// `fleet` that asks, runs no seat: the relaunch starts it.
    #[test]
    fn a_relaunch_over_a_dead_pane_or_a_bare_shell_starts_the_seat() {
        for case in ["dead", "its host lists it no more", "its process ended", "a shell at its prompt", "fleet itself"] {
            let env = opencode_on_a_real_walk("oc-gone");
            let handle = if case == "its host lists it no more" { "pane-7" } else { "pane-1" };
            let pane = Pane { handle: handle.into(), alive: case != "dead", agent: Some("opencode2".into()), leader: Some(i64::from(LEADER)), ..Pane::default() };
            match case {
                "a shell at its prompt" => process(&env, LEADER, 1, LEADER, &["/bin/bash"], "/dev/pts/9"),
                "fleet itself" => {
                    process(&env, LEADER, 1, OLD_PID, &["/bin/bash"], "/dev/pts/9");
                    process(&env, OLD_PID, LEADER, OLD_PID, &["/opt/bin/fleet", "seat", "relaunch", "oc"], "/dev/pts/9");
                }
                _ => {}
            }
            env.host.seen.lock().unwrap().pane = Some(pane);
            let (rc, text) = env.words(&["seat", "relaunch", "oc", "--no-drain", "--no-first-turn"]);
            assert_eq!(rc, 0, "{case}: {text}");
            assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).count(), 1, "{case}: {text}");
        }
    }

    /// A `fleet seat launch` execs in the caller's shell, so its one record write (the release note) carries the
    /// minted id its exec argv resumes: a later resume of that seat finds it.
    #[test]
    fn opencode_a_launch_records_the_id_its_exec_carries() {
        let env = Env::new("oc-launch", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        let (rc, text) = env.seat(&["launch", "oc", "--no-first-turn"]);
        assert_eq!(rc, 0, "{text}");
        let id = recorded_session(&env, "oc").expect("a launch records the id it execs");
        assert!(is_opencode_session(&id), "the row's shape with random hex: {id}");
    }

    /// A `--print` run shows a line but writes nothing into the record: the id it would mint never replaces a recorded one.
    #[test]
    fn opencode_a_print_run_mints_nothing_into_the_record() {
        let env = Env::new("oc-print", "", false, true, json!({}));
        opencode_seat(&env, "oc", Some(SID));
        let (rc, text) = env.seat(&["spawn", "oc", "--print"]);
        assert_eq!(rc, 0, "{text}");
        let line = text.lines().next().unwrap_or_default();
        assert!(!line.contains("--session"), "a print run mints nothing, so its line shows no session: {line}");
        assert_eq!(recorded_session(&env, "oc").as_deref(), Some(SID), "a print run leaves the recorded session");
        assert!(env.host.seen.lock().unwrap().starts.is_empty(), "a print run starts nothing");
    }

    /// A caller's own session word beside the minted id refuses: one session per start, as the claude passthrough does.
    #[test]
    fn opencode_a_callers_session_word_beside_a_minted_id_refuses() {
        let env = Env::new("oc-extra", "", false, true, json!({}));
        *env.census.lock().unwrap() = Census::default();
        opencode_seat(&env, "oc", None);
        const T: &str = "ses_other000000000000000000000000000";
        for extra in [vec!["--session", T], vec!["--continue"]] {
            let mut words = vec!["spawn", "oc", "--no-first-turn", "--"];
            words.extend(extra.iter().copied());
            let (rc, text) = env.seat(&words);
            assert_eq!(rc, 1, "{words:?} refuses: {text}");
            assert!(text.contains("one session per start"), "{words:?} names the rule: {text}");
        }
    }

    #[test]
    fn a_relaunch_writes_the_launch_time_and_never_leaves_a_stale_one() {
        let env = Env::claude("relaunch-stamp", &quiet_session());
        // The seat's old process has ended, as it has after every relaunch this row saw: nothing to stop, so the relaunch
        // reaches its publication instead of refusing at the exit bound.
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        *env.census.lock().unwrap() = Census::default();
        let before = crate::record::now_epoch() - 3600.0;
        let old_ts = crate::record::epoch_ts(before).expect("an epoch in range spells a timestamp");
        env.duty.register().update_map("me", |rec| {
            rec.insert("started_at".into(), json!(before));
            rec.insert("ts".into(), json!(old_ts));
            rec.insert("started_by".into(), json!("resume"));
            true
        }).unwrap();
        let (rc, text) = env.relaunch(&["--no-drain"]);
        assert_eq!(rc, 0, "{text}");
        let rec = env.duty.register().get_map("me").unwrap().unwrap();
        let started = rec.get("started_at").and_then(Value::as_f64).expect("the relaunch writes its launch time");
        assert!(started > before + 60.0, "the relaunch left the launch time stale ({started} vs {before}): {rec:?}");
        let stamped = rec.get("ts").and_then(Value::as_str).and_then(crate::fold::parse_iso8601);
        let stamp = stamped.unwrap_or_else(|| panic!("the relaunch left no readable launch timestamp: {rec:?}"));
        assert!(stamp > before + 60.0, "the record still reads its launch time from the old ts: {stamp}");
        // The two spellings name ONE instant: a reader that prefers `started_at` and one that prefers `ts` cannot
        // disagree about when this seat launched.
        assert!((stamp - started).abs() < 1.0, "ts and started_at must name one instant: {stamp} vs {started}");
        assert_eq!(rec.get("started_by").and_then(Value::as_str), Some("relaunch"), "{rec:?}");
    }
}

#[cfg(test)]
mod wall_turns_lock_tests {
    use super::*;
    use crate::census::Census;
    use crate::wake::rebind::PaneInfo;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    const RESET: f64 = 1_764_777_600.0;

    #[test]
    fn wall_turns_releases_walls_lock_and_rereads_record_after_due_wake() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("duty-wallturns-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        let panes_dir = state_root.join("panes");
        for d in [&global, &global.join(".state"), &state_root.join("seats"), &chat_dir, &panes_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let now = RESET + 40.0;
        fs::write(global.join("settings.json"), serde_json::to_vec(&json!({
            "seats.integrator_seat": "boss",
            "seats.pane_host": "headless"
        })).unwrap()).unwrap();
        let log_path = panes_dir.join("pane_1.log");
        fs::write(&log_path, "Free usage limit reached · resets 6pm (UTC)\n").unwrap();
        fs::write(panes_dir.join("pane_1.json"), serde_json::to_vec(&json!({
            "handle": "pane_1", "pid": 4242, "start": 777, "log": log_path.to_string_lossy()
        })).unwrap()).unwrap();
        let mut record = json!({
            "seat": "s1", "harness": "vendor-cli", "cli": "opencode", "agent_cmd": "opencode",
            "worktree": "/w", "pane_host": "headless", "handle": "pane_1"
        });
        fs::create_dir_all(root.join("proc/4242")).unwrap();
        fs::write(root.join("proc/4242/stat"), "4242 (opencode) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0").unwrap();
        let mut census = Census::default();
        census.by_seat.insert("s1".into(), vec![4242]);
        let pane = PaneInfo { handle: "pane_1".into(), alive: true, leader: Some(100), title: None };
        let duty = SeatsDuty::new(&global, &state_root, Some(chat_dir))
            .with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(move || Ok(vec![pane.clone()])));
        crate::record::put_map(&duty.register(), "s1", record.as_object_mut().unwrap()).unwrap();
        let door = crate::walldoor::Door::new(&global);
        // Seed an open watch-only entry that is already due at `now`.
        door.enter_watch("s1", RESET, "old wall", RESET - 600.0, RESET - 600.0, None, "wall-wake").unwrap();

        let lines = duty.wall_turns(now, None, None);
        assert!(duty.walls.try_lock().is_ok(), "self.walls mutex must be released after wall_turns: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("wall door")), "due watch entry must tick and new banner enter walldoor: {lines:?}");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod authored_teams_tests {
    use super::authored_teams;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn base(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let b = std::env::temp_dir().join(format!("g5-authored-teams-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(b.join("global")).unwrap();
        fs::create_dir_all(b.join("fab")).unwrap();
        b
    }

    #[test]
    fn a_fronts_registry_link_reads_its_teams_and_a_loop_is_never_an_empty_roster() {
        let b = base("link");
        let (global, fab) = (b.join("global"), b.join("fab"));
        fs::write(b.join("prior-registry.json"), br#"{"version": 1, "projects": {"alpha": {"name": "alpha", "path": "/x/alpha"}}}"#).unwrap();
        fs::write(fab.join("registry-authored.json"),
            br#"{"version": 1, "projects": {"alpha": {"path": "/x/alpha", "team": {"v": 1, "members": [{"seat": "lead-1", "family": "claude", "role": "lead"}]}}}}"#).unwrap();
        symlink(b.join("prior-registry.json"), global.join("registry.json")).unwrap();
        let got = format!("{:?}", authored_teams(&global, &fab));
        assert!(got.contains("lead-1"), "the linked registry's authored team reads: {got}");

        fs::remove_file(global.join("registry.json")).unwrap();
        symlink(global.join("loop-b"), global.join("registry.json")).unwrap();
        symlink(global.join("registry.json"), global.join("loop-b")).unwrap();
        let got = format!("{:?}", authored_teams(&global, &fab));
        assert!(got.starts_with("Err("), "a registry that does not read is an error, never an empty roster: {got}");
        let _ = fs::remove_dir_all(&b);
    }
}

#[cfg(test)]
mod settings_cache_rchar_tests {
    use super::*;
    use crate::host::Settings as HostSettings;
    use crate::recipe::Settings as RecipeSettings;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct CleanDir {
        root: PathBuf,
        settings: PathBuf,
    }

    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.settings, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn warm_verdicts_and_wall_turns_bound_settings_rchar_and_invalidate_on_edit_and_chmod() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-settings-rchar-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        fs::create_dir_all(root.join("proc")).unwrap();
        let settings_path = root.join("settings.json");
        let _guard = CleanDir { root: root.clone(), settings: settings_path.clone() };

        let pad = "a".repeat(45_000);
        let initial = json!({
            "seats.turn_stall_s": 1200,
            "seats.host_timeout_s": 15,
            "seats.vendor_cli_model": ["agy=gemini-pro"],
            "_pad": pad,
        });
        fs::write(&settings_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let mut names = Vec::with_capacity(100);
        let mut live_census = crate::census::Census::default();
        for i in 0..100usize {
            let seat = format!("seat-{i:03}");
            let rec = if i < 50 {
                let pid = 50_000 + i as i32;
                live_census.by_seat.insert(seat.clone(), vec![pid]);
                live_census.rows.push(crate::census::Row {
                    pid,
                    ppid: 1,
                    starttime: 100 + i as u64,
                    comm: "claude".to_owned(),
                    kind: crate::census::Kind::Anthropic,
                    cli: "claude",
                    seat: Some(seat.clone()),
                    home: None,
                    session: Some(format!("sess-{i:03}")),
                    session_via: Some("harness"),
                    attribution: "env",
                    family_env: None,
                    session_shared: false,
                    harness_pid: None,
                    cwd: None,
                    pane: None,
                    leader: Some(pid),
                    parent_pid: None,
                    headless: false,
                    child: false,
                });
                json!({
                    "seat": seat,
                    "harness": "claude-native",
                    "session": format!("sess-{i:03}"),
                    "started_at": 1_700_000_000.0_f64,
                })
            } else {
                json!({
                    "seat": seat,
                    "harness": "vendor-cli",
                    "pane_host": "headless",
                    "handle": format!("h-{i:03}"),
                })
            };
            let Value::Object(mut map) = rec else { unreachable!() };
            crate::record::put_map(&reg, &seat, &mut map).unwrap();
            names.push(seat);
        }

        // Advance the test clock past the 2.0s racy_s settle window so settings.json is eligible for caching.
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let census_arc = Arc::new(live_census);
        let duty = SeatsDuty::new(&root, &root, Some(root.join("chat"))).with_runtime(
            root.join("proc"),
            Arc::new(move |_| (*census_arc).clone()),
            Arc::new(|| Ok(Vec::new())),
        );

        // Warm-up pass populates the stat-keyed cache.
        let warm = duty.verdicts(&names);
        assert_eq!(warm.len(), 100);
        let _ = duty.wall_turns(1_700_000_500.0, None, None);

        // Measured warm pass: verdicts + wall_turns over 100 seats must stay <= 256 KiB rchar.
        let before = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let got = duty.verdicts(&names);
        let _ = duty.wall_turns(1_700_000_500.0, None, None);
        let delta = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(before);
        eprintln!("SETTINGS_CACHE_RCHAR_AFTER={delta}");
        assert_eq!(got.len(), 100);
        assert!(
            delta <= 256 * 1024,
            "warm verdicts+wall_turns over 100 seats read {delta} bytes rchar (limit 262144 bytes)"
        );

        // Drop the test-clock shift before testing live invalidation inside the racy window.
        drop(clk);

        // Chmod 0000 on the cached settings.json must invalidate immediately (no stale positive cache).
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_settings_map(&root).is_err(), "chmod 0000 settings.json must error, not return stale cache");
        assert!(
            (DutyHostSettings { global: &root, state_root: &root }).get("seats.host_timeout_s").is_err(),
            "DutyHostSettings must error on chmod 0000 settings.json"
        );
        assert!(
            matches!(
                (DutyRecipeSettings { global: &root }).setting("seats.vendor_cli_model"),
                crate::recipe::Lookup::Unreadable(_)
            ),
            "DutyRecipeSettings must return Unreadable on chmod 0000 settings.json"
        );

        // Restore permissions and edit settings.json: new values must be visible immediately.
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600)).unwrap();
        let updated = json!({
            "seats.turn_stall_s": 777,
            "seats.host_timeout_s": 99,
            "seats.vendor_cli_model": ["agy=gemini-next"],
            "_pad": pad,
        });
        fs::write(&settings_path, serde_json::to_vec(&updated).unwrap()).unwrap();
        assert_eq!(read_setting(&root, "seats.turn_stall_s"), Some(json!(777)));
        assert_eq!(
            (DutyHostSettings { global: &root, state_root: &root }).get("seats.host_timeout_s").unwrap(),
            json!(99)
        );
        // The new word, merged by word over the shipped list: the other CLIs keep theirs.
        assert_eq!(crate::recipe::keyed(&DutyRecipeSettings { global: &root }, "seats.vendor_cli_model", "agy").unwrap().as_deref(), Some("gemini-next"));
        assert!(crate::recipe::keyed(&DutyRecipeSettings { global: &root }, "seats.vendor_cli_model", "grok").unwrap().is_some());
    }
}

#[cfg(test)]
mod duty_host_settings_tests {
    use super::*;
    use crate::host::Settings as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// A fresh global dir holding `settings` as its settings.json, removed when dropped.
    struct Home(PathBuf);
    impl Home {
        fn new(settings: Value) -> Self {
            let root = std::env::temp_dir().join(format!("duty-host-settings-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
            Home(root)
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Both resolve under the configured user-data dir, and with none configured under the shipped one, never at the
    /// root.
    #[test]
    fn duty_orca_runtime_and_daemon_log_resolve_under_the_orca_user_data_dir() {
        let configured = Home::new(json!({}));
        let user_data = configured.0.join("orca-data");
        std::fs::write(configured.0.join("settings.json"), serde_json::to_vec(&json!({"seats.orca_user_data": user_data.to_string_lossy()})).unwrap()).unwrap();
        let shipped = Home::new(json!({}));
        let home_default = PathBuf::from(crate::host::orca::expand_home("~/.config/orca"));
        assert!(home_default.is_absolute() && home_default != Path::new("/.config/orca"), "the test needs a HOME: {home_default:?}");
        for (home, dir) in [(&configured, &user_data), (&shipped, &home_default)] {
            let orca = crate::host::orca::Orca::new(&DutyHostSettings { global: &home.0, state_root: &home.0 }).unwrap();
            // Debug spellings, so this reads the same on an adapter whose paths are a String or an Option<PathBuf>.
            let runtime = format!("{:?}", orca.runtime_path());
            let log = format!("{:?}", orca.daemon_log());
            let want_runtime = dir.join("orca-runtime.json").display().to_string();
            let want_log = dir.join("logs").join("daemon.log").display().to_string();
            assert!(runtime.contains(&want_runtime), "runtime metadata {runtime} is not {want_runtime}");
            assert!(log.contains(&want_log), "daemon log {log} is not {want_log}");
            assert!(!runtime.contains("\"/orca-runtime.json\""), "runtime metadata at the root: {runtime}");
        }
    }

    /// Every `seats.*` key the shipped catalog carries reads, through duty 2's own adapter on a home that sets none, exactly the catalog's shipped default (fleetd-store `shipped_fleet.json`, read here from disk): no second hand-kept default table.
    #[test]
    fn duty_host_settings_read_every_seats_key_as_the_shipped_catalog_ships_it() {
        let home = Home::new(json!({}));
        let duty = DutyHostSettings { global: &home.0, state_root: &home.0 };
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fleetd-store/src/settings/shipped_fleet.json");
        let catalog: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let keys: Vec<(&String, &Value)> = catalog["keys"].as_object().unwrap().iter().filter(|(k, _)| k.starts_with("seats.")).collect();
        assert!(keys.len() > 100, "the catalog read {} seats keys", keys.len());
        let drift: Vec<String> = keys
            .iter()
            .filter_map(|(k, entry)| {
                let (want, got) = (entry.get("default").cloned(), duty.get(k).ok());
                (got != want).then(|| format!("{k}: duty {got:?}, catalog {want:?}"))
            })
            .collect();
        assert!(drift.is_empty(), "{} of {} seats keys drift from the catalog:\n{}", drift.len(), keys.len(), drift.join("\n"));
    }
}

#[cfg(test)]
mod relaunch_leader_tests {
    use super::*;

    #[test]
    fn relaunch_finds_a_live_parked_orca_panes_leader_through_duty_settings() {
        const CHILD: &str = "FLEETD_SEATS_RELAUNCH_LEADER_CHILD";
        const NAME: &str = "duty::relaunch_leader_tests::relaunch_finds_a_live_parked_orca_panes_leader_through_duty_settings";
        if std::env::var_os(CHILD).is_none() {
            let home = std::env::temp_dir().join(format!("duty-relaunch-leader-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
            std::fs::create_dir_all(&home).unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
                .env("HOME", &home).env(CHILD, "1")
                .env_remove("ORCA_ENVIRONMENT").env_remove("ORCA_PAIRING_CODE")
                .stdin(std::process::Stdio::null()).output().unwrap();
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && text.contains("1 passed"), "the child run (HOME={}) did not pass:\n{text}", home.display());
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let (pid, ticks, born) = {
            let raw = std::fs::read("/proc/self/stat").unwrap();
            let right = raw.iter().rposition(|b| *b == b')').unwrap();
            let fields: Vec<&[u8]> = raw[right + 2..].split(u8::is_ascii_whitespace).filter(|f| !f.is_empty()).collect();
            let ticks: u64 = std::str::from_utf8(fields[19]).unwrap().parse().unwrap();
            let stat = std::fs::read_to_string("/proc/stat").unwrap();
            let btime: f64 = stat.lines().find_map(|l| l.strip_prefix("btime ")).unwrap().trim().parse().unwrap();
            (std::process::id() as i32, ticks, btime + ticks as f64 / 100.0)
        };
        let pty = "c247513d-c1ea-4357-ad50-aa68bf705bd6::/home/u/.fleet/orca-panes@@70b14e6a";
        let logs = home.join(".config/orca/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let (secs, ms) = (born.floor() as i64, ((born - born.floor()) * 1000.0) as i64);
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let (y, m, d) = fleetd_infra::time::civil_from_days(days);
        let stamp = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z", rem / 3600, rem % 3600 / 60, rem % 60);
        std::fs::write(logs.join("daemon.log"), format!("{}\n", json!({"src": "daemon", "ts": stamp, "pid": pid, "event": "session-created", "sessionId": pty}))).unwrap();
        // The live grok row: orphaned, yet connected and still naming its tab.
        let row = json!({"handle": "term_live", "ptyId": pty, "orphaned": true, "recordedPaneKey": "3126ac87:b0f76176",
            "worktreePath": "/home/u/.fleet/orca-panes", "tabId": "3126ac87", "title": "s", "connected": true, "writable": true,
            "lastOutputAt": 1796755975789u64, "executionHostId": "local", "agentIdentity": "grok", "paneRuntimeId": -1});
        let reply = home.join("reply.json");
        std::fs::write(&reply, json!({"ok": true, "result": {"terminals": [row]}}).to_string()).unwrap();
        let (source, exe) = (home.join("orca.src"), home.join("orca"));
        std::fs::write(&source, format!("#!/bin/sh\ncat '{}'\n", reply.display())).unwrap();
        // cp writes the script in its own process (no ETXTBSY from a sibling's fork, as tests/orca_leader_teeth.rs says).
        assert!(std::process::Command::new("cp").arg("--").arg(&source).arg(&exe).status().unwrap().success());
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let global = home.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        // The fake CLI answers with no running Orca runtime here; fleetd.request_spawn=false allows the CLI path
        // while keeping seats.orca_user_data absent so it resolves from the shipped catalog default.
        std::fs::write(global.join("settings.json"), json!({"fleetd.request_spawn": false, "seats.orca_exe": exe.to_string_lossy()}).to_string()).unwrap();
        let host = crate::host::host_of(&DutyHostSettings { global: &global, state_root: &global }, "orca").unwrap();
        let panes = host.list(None).unwrap();
        assert_eq!(panes.iter().map(|p| (p.handle.as_str(), p.live(), p.leader)).collect::<Vec<_>>(), vec![("term_live", true, Some(i64::from(pid)))],
            "duty 2's Orca adapter names the live parked pane's leader from the daemon log under the shipped user-data dir");
        let census_of = |owner: i32, owner_ticks: u64| {
            let mut census = crate::census::Census::default();
            census.rows.push(crate::census::Row {
                pid: owner, ppid: 1, starttime: owner_ticks, comm: "grok".into(), kind: crate::census::Kind::Vendor, cli: "vendor",
                seat: Some("s".into()), home: None, attribution: "n/a", session: None, session_via: None, family_env: None, session_shared: false, harness_pid: None,
                cwd: None, pane: None, leader: Some(owner), parent_pid: None, headless: false, child: false,
            });
            census.by_seat.insert("s".into(), vec![owner]);
            census
        };
        let record = json!({"seat": "s", "harness": "vendor-cli", "pane_host": "orca", "handle": "term_live"});
        let bounds = crate::relaunchstop::Bounds { draft_wait_s: 0.0, settle_s: 0.0, exit_s: 0.0, look_s: 0.01, dialog: String::new(), tail_lines: 1, presence_settle_s: 0.0, questions: Vec::new() };
        let stop = |census: &crate::census::Census| {
            let (mut sleep, mut now) = (|_s: f64| {}, || 0.0);
            let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
            crate::relaunchstop::stop_first(host.as_ref(), "s", record.as_object().unwrap(), census, Path::new("/proc"),
                &crate::relaunchstop::Stop::Close, &|| Ok(()), &bounds, "fleet seat relaunch", &mut clock)
        };
        // The seat's own process leads the pane: it is closed, and this process (never ending) is waited on past the bound.
        let why = stop(&census_of(pid, ticks)).unwrap_err();
        assert!(why.contains("is still running after") && why.contains("its pane term_live closed"), "the seat's own pane is its target: {why}");
        // The pane is led by a process that is not the seat's (pid 1 stands for another seat's): nothing is closed.
        let why = stop(&census_of(1, 0)).unwrap_err();
        assert!(why.contains(&format!("its pane term_live is now held by another process (leader {pid}, not one of s's own)")), "a foreign leader refuses: {why}");
    }
}

#[cfg(test)]
mod fact_pane_tests {
    use super::*;

    struct NoKeys;
    impl crate::host::Settings for NoKeys {
        fn get(&self, key: &str) -> Result<Value, String> {
            Err(format!("{key} is not set"))
        }
    }

    fn pane(handle: &str, alive: bool) -> crate::host::Pane {
        crate::host::Pane { handle: handle.into(), alive, ..Default::default() }
    }

    #[test]
    fn a_stale_recorded_handle_is_rebound_through_the_current_coordinator() {
        let dir = std::env::temp_dir().join(format!("fact-pane-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"handle": "term_new"}"#).unwrap();
        let record = serde_json::json!({"seat": "s", "harness": "vendor-cli", "pane_host": "orca", "handle": "term_old",
            "driver_state": dir.to_string_lossy()}).as_object().cloned().unwrap();
        let census = crate::census::Census::default();
        let got = fact_pane(&dir, "s", "s", &record, Ok(vec![pane("term_old", false), pane("term_new", true)]), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_new".to_owned()), "the coordinator's current pane, not the dead recorded one");
        let got = fact_pane(&dir, "s", "s", &record, Ok(vec![pane("term_old", true), pane("term_new", true)]), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_old".to_owned()), "a live recorded pane stays bound");
        let got = fact_pane(&dir, "s", "s", &record, Err("the host did not answer".into()), &census, &NoKeys);
        assert_eq!(got.map(|p| p.handle), Some("term_old".to_owned()), "an unread list leaves the recorded handle");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod orca_screen_cache_on_the_duty_path {
    /// Duty 2's own settings (DutyHostSettings) used to leave the pane tail TTL unset, so every adapter a tick built
    /// read its TTL as 0 and every look read its pane anew. Four hang-sensor looks at one pane, each through a new
    /// adapter as `host_for` builds it, start ONE `terminal read`. The list reads and names no lastOutputAt for the
    /// pane: that is the look the screen cache answers (a list that does not read reads now).
    #[test]
    fn four_looks_through_four_adapters_read_the_pane_once() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("g5-duty-screens-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
        std::fs::create_dir_all(&state_root).unwrap();
        let (exe, calls) = (root.join("orca"), root.join("calls"));
        let reply = serde_json::json!({"ok": true, "result": {"terminal": {"tail": ["a", "held-9"]}}}).to_string();
        let listed = serde_json::json!({"ok": true, "result": {"terminals": [{"handle": "p-duty", "connected": true}]}}).to_string();
        std::fs::write(&exe, format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = list ]; then printf '%s' '{}'; else printf '%s' '{}'; fi\n",
            calls.display(), listed, reply,
        )).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The fake CLI answers each pane read, with no Orca runtime here: fleetd.request_spawn's rollback lets it.
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "seats.orca_exe": exe.to_string_lossy(),
            "seats.orca_user_data": root.join("no-orca").to_string_lossy(),
            "fleetd.request_spawn": false,
        }).to_string()).unwrap();
        let duty = crate::SeatsDuty::new(&global, &state_root, None);
        let record = serde_json::json!({"seat": "s", "pane_host": "orca", "handle": "p-duty"});
        let record = record.as_object().unwrap();
        for _ in 0..4 {
            assert_eq!(duty.pane_tail(record, 1, crate::record::now_epoch(), false), (Some("held-9".to_owned()), None));
        }
        let reads = std::fs::read_to_string(&calls).unwrap_or_default().lines().filter(|l| l.starts_with("terminal read")).count();
        assert_eq!(reads, 1, "four looks inside PANE_TAIL_TTL_DEFAULT_S through four adapters read the pane once");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The pane-tail memory (crate::panetail) keeps a tail under the pane's last output, so a quiet pane is never read
    /// again; the process's Orca screen cache answers a look from a screen up to `PANE_TAIL_TTL_DEFAULT_S` (60 s) old. Composed, a
    /// screen held from BEFORE the pane's output was the look's answer and was kept under that output, so the pane's newest
    /// screen (a wall banner, a dialog) went unread for as long as the pane then stayed quiet. A pane that wrote is read,
    /// and that read answers the process's other looks.
    #[test]
    fn a_pane_that_wrote_is_never_answered_with_its_screen_from_before() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("g5-duty-held-kept-{}-{}", std::process::id(), crate::record::now_epoch() as u64));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
        std::fs::create_dir_all(&state_root).unwrap();
        let (exe, calls, list, screen) = (root.join("orca"), root.join("calls"), root.join("list.json"), root.join("screen.json"));
        std::fs::write(&exe, format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n",
            calls.display(), list.display(), screen.display(),
        )).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The fake CLI answers each pane read, with no Orca runtime here: fleetd.request_spawn's rollback lets it.
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "seats.orca_exe": exe.to_string_lossy(),
            "seats.orca_user_data": root.join("no-orca").to_string_lossy(),
            "fleetd.request_spawn": false,
        }).to_string()).unwrap();
        let wrote = |at_s: f64, text: &str| {
            let row = serde_json::json!({"handle": "p-kept", "connected": true, "lastOutputAt": at_s * 1000.0});
            std::fs::write(&list, serde_json::json!({"ok": true, "result": {"terminals": [row]}}).to_string()).unwrap();
            std::fs::write(&screen, serde_json::json!({"ok": true, "result": {"terminal": {"tail": [text]}}}).to_string()).unwrap();
        };
        let reads = || std::fs::read_to_string(&calls).unwrap_or_default().lines().filter(|l| l.starts_with("terminal read")).count();
        let record = serde_json::json!({"seat": "s", "pane_host": "orca", "handle": "p-kept"});
        let record = record.as_object().unwrap();
        let mut duty = crate::SeatsDuty::new(&global, &state_root, None);
        duty.timings.pane_list_max_age_s = Some(0.0);
        let look = |duty: &crate::SeatsDuty| duty.pane_tail(record, 1, crate::record::now_epoch(), false);

        wrote(crate::record::now_epoch() - 100.0, "screen-1");
        assert_eq!(look(&duty), (Some("screen-1".to_owned()), None));
        assert_eq!(reads(), 1);
        // The pane writes after that read, well inside PANE_TAIL_TTL_DEFAULT_S (60 s).
        wrote(crate::record::now_epoch(), "screen-2");
        assert_eq!(look(&duty), (Some("screen-2".to_owned()), None), "a pane that wrote was answered with its screen from before");
        assert_eq!(reads(), 2);
        // Quiet since: the memory answers, no read.
        assert_eq!(look(&duty), (Some("screen-2".to_owned()), None));
        assert_eq!(reads(), 2, "a quiet pane's kept tail answers without a read");
        // The memory's read is the process's: another reader's look inside PANE_TAIL_TTL_DEFAULT_S reads nothing.
        let settings = super::DutyHostSettings { global: &global, state_root: &state_root };
        let host = crate::host::host_of(&settings, "orca").unwrap();
        assert_eq!(host.tail_held("p-kept", 1).unwrap(), "screen-2");
        assert_eq!(reads(), 2, "the memory's read answers another reader's look from the process's screen cache");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn harness_for_launch_handles_symlink_and_tilde_config_home() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("g5-duty-harness-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let global = root.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let profile = root.join(".config/orca/claude-profiles/shared/home");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("settings.json"), "{}").unwrap();
        let link = root.join(".fleet/fleet-claude-home");
        symlink(&profile, &link).unwrap();
        std::fs::write(global.join("settings.json"), serde_json::json!({
            "door.hook_homes": ["{fleet_home}/fleet-claude-home", "~/.config/orca/claude-profiles/*/home"],
            "seatconfig.claude_homes": ["{fleet_home}/fleet-claude-home", "~/.config/orca/claude-profiles/*/home"],
            "seatconfig.auto_compact_enabled": false,
            "seatconfig.auto_compact_window": 500000,
            "owner_web.config_backups_dir": root.join("backups").display().to_string(),
        }).to_string()).unwrap();
        let duty = crate::SeatsDuty::new(&global, &state_root, None);
        let said = super::lifecycle::harness_for_home(&duty, &link, true).expect("symlinked cdir must render");
        assert!(said.is_some_and(|v| !v.is_empty()), "first render via symlink writes keys");
        let again = super::lifecycle::harness_for_home(&duty, std::path::Path::new("~/.fleet/fleet-claude-home"), true)
            .expect("tilde-prefixed symlinked cdir must resolve and stay current");
        assert_eq!(again, Some(Vec::new()), "second render via ~/ is already current");
        let _ = std::fs::remove_dir_all(&root);
    }
}

// Last in the file: the ledger's route reader stops at the first test module, so one declared above the duty's impl hides it.
#[cfg(test)]
mod who_tests;
