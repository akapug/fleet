

pub(super) use crate::rooms::g;
pub(super) use crate::settings::Settings;
pub(super) use fleetd_bones::clock::{Body, Ctx, Outcome};
pub(super) use serde_json::{json, Map, Value};
pub(super) use std::collections::{BTreeMap, BTreeSet};
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::sync::{Arc, Mutex};
pub(super) use std::time::Duration;


pub const PASS_ID: &str = "timer:kernel:tick:plan-lead-tick";

pub const PASS_DOC: &str = "the lead's hourly row: up to 5 (free seat, waiting row) pairs, the seats' helper places, each pool's room and pace, and the custody proposals awaiting apply, told per project group — runnext.tick_seat or the plan project's lead for its own group, each other project's lead for its own — at most one such row an hour; a seat is named in a pair only once a place of it has stood empty for 30 minutes beside a ready row, and a lead is also told of an always-on seat that has had free places and no row for an hour; a brief owed is told to who owes it; with none of these it says nothing. Beside it, one row a day to the own lead of a project whose own account is about to lose its week, and one to the plan project's lead when none of it was used";


pub type Pull = Arc<dyn Fn(usize) -> Value + Send + Sync>;

pub type Digest = Arc<dyn Fn() -> Value + Send + Sync>;

pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;


pub type Forgotten = Arc<dyn Fn(&str) -> Result<bool, String> + Send + Sync>;

/// Duty 8's held rows the tick matches (the board's own `select` over `capacity.held_statuses`).
pub type Rows = crate::board::TaskReader;

/// The seats' room rows (`reading::shared_read`'s `seats_room`): each fresh free-slots memo's running helpers, free
/// places, cap and duty 2's liveness word — what the seats really run, at `now`.
pub type Seats = Arc<dyn Fn(f64) -> Value + Send + Sync>;


#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cited {
    pub at: String,
    pub present: BTreeSet<String>,
}

/// One read of a project's trunk for every path its offered rows cite, or why it did not read. No project named: the
/// plan project's, the measured checkout.
pub type Trunk = Arc<dyn Fn(Option<&str>, &[String]) -> Result<Cited, String> + Send + Sync>;


pub type Carried = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;


/// What one seat's carried-row read answered: the rows its living helpers carry, or why the list did not read.
pub enum CarriedRead {
    Rows(BTreeSet<String>),
    Unread(String),
}


pub type CarriedMap = BTreeMap<String, CarriedRead>;


/// The other duties' reads and the delivery the row uses.
#[derive(Clone, Default)]
pub struct Reads {
    pub pull: Option<Pull>,
    pub digest: Option<Digest>,
    pub lead_of: Option<LeadOf>,
    pub tell: Option<crate::agentcost::Tell>,
    pub rows: Option<Rows>,
    pub seats: Option<Seats>,
    /// The measured checkout's trunk, read for the paths offered rows cite; unbound, no row is judged stale.
    pub trunk: Option<Trunk>,
    /// Lane-fill's reading of one seat, and the handoff door: what moves a ready row to a seat with room (crate::rowmove).
    pub fill: Option<fleetd_tasks::resident::lanefill::Read>,
    pub hand: Option<crate::rowmove::Hand>,
    pub makers: Option<crate::board::MakerReader>,
    pub full_rows: Option<crate::board::FullRowReader>,
    pub lands: Option<crate::board::LandsReader>,
    pub carried: Option<Carried>,
    pub forgotten: Option<Forgotten>,
}


/// One seat's room row as `seats_room.seats` carries it (crate::reading `seat_row`): the fresh free-slots memo's own
/// report — its running helpers, the places it has free (cap − running), its cap, and duty 2's liveness word.
#[derive(Clone, Debug, Default)]
pub struct SeatRoom {
    pub name: String,
    pub project: Option<String>,
    /// Free helper places: the seat's own memo's, which the tick bounds as the board does; None when the memo's cap did not
    /// read — an uncapped seat's free places are unread, never a guessed count.
    pub room: Option<i64>,
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine; None where the memo does not say.
    pub parked: Option<i64>,
    /// The seat's effective cap as the memo wrote it (None: uncapped).
    pub cap: Option<i64>,
    /// Duty 2's verdict as `live_of` judged it: Some(true) only for a seat that can take work.
    pub live: Option<bool>,
    /// The seat's family as its memo wrote it (None: unread); tier-fill matches it against the teammate families.
    pub family: Option<String>,
    /// Its role takes no offers (`seats.role_traits` `offers:off`, the one resolver): it is never paired (a lead's own place
    /// count always reads free), and its places still count.
    pub no_offers: bool,
    pub posture: crate::board::LoadPosture,
}


/// One pair the tick names: the free seat, the waiting row, and why this seat.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub seat: String,
    pub project: Option<String>,
    pub id: String,
    pub title: String,
    pub why: String,
    /// The repo paths the row cites ([`cited_paths`]), empty when it cites none.
    pub cites: Vec<String>,
}


