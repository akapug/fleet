
pub(super) use crate::capacity::{Inputs, Limit, PlanOverride};
pub(super) use crate::modes::{self, family_word};
pub(super) use crate::reading::{self, Room};
pub(super) use crate::settings::Settings;
pub(super) use crate::words::State;
pub(super) use crate::{meters, rooms, Verb};
pub(super) use fleetd_infra::duty::CliAnswer;
pub(super) use serde_json::{json, Map, Value};
pub(super) use std::collections::BTreeMap;
pub(super) use std::sync::Arc;
#[cfg(test)]
pub(super) use fleetd_infra::time::now_epoch as unix_now;

/// The held minutes fold slot a board pass reads through, shared with the usage fold's pass.
pub(crate) type UsageSlot = Arc<std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>;
pub(crate) type GoSlot = Arc<crate::goallowance::FoldSlot>;

/// A word per seat from duty 2 over one census walk: its verdict (`fleet seat state`'s), or its program fact (running or
/// gone); Err names why a seat's did not read.
pub type AccountReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<(String, String), String>> + Send + Sync>;
pub type LiveReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<String, String>> + Send + Sync>;
/// The name of the computer a seat runs on, read off its own gate file (duty 2 `guest_node`), or why it did not read:
/// `Ok(None)` per seat when the seat is no guest or its gate stands or names none.
pub type NodeReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<Option<String>, String>> + Send + Sync>;
/// How many helpers fleet itself runs for one seat now (duty 2 `headless_helpers_of`), or why it did not read.
pub type HelpersReader = Arc<dyn Fn(&str) -> Result<i64, String> + Send + Sync>;
pub type TaskReader = Arc<dyn Fn(&fleetd_tasks::Select<'_>) -> Result<Vec<Value>, String> + Send + Sync>;
/// Each seat's owed inbox row count from duty 9 (`None` per seat when reading its inbox hit a fault).
pub type OwedReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Option<i64>> + Send + Sync>;
/// Each seat's beacon verdict and why (duty 9's `wake_path`): the board's `beacon` column. `None` per seat when the seat's
/// beacon did not read; the front binds it from `fleetd-chat`'s beacon registry reader.
pub type BeaconReader = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, Option<(String, String)>> + Send + Sync>;

pub type MakerReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, String> + Send + Sync>;
pub type FullRowReader = Arc<dyn Fn(&[String]) -> Result<BTreeMap<String, Value>, String> + Send + Sync>;
pub type LandsReader = Arc<dyn Fn() -> Result<Vec<fleetd_tasks::brief::LandOutcome>, String> + Send + Sync>;

pub type DispatchReader = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

/// The other duties' readers the board reads; None is not bound (UNKNOWN on the board, said).
#[derive(Clone, Default)]
pub struct Sources {
    /// How many helpers fleet itself runs for a seat (duty 2's headless pane host), beside the seat's own subagents.
    pub helpers: Option<HelpersReader>,
    /// Each seat's verdict word (the board's live column).
    pub live: Option<LiveReader>,
    /// The name of the computer a seat whose state word says it runs on another computer runs on (duty 2's guest gate
    /// file): the board's `live_why` for such a seat. None means not bound on this front.
    pub live_node: Option<NodeReader>,
    pub tasks: Option<TaskReader>,
    pub dispatch: Option<DispatchReader>,
    /// Each seat's owed inbox row count from duty 9 (`fleetd-chat`): None means not bound on this front.
    pub owed: Option<OwedReader>,
    /// Each seat's beacon verdict and why (duty 9's `wake_path` over the beacon registry): the board's `beacon` column.
    /// None means not bound on this front (the board says BEACON_UNREAD).
    pub beacons: Option<BeaconReader>,
    pub program: Option<LiveReader>,
    /// The account each seat's running process is proven to spend, and how (duty 2's `running_accounts`): seat-facts.json's
    /// `account`. None means not bound on this front, so each reads UNKNOWN.
    pub accounts: Option<AccountReader>,
    /// Each seat's live main processes (duty 2's census): the free-slots memo writer adopts a seat no hook reached from it.
    pub rows: Option<crate::seatlive::RowsReader>,
    /// The chat store, whose roster names the project a seat's memo carries.
    pub chat_dir: Option<std::path::PathBuf>,
    /// The process census's state dir, where the memo writer files each harness process's session.
    pub sessions_dir: Option<std::path::PathBuf>,
    /// The account switch's effects (pane host, seat register and lifecycle, panes, chat, proofs), bound by the front.
    pub autoswitch: Option<crate::autoswitch::Bound>,
    pub pull: Option<crate::planlead::Pull>,
    pub digest: Option<crate::planlead::Digest>,
    /// Lane-fill's own sample of a seat (fleetd-tasks resident/lanefill.rs `Read`): its free lanes and the rows of its own a
    /// helper could start on, so `fleet plan` names what lane-fill starts. None means not bound on this front (the picks say
    /// UNKNOWN).
    pub fill: Option<fleetd_tasks::resident::lanefill::Read>,
    /// The hub's process starts and the longest wait of a landing job, as the stack looks last read them ([`crate::hubroof`]).
    /// None means not bound on this front (the board then prints no roof line).
    pub hub_roof: Option<crate::hubroof::Reader>,
    pub makers: Option<MakerReader>,
    pub full_rows: Option<FullRowReader>,
    pub lands: Option<LandsReader>,
    pub lead_of: Option<crate::planlead::LeadOf>,
    pub carried: Option<crate::planlead::Carried>,
}

pub(super) const HEAD: &str = "fleet capacity board (basic) — per project, per seat: family, role, live subagents of authorized cap, held rows, \
load verdict; not read here: launch caps, lands, dispatch rows, lane leases, walls";
pub const UNPLACED: &str = "(unplaced)";
pub(super) const LOAD_WORDS: [&str; 8] = ["OVERLOADED", "NEEDS WORK", "IDLE LANES", "OK", "STALLED", "PARKED", ANSWERS, "UNKNOWN"];
/// The load of a seat at a rest for pace: no work, but it answers asks.
pub(super) const ANSWERS: &str = "ANSWERS ONLY";
pub(super) const HIDDEN: [&str; 7] = ["gone", "crashed", "retired", "archived", "unattended", "asleep", "saved only"];
pub(super) const SEAT_COL: usize = 24;
pub(super) const SOURCE_COL: usize = 34;
pub(crate) const SHARED: &str = "shared";
/// The ceiling of a seat the ceilings were not read for: a down or retired seat `--all` lists shares no pool's lanes.
pub(super) const CEILING_GONE: &str = "the seat is down or retired: it shares no pool's lanes";

/// Why a seat the ceilings leave out has none, by its own verdict word: a seat at rest is not down or retired, and a seat
/// whose state did not read is not known to be.
pub(super) fn no_ceiling(word: Option<&str>) -> String {
    match word.map(|w| w.trim().to_lowercase()).as_deref() {
        Some("asleep" | "paused") => "the seat is at rest: it takes no lanes until it is woken".into(),
        Some("saved only" | "crashed") => "the seat is down: it takes no lanes until it is woken".into(),
        Some("gone" | "retired" | "archived") => CEILING_GONE.into(),
        None | Some("" | "unknown") => "what the seat is doing did not read, so its share of the pool's lanes is not known".into(),
        Some(_) => format!("the seat reads {}: it shares no pool's lanes", fleetd_seats::state::shown(word.unwrap_or_default().trim())),
    }
}
pub(super) const BEACON_UNREAD: &str = "beacon unread: the beacon verdict did not read, and the seat-reachability column owes this seat's";
pub(super) const NOT_BOUND: &str = "not bound on this front";
#[cfg(test)]
mod budget_fresh_tests;
#[cfg(test)]
mod no_ceiling_tests;
#[cfg(test)]
mod used_as_tests;
#[cfg(test)]
mod waits_for_you_tests;
#[cfg(test)]
mod wave3_hardening_tests;

pub use crate::board_budget::Shape;
pub use crate::board_budget::Budget;
pub use crate::board_budget::BOARD_BUDGET_S;
pub use crate::board_budget::BOARD_FRESH_S;
pub use crate::board_budget::Bounded;
pub(crate) use crate::board_budget::Stage;

pub(super) use crate::board_build::board;

pub(super) use crate::board_hookless::hookless_running;
pub(super) use crate::board_hookless::assistant_call;
#[cfg(test)]
pub(super) use crate::board_hookless::hookless_claims;

pub(super) use crate::board_lines::totals;
pub(super) use crate::board_lines::priorities;
pub(super) use crate::board_lines::py;
pub(super) use crate::board_lines::py_or;
pub(super) use crate::board_lines::n;
pub(crate) use crate::board_lines::seat_name;
pub(super) use crate::board_lines::key429_read;
pub(super) use crate::board_lines::go_limits_read;
pub(super) use crate::board_lines::lines;
pub(super) use crate::board_lines::exemptions_of;

pub(crate) use crate::board_load::open_status;
pub use crate::board_load::Thresholds;
pub use crate::board_load::thresholds;
pub use crate::board_load::bursts;
pub use crate::board_load::burst_thresholds;
pub use crate::board_load::LoadPosture;
pub use crate::board_load::posture_of;
pub use crate::board_load::load_posture;
pub use crate::board_load::UsedAs;
pub use crate::board_load::Strength;
pub use crate::board_load::StrengthFacts;
pub use crate::board_load::used_as_of;
pub use crate::board_load::load_verdict;
pub(crate) use crate::board_load::could_start;
pub(crate) use crate::board_load::handoff_rows;
pub(crate) use crate::board_load::load_verdict_ready;
pub use crate::board_load::finish_first;

pub(super) use crate::board_pools::Door;
pub(super) use crate::board_pools::door_of;
pub(super) use crate::board_pools::step_anchor;
pub(super) use crate::board_pools::persist_step;
pub(super) use crate::board_pools::no_proxy;
pub(super) use crate::board_pools::family_rows;
pub(super) use crate::board_pools::go_usage;
#[cfg(test)]
pub(crate) use crate::board_pools::go_usage_json;
pub use crate::board_pools::cap_provenance;
pub(crate) use crate::board_pools::PoolPiece;
pub(crate) use crate::board_pools::pool_piece;
pub(crate) use crate::board_pools::proven_gone_of;
pub(crate) use crate::board_pools::shown;
pub(super) use crate::board_pools::project_label;
pub(super) use crate::board_pools::ProjectResolver;
pub(super) use crate::board_pools::klass;

pub use crate::board_serve::serve;
#[cfg(test)]
pub(super) use crate::board_serve::emit_board;
#[cfg(test)]
pub(super) use crate::board_serve::seat_lines;
pub(crate) use crate::board_serve::serve_held;

#[cfg(test)]
pub(super) use crate::board_startable::startable_rows;
pub(super) use crate::board_startable::startable_rows_for;
pub(crate) use crate::board_startable::StartablePass;
pub use crate::board_startable::startable;
pub(super) use crate::board_startable::width_ready_statuses;
pub(crate) use crate::board_startable::Begin;
pub(crate) use crate::board_startable::Held;
pub(crate) use crate::board_startable::HeldCounts;
pub(super) use crate::board_startable::startable_mask;
pub(super) use crate::board_startable::starter_ready;
pub use crate::board_startable::ReadyRows;
pub(super) use crate::board_startable::rest_hold;
pub(super) use crate::board_startable::free_places;