#[derive(Clone, Debug, PartialEq)]
pub struct LookPair {
    pub seat: String,
    pub project: Option<String>,
    pub id: String,
    pub closer: String,
    pub claimed_seen: String,
    pub command: Option<String>,
    pub event: Option<String>,
    pub proposal: bool,
}


/// What one fire pairs: the (seat, row) picks up to the bound and the overloaded holders the row names for hand-off —
/// each as (the seat's project, the line) so the hand-off lands in that project's own row. The helpers line is per
/// group and computed at compose time over that group's own seats.
#[derive(Default)]
pub struct Match {
    pub pairs: Vec<Pair>,
    pub look_pairs: Vec<LookPair>,
    pub handoffs: Vec<(Option<String>, String)>,
    /// Looks no seat not yet asked has a free place for this pass; which of them the lead hears of is [`Tick`]'s word.
    pub nobody_free: BTreeSet<String>,
}


pub struct Group {
    /// The row's kind: a direct row's delivery key carries it (`look`, `brief`), a group's row is `tick`.
    pub what: &'static str,
    pub project: Option<String>,
    /// When set, deliver this DM directly to this seat (e.g. paired looks to `pair.seat`) instead of a project lead.
    pub direct_seat: Option<String>,
    pub row: String,
    /// The row ids / markers this group names: kept as offered/delivered ONLY once its DM goes out.
    pub ids: Vec<String>,
}


pub(crate) fn owner(row: &Value) -> Option<&str> {
    row.as_object().and_then(|m| {
        let o = fleetd_tasks::record::owner_of(m);
        (!o.is_empty()).then_some(o)
    })
}


/// The status a row is offered by: `record::work_status`, as the board's ready test and the placement door read it.
/// A native record's clock (`active`, `late`) folds to `in_progress` but is no seat at work.
pub(crate) fn work_status(row: &Value) -> Option<&str> {
    row.as_object().and_then(fleetd_tasks::record::work_status)
}


pub(crate) fn row_id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default().trim()
}


pub use fleetd_tasks::commitproof::{cited_paths, strings_of};

#[cfg(test)]
mod hardening_w3_tests;

pub(super) use crate::planlead_state::seat_rooms;
pub(super) use crate::planlead_state::row_title;
pub(super) use crate::planlead_state::num;
pub(super) use crate::planlead_state::LookTry;
pub(super) use crate::planlead_state::OwnTold;
pub(super) use crate::planlead_state::Kept;
pub(super) use crate::planlead_state::read_state;
pub(super) use crate::planlead_state::write_state;

pub use crate::planlead_match::match_pairs;
pub use crate::planlead_match::match_pairs_with_looks;
#[cfg(test)]
pub(super) use crate::planlead_match::extract_look_info;
pub(super) use crate::planlead_match::look_knobs;
pub(super) use crate::planlead_match::look_waits;
pub(super) use crate::planlead_match::match_pairs_with_looks_and_tries;
pub(super) use crate::planlead_match::now_named;

pub(super) use crate::planlead_starved::teammate_families;
pub(super) use crate::planlead_state::MorningNote;
pub(super) use crate::planlead_starved::always_on;
pub(super) use crate::planlead_starved::held_off;
pub(super) use crate::planlead_starved::PlaceBounds;
pub(super) use crate::planlead_starved::places;
pub(super) use crate::planlead_starved::Starved;

pub use crate::planlead_tail::present_in;
pub use crate::planlead_tail::read_trunk;
pub(super) use crate::planlead_tail::helpers_line;
pub use crate::planlead_tail::tail;

pub(super) use crate::planlead_rows::SECS_PER_HOUR;
pub(crate) use crate::planlead_rows::offer_key;
pub(super) use crate::planlead_rows::CloseAsk;
pub(super) use crate::planlead_rows::close_asks;
pub(super) use crate::planlead_rows::GroupLines;
pub(super) use crate::planlead_rows::STARVED_ID;
pub(super) use crate::planlead_rows::ROW_ID;
pub(super) use crate::planlead_rows::READY;
pub(super) use crate::planlead_rows::MOVED_ID;
pub(super) use crate::planlead_rows::FINISHED_ROW_MIN;
pub(super) use crate::planlead_rows::FINISHED_ROW_NAMES;
pub(super) use crate::planlead_rows::no_work_now;
pub(super) use crate::planlead_rows::live_freed_look;
pub(super) use crate::planlead_rows::BRIEF_ID;
pub(super) use crate::planlead_rows::LOOK_SENT_ID;
pub(super) use crate::planlead_rows::LOOK_ESCALATED_ID;

pub use crate::planlead_tick::dry_moves;
pub use crate::planlead_tick::Tick;

