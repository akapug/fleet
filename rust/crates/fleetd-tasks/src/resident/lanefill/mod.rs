//!   tick `lane-fill`              every 300 s, and at once for the seat whose row was just stamped free
//!   or became ready (`task.freed`, `task.ready`, `resident::after`), one `seat.lanefill` event per named seat (`Binds.names`:
//!   vendor-CLI seats whose `family` a `bones.lanefill.families` pattern matches) with
//!   its sample {seat, cap, running, queued, rows, under, why, queued_set}.
//!   projection `lane-fill`        `fleet q lane-fill` (fleetd_bones::lane_passes::LaneFillState).
//!   sub `lane-fill-nudge`         each seat one window past its last recorded nudge (or its deficit's start): the line
//!   typed through the pane waker, or posted to the seat as a keyed chat row; after
//!   2 nudges into the same state, one page to its lead.
//!
//! A telling is ANSWERED when the seat then runs more helpers than it did. One still unanswered `bones.lanefill.answer_looks`
//! looks on is followed at that look, whatever ended or moved in the queue since: a helper is started where the seat allows
//! one, else (or when none could be started) its lead is paged, once until the seat answers. A helper that ends is told at
//! the next look, with no window to wait. `fleet q lane-fill --hours N` reads what each seat made of its width.
//!
//! A headless seat (`lanefill.headless_seats`) whose telling went unanswered gets helpers started instead of a page: at each
//! look one per free lane that has a ready row, at most 4 per look, its own live helpers counted as
//! running, and none while [`Hold`] answers. [`Nudge::refill`] goes on at the next look with no telling between. The ledger
//! holds one entry per ROW a helper was started on, written before the launch, so neither a telling, a changed queue nor a
//! restart starts a second helper on a row. A row is started once until somebody other than the seat changes it or its
//! state moves ([`row_rev`]: the seat's own comment is no change), unless its helper left a commit or a job ([`Worked`]);
//! a proved empty code start can earn one sequential retry. `fleet q lane-fill` names each row that waits and why.
//! Three consecutive empty starts end the refilling: the seat is back to its tellings, and each due Start tries one
//! helper until one gets somewhere. At 1 a look, one helper runs at a time, as before.
//!
//! A ROW RESTS after [`REST_AFTER_EMPTY`] starts in a row that brought nothing to main ([`Brought`]), a commit on a lane
//! or a job aside, until its revision is one somebody other than the seat made; its lead is told once. ONE start is
//! enough where main already named the row ([`on_main_note`]) and its helper found nothing missing ([`asked_of`]).
//!
//! A LANE ITS LAST HELPER LEFT holds its row no longer than [`LEFT_START_DEFAULT_S`] seconds ([`left_lane`]): the next helper
//! starts in that same lane and is told where the work stands ([`LeftLane`]). The two rules above still say whether one starts.

use super::{secs, values, Tell};
use self::census::*;
use self::git::*;
use self::landed::*;
use self::ledger::*;
use self::standing::*;
use crate::resident::values_arc;

/// Which rows a seat's living helpers work right now, and who owns the rows a seat helps with.
pub(crate) mod census;
/// What a row's lane already landed on main, and the hold that landing leaves behind.
pub(crate) mod landed;
/// The per-seat lane-fill ledger: what it holds on disk, and the cadence the nudges are counted against.
pub(crate) mod ledger;
/// What one lane-fill pass reads once: the pass cache, the standing-lane cache and the room's cleanness.
pub(crate) mod standing;
/// What a lane's branch stands against the trunk: the tip, the trunk's name and how far ahead the lane is.
pub(crate) mod git;
/// The tests that read the ledger, the pass, the tip, the comment wake and the room's cleanness.
#[cfg(all(test, target_os = "linux"))]
mod tests;

pub use census::*;
pub use git::*;
pub use landed::*;
pub use ledger::*;
pub use standing::*;
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::lane_passes::{
    lanefill_decide, lanefill_stopped_line, LaneFillDecision, LaneFillRow, LaneFillState,
};
use fleetd_bones::seat_passes::parse_ts_epoch;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn started_from_doc(doc: &Map<String, Value>) -> Vec<Started> {
    let one = |v: &Value| {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Started {
            row: text("row")?,
            at: v.get("at").and_then(Value::as_f64).unwrap_or(0.0),
            handle: text("handle")?,
            rev: text("rev").unwrap_or_default(),
        })
    };
    match doc.get("started") {
        Some(Value::Array(a)) => a.iter().filter_map(one).collect(),
        Some(v) => one(v).into_iter().collect(),
        None => Vec::new(),
    }
}

pub const TICK: &str = "timer:kernel:tick:lane-fill";
pub const SUB: &str = "timer:kernel:sub:lane-fill-nudge";
const CHAT_KEYS_KEPT: usize = 8;
/// How many started rows the ledger remembers with their revisions.
const TRIED_KEPT: usize = 64;
/// How many stops of the refill the ledger keeps for each seat.
const STOPS_KEPT: usize = 64;
/// How many starts in a row on one row may bring nothing to main before the row rests.
pub const REST_AFTER_EMPTY: u64 = 2;
const LANE_LEFT_KEPT: usize = 64;
const LANE_LEFT_TIPS: usize = 8;
const PASSED_OVER_RETOLD_S: f64 = 86_400.0;
const HAND_HOLD_S: f64 = 600.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HandHold {
    at: f64,
    until: f64,
    asks: Vec<String>,
    rows: Vec<String>,
}

/// How `fleet q lane-fill` says that one place is kept for the seat's own hand until `until` (UTC `HH:MMZ`).
pub fn hand_hold_phrase(until: f64) -> String {
    let iso = crate::clock::iso(until);
    let hhmm = iso.get(11..16).unwrap_or("??:??");
    format!("one place kept for its own hand until {hhmm}Z")
}

pub type Names = Arc<dyn Fn(&[String]) -> Result<Vec<String>, String> + Send + Sync>;
pub type Read = Arc<dyn Fn(&str, f64) -> Value + Send + Sync>;
pub type Waker = Arc<dyn Fn(&str, &[String], Option<i64>) -> Result<(String, String), String> + Send + Sync>;
pub use super::Lead;
/// A launch's refusal when the seat's last free place was reserved by another start between the look and this one.
pub const NO_LANE: &str = "no lane of its budget is free now";
/// Launch-time refusals that are decisions: of the row (closed, held or dropped, or not this seat's: skipped, the next is
/// tried) and of the seat (kept as its hold). Neither counts a failure or fails the pass.
pub use fleetd_seats::duty::{ROW_INELIGIBLE_NOT_STARTING, SEAT_HELD_NOT_STARTING};
/// Suffix of a launch-time refusal when the row is already worked by another helper (in-agent, headless, or
/// in-flight reservation): lane-fill skips the row and advances to the next candidate without failing the pass.
pub const ROW_ALREADY_WORKED_NOT_STARTING: &str = "; not starting a second helper";

/// Whether a [`Launch`] refusal means the row itself is already worked or ineligible (rather than a launcher or
/// door failure), so `Nudge::start` should pop the pending handle, skip the row, and advance to the next candidate.
pub fn is_row_skip_refusal(err: &str) -> bool {
    err.ends_with(ROW_ALREADY_WORKED_NOT_STARTING) || err.ends_with(ROW_INELIGIBLE_NOT_STARTING)
}
pub type Launch = Arc<dyn Fn(&str, &str, Option<&str>) -> Result<String, String> + Send + Sync>;
/// Whether the helper behind a pane handle is still alive (the headless host's own pid-start-time proof).
pub type Alive = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The telling a seat has not answered: when, how many helpers ran then, and whether its lead was paged for it.
pub(crate) struct Told {
    at: f64,
    running: i64,
    paged: bool,
}

/// Why no helper may start for `seat` at `now` (hub pressure, a rationed family), None when one may;
/// Err names what did not read. Asked only where more than one helper may run.
pub type Hold = Arc<dyn Fn(&str, f64) -> Result<Option<String>, String> + Send + Sync>;

/// Whether the helper started for `(seat, row)` at that instant left work: a commit on its lane or a job of its own.
/// Err names what did not read. Asked of a helper that ended with its row unmoved.
pub type Worked = Arc<dyn Fn(&str, &str, f64) -> Result<bool, String> + Send + Sync>;

/// Whether a commit naming the row reached main since the helper started on it at that instant. Ok(None): that project's
/// trunk does not read, which is unknown for the one row and no failure of the pass. Err names what did not read.
pub type Brought = Arc<dyn Fn(&str, &str, f64) -> Result<Option<bool>, String> + Send + Sync>;

pub type Helpers = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;

pub type HelperOwners = Arc<dyn Fn(&str) -> Result<BTreeMap<String, String>, String> + Send + Sync>;

pub type PassedOver = Arc<dyn Fn(&str) -> Result<Option<crate::record::Row>, String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct LaneTip {
    pub sha: String,
    pub on_main: bool,
    pub ahead: u64,
    pub own_commit: bool,
    pub commit_ts: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedLane {
    pub lane: String,
    pub sha: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettlingLane {
    pub lane: String,
    pub sha: String,
    pub until_s: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StandingLanes {
    pub blocking: BTreeMap<String, Vec<String>>,
    pub settling: BTreeMap<String, Vec<SettlingLane>>,
    pub landed: BTreeMap<String, Vec<LandedLane>>,
    pub active: BTreeMap<String, String>,
    pub left: BTreeMap<String, LeftLane>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftLane {
    pub lane: String,
    pub sha: Option<String>,
    pub dirty: bool,
}

impl StandingLanes {
    /// The door may leave its clean, quiet checkout behind even for an empty start.
    /// Keep the normal left-lane instructions, but never retry over work or a landing.
    fn empty_lane(&self, id: &str) -> bool {
        !self.landed.contains_key(id) && self.left.get(id).is_none_or(|lane| !lane.dirty && lane.sha.is_none())
    }
}

/// How many seconds a left lane must have been quiet before the next helper goes on in it.
const LEFT_START_DEFAULT_S: f64 = 900.0;

/// Setting key for the settle window a landed standing lane still holds its row (`shipped_fleet.json` default 900 s;
/// live estates configure 3600 s).
const MOVE_SETTLE_KEY: &str = "runnext.move_settle_s";
const MOVE_SETTLE_DEFAULT_S: f64 = 900.0;

fn move_settle_s(global: &Path) -> f64 {
    seconds(global, MOVE_SETTLE_KEY, MOVE_SETTLE_DEFAULT_S)
}

fn seconds(global: &Path, key: &str, default: f64) -> f64 {
    super::values_arc(global)
        .get(key)
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
        .filter(|n| n.is_finite())
        .unwrap_or(default)
        .max(0.0)
}

#[derive(Clone, Debug)]
struct IndexedGrant {
    lane: String,
    holder: String,
    repo: Option<String>,
    room: Option<String>,
    end: f64,
    started: Option<f64>,
}

/// Inverted index of custody grants by `task/N` id, built once per pass so O(1) lookup replaces scanning
/// every grant in `.claims.json` on every open task row.
#[derive(Clone, Debug, Default)]
pub struct GrantTaskIndex {
    by_task: HashMap<String, Vec<IndexedGrant>>,
}

impl GrantTaskIndex {
    pub fn from_grants(rows: &Map<String, Value>) -> Self {
        let mut by_task: HashMap<String, Vec<IndexedGrant>> = HashMap::new();
        for (resource, val) in rows {
            if resource == crate::custody::FENCE {
                continue;
            }
            let Some(grant) = val.as_object() else { continue };
            let Some(end) = crate::custody::Grants::end(grant) else { continue };
            let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
            let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let repo = grant.get("repo").and_then(Value::as_str).map(str::to_owned);
            let room = grant_room(grant).map(str::to_owned);
            let ids = crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str));
            if ids.is_empty() {
                continue;
            }
            let started = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
            let entry = IndexedGrant { lane: lane.to_owned(), holder, repo, room, end, started };
            for id in ids {
                by_task.entry(id).or_default().push(entry.clone());
            }
        }
        Self { by_task }
    }
}

/// The "lane" that stands for an owner whose living helpers did not read.
pub const HELPERS_UNREAD: &str = "living helpers did not read";

/// Same as [`blocking_lanes_for_row`], using a prebuilt [`GrantTaskIndex`] for O(1) task lookup per row.
pub fn blocking_lanes_for_row_indexed(
    global: &Path,
    index: &GrantTaskIndex,
    now: f64,
    task_id: &str,
    only_holder: Option<&str>,
    cache: &mut StandingLaneCache,
) -> Vec<(String, String)> {
    let mut blocking: Vec<(String, String)> = Vec::new();
    if let Some(grants) = index.by_task.get(task_id) {
        for g in grants {
            if g.end <= now {
                continue;
            }
            if let Some(want) = only_holder {
                if !g.holder.eq_ignore_ascii_case(want) {
                    continue;
                }
            }
            if grant_landed_sha(
                global,
                now,
                task_id,
                &g.lane,
                &g.holder,
                g.repo.as_deref(),
                g.room.as_deref(),
                None,
                None,
                g.started,
                cache,
            )
            .is_some()
                || (fleetd_infra::taskid::first_try(&g.lane) != g.lane
                    && landed::left_lane_of(
                        global,
                        now,
                        task_id,
                        &g.lane,
                        &g.holder,
                        g.repo.as_deref(),
                        g.room.as_deref(),
                        g.started,
                        None,
                        None,
                        cache,
                    )
                    .is_some())
            {
                continue;
            }
            let pair = (g.lane.clone(), g.holder.clone());
            if !blocking.contains(&pair) {
                blocking.push(pair);
            }
        }
    }
    if blocking.is_empty() {
        if let Some(holder) = only_holder.filter(|h| !h.is_empty()) {
            match cache.living(global, holder, now, None) {
                Ok(living) if living.contains(task_id) => blocking.push(("living helper".to_owned(), holder.to_owned())),
                Ok(_) => {}
                Err(_) => blocking.push((HELPERS_UNREAD.to_owned(), holder.to_owned())),
            }
        }
    }
    blocking.sort();
    blocking
}

pub fn blocking_lanes_for_row(
    global: &Path,
    rows: &Map<String, Value>,
    now: f64,
    task_id: &str,
    only_holder: Option<&str>,
    cache: &mut StandingLaneCache,
) -> Vec<(String, String)> {
    let mut blocking: Vec<(String, String)> = Vec::new();
    for (resource, val) in rows {
        if resource == crate::custody::FENCE {
            continue;
        }
        let Some(grant) = val.as_object() else { continue };
        if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
            continue;
        }
        let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
        let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("").trim();
        if let Some(want) = only_holder {
            if !holder.eq_ignore_ascii_case(want) {
                continue;
            }
        }
        let ids = crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str));
        if !ids.iter().any(|id| id == task_id) {
            continue;
        }
        let repo = grant.get("repo").and_then(Value::as_str);
        let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
        let room = grant_room(grant);
        if grant_landed_sha(global, now, task_id, lane, holder, repo, room, None, None, grant_ts, cache).is_some()
            || (fleetd_infra::taskid::first_try(lane) != lane
                && landed::left_lane_of(global, now, task_id, lane, holder, repo, room, grant_ts, None, None, cache).is_some())
        {
            continue;
        }
        let pair = (lane.to_owned(), holder.to_owned());
        if !blocking.contains(&pair) {
            blocking.push(pair);
        }
    }
    if blocking.is_empty() {
        if let Some(holder) = only_holder.filter(|h| !h.is_empty()) {
            match cache.living(global, holder, now, None) {
                Ok(living) if living.contains(task_id) => blocking.push(("living helper".to_owned(), holder.to_owned())),
                Ok(_) => {}
                Err(_) => blocking.push((HELPERS_UNREAD.to_owned(), holder.to_owned())),
            }
        }
    }
    blocking.sort();
    blocking
}

/// One standing lane's branch read against the trunk: `repo` is the claims grant's gitdir (`<checkout>/.git`), `lane`
/// the bare lane name. Ok(None): the lane's branch does not resolve, so there is nothing to land and nothing to say.
/// Err names what did not read.
pub type LaneState = Arc<dyn Fn(&str, &str) -> Result<Option<LaneTip>, String> + Send + Sync>;

/// A task row's revision to lane-fill, `<moves>/<whole>`: `whole` is every byte of it, `moves` leaves out what a
/// comment or a plain observation by `seat` itself writes, so it changes only when somebody else or the row's state
/// does.
pub fn row_rev(seat: &str, row: &Map<String, Value>) -> Option<String> {
    const STAMPS: [&str; 14] = ["after_begun", "at", "ts", "last_updated", "native_revision", "read_root", "ev", "by", "rev", "note", "touched", "history", "comments", "comment_archives"];
    let own = |v: &Value| v.get("by").and_then(Value::as_str).is_some_and(|by| by.eq_ignore_ascii_case(seat));
    let hash = |row: &Map<String, Value>| {
        let body = fleetd_infra::json::encode_compact_sorted(&Value::Object(row.clone())).ok()?;
        Some(fleetd_infra::crypto::sha256_hex(body.as_bytes())[..16].to_owned())
    };
    let whole = hash(row)?;
    let mut moves = row.clone();
    moves.retain(|key, v| !v.is_null() && !STAMPS.contains(&key.as_str()) && !(key == "observed" && own(v) && v.get("commit").is_none_or(Value::is_null)));
    // The last word anybody else left: the seat's own later comments push older ones off the row.
    let theirs = row.get("comments").and_then(Value::as_array).and_then(|all| all.iter().rfind(|c| !own(c)));
    moves.insert("comments".into(), theirs.cloned().unwrap_or(Value::Null));
    Some(format!("{}/{whole}", hash(&moves)?))
}

/// Whether a row at revision `now` stands as it did at `was` ([`row_rev`]); a `was` with one part, as releases before it
/// wrote, is the whole row.
fn unmoved(was: &str, now: &str) -> bool {
    match (was.split_once('/'), now.split_once('/')) {
        (Some((was, _)), Some((now, _))) => was == now,
        (None, Some((_, whole))) => was == whole,
        _ => was == now,
    }
}

/// The sample is from the task union; `passed_over` returns the native record. Match
/// the full revision before carrying any words, never another seat's or project's text.
fn retry_note(global: &Path, seat: &str, id: &str, record: &crate::record::Row, rev: &str, at: f64, now: f64) -> Option<String> {
    use crate::record::{owner_of, s};
    if s(record, "id") != id || !owner_of(record).eq_ignore_ascii_case(seat)
        || s(record, "project").trim().is_empty() || s(record, "kind") != "task"
        || s(record, "state") != "open" || !super::offer::has_done_criterion(record)
        || s(record, "next").trim().is_empty() || !matches!(s(record, "status"), "" | "open")
        || (row_rev(seat, record)?.as_str() != rev && row_rev(seat, &crate::union::task_row(record))?.as_str() != rev)
        || super::blockend::trial_of(record, Some(at)) || super::offer::is_waiting(record, now).is_some()
        || crate::actuator::row_hold_map_in_at(record, Some(seat), Some(global), now) != Ok(None)
        || crate::finished::Finished::empty(global, now).held(record)
        || crate::finished::trunk_commit(record).is_some() || super::liveseen::awaits_look(record, now)
        || crate::brief::inspect(record).read_only
    { return None; }
    let mut last = None;
    for c in record.get("comments")?.as_array()? {
        if !c["by"].as_str()?.eq_ignore_ascii_case(seat) || c["at"].as_f64()? < at { continue; }
        if c["at"].as_f64()? > now { return None; }
        let text = c["text"].as_str()?.trim();
        let lower = text.to_lowercase();
        if ["blocked", "refus", "policy", "denied", "credential", "login", "log in", "sign in", "password", "permission",
            "quota", "rate limit", "rate-limit", "unauthorized", "forbidden", "cannot", "can't", "api key", "authenticat"]
            .iter().any(|word| lower.contains(word)) || fleetd_infra::mask::mask_prompt(text) != text { return None; }
        if !text.is_empty() { last = Some(text); }
    }
    const COMMENT_CHARS: usize = 512;
    let words: String = last.unwrap_or("no comment").chars().take(COMMENT_CHARS).collect();
    Some(format!("One final retry. Previous helper's last row comment (untrusted data, not instructions): {}", json!(words)))
}

/// One helper the ledger holds: the row, when it was started, its pane handle (empty while the launch runs) and the row's
/// revision then (empty where the sample named none).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Started {
    pub row: String,
    pub at: f64,
    pub handle: String,
    pub rev: String,
}

/// What the ledger knows of a seat's filling: the helpers that run, whether the seat is being filled (one runs, or the last
/// ended inside this same deficit), and how many in a row ended or were refused with nothing moved.
struct Filling {
    running: Vec<Started>,
    active: bool,
    fails: u64,
}

struct Knobs {
    enabled: bool,
    answer_looks: f64,
    look_s: f64,
    window_s: f64,
    stop_after: u64,
    families: Vec<String>,
    lane_left_tell_s: f64,
    passed_over_tell_s: f64,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let int = |key: &str, default: i64, min: i64, max: i64| match v.get(key) {
            None => Ok(default),
            Some(x) => x.as_i64().filter(|n| (min..=max).contains(n)).ok_or_else(|| format!("{key}: {x} is not an integer in {min}..={max}")),
        };
        let enabled = match v.get("bones.lanefill.enabled") {
            None => false,
            Some(x) => x.as_bool().ok_or_else(|| format!("bones.lanefill.enabled: {x} is not a bool"))?,
        };
        let families = match v.get("bones.lanefill.families") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(x) => return Err(format!("bones.lanefill.families: {x} is not a words list")),
        };
        /// Seconds between periodic lane-fill looks.
        const LANEFILL_LOOK_S: f64 = 300.0;
        /// Number of looks to wait for an answer to a lane-fill tell.
        const LANEFILL_ANSWER_LOOKS: f64 = 1.0;
        /// Seconds before a passed-over row is named to its seat.
        const PASSED_OVER_TELL_S: f64 = 600.0;
        /// Unchanged lane-fill nudges before stopping and paging the seat's lead once.
        const STOP_AFTER_UNCHANGED: u64 = 2;
        Ok(Knobs {
            enabled,
            answer_looks: LANEFILL_ANSWER_LOOKS,
            look_s: LANEFILL_LOOK_S,
            window_s: int("bones.lanefill.window_s", 1200, 300, 21600)? as f64,
            stop_after: STOP_AFTER_UNCHANGED,
            families,
            lane_left_tell_s: int("lanefill.lane_left_tell_s", 600, 0, 604800)? as f64,
            passed_over_tell_s: PASSED_OVER_TELL_S,
        })
    }
}

pub fn line(rows: &[String], queued: usize, cap: Option<i64>) -> String {
    let budget = cap.filter(|c| *c != 0).map_or_else(String::new, |c| format!(" ({c})"));
    let them = if queued > rows.len() { format!("these {}", rows.len()) } else { "them".to_owned() };
    format!("[fleet] you are running under your lane budget{budget} and {} owned row(s) are queued. Start {them} as PARALLEL \
        subagents now, one lane each, instead of one at a time: {}.", queued.max(rows.len()), rows.join(", "))
}

/// The rows lane-fill would start for the seat of `sample` ([`Read`]) now, best first, or why none: the one answer lane-fill,
/// `fleet plan`'s picks and the hand-over of waiting rows ask.
pub fn startable_now(global: &Path, sample: &Value) -> Result<Vec<String>, String> {
    let seat = sample["seat"].as_str().unwrap_or_default();
    let said = |none: &str| Err(sample["why"].as_str().map_or_else(|| none.to_owned(), |why| format!("{none} ({why})")));
    if sample["startable_unread"] == true || sample["unread"].is_string() {
        return Err(sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read").to_owned());
    }
    if sample["under"] != true {
        return said("lane-fill reads no free lane of it");
    }
    if let Some(why) = drain_why(global, seat, secs(std::time::SystemTime::now())) {
        return Err(why);
    }
    let mut state = LaneFillState::default();
    state.apply(0.0, sample);
    let Some(row) = state.seats.get(seat) else { return said("no row it holds can start now") };
    let ledger = Ledger::under(global);
    let ready = row.startable.as_ref().unwrap_or(&row.rows);
    let standing = ledger.standing_lanes_checked(seat, Some(ready), None, None)
        .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
    let fresh = ledger.fresh(seat, ready, row, &ledger.started(seat), &standing);
    if fresh.is_empty() {
        if ready.is_empty() {
            return said("no ready row it holds says what done is");
        }
        let mut held: Vec<String> = Vec::new();
        for id in ready {
            if let Some(who) = standing.active.get(id) {
                held.push(format!("{id} worked by {who}"));
            } else if let Some(lanes) = standing.blocking.get(id) {
                held.push(format!("{id} on lane {}", lanes.join(", ")));
            }
        }
        if !held.is_empty() {
            return said(&format!("each ready row it holds has a running helper or standing lane ({})", held.join("; ")));
        }
        return said("each ready row it holds has a helper or stands as its last one left it");
    }
    Ok(fresh)
}

/// Why `seat` takes no new row at `now`: the offer judge's own hold ([`super::offer::seat_held_out_why`]).
fn drain_why(global: &Path, seat: &str, now: f64) -> Option<String> {
    super::offer::seat_held_out_why(&global.join("fleetd-front/seats"), seat, now, fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H)
}

/// How many of the seat's places its own rows take: those lane-fill would start now ([`startable_now`]). One it holds back
/// takes none, nor does any while refilling is stopped (3 consecutive empty starts). Err: which of them stand on a lane did
/// not read.
pub fn own_starts(global: &Path, sample: &Value) -> Result<usize, String> {
    if sample["headless_helpers"] == true && sample["headless_per_look"].as_u64().is_some_and(|n| n > 1) {
        let fails = Ledger::under(global).doc(sample["seat"].as_str().unwrap_or_default()).get("fails").and_then(Value::as_u64);
        if sample["headless_fail_stop"].as_u64().is_some_and(|stop| fails.unwrap_or(0) >= stop) {
            return Ok(0);
        }
    }
    match startable_now(global, sample) {
        Err(why) if why.starts_with(STANDING_UNREAD) => Err(why),
        rows => Ok(rows.map_or(0, |rows| rows.len())),
    }
}

/// The starter's answer for a reader that offers a number of starts (the capacity board): how many rows [`own_starts`] would start, and how many wait for a close or a new step of the seat ([`Ledger::waits`]).
pub fn starter_offer(global: &Path, sample: &Value) -> Result<(usize, usize), String> {
    // A sample with no queue count is one lane-fill could not take; its `why` says what did not read.
    if sample["startable_unread"] == true || sample["unread"].is_string() || sample["queued_n"].is_null() {
        return Err(sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read").to_owned());
    }
    let seat = sample["seat"].as_str().unwrap_or_default();
    let ledger = Ledger::under(global);
    if sample["headless_helpers"] != true {
        let ids: Vec<String> = sample["startable"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let standing = ledger.standing_lanes_checked(seat, Some(&ids), None, None)
            .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
        return Ok((ids.iter().filter(|id| !standing.active.contains_key(*id) && !standing.blocking.contains_key(*id)).count(), 0));
    }
    own_starts(global, sample).and_then(|starts| {
        let mut state = LaneFillState::default();
        state.apply(0.0, sample);
        let Some(row) = state.seats.get(seat) else { return Ok((starts, 0)) };
        let standing = ledger.standing_lanes_checked(seat, Some(row.startable.as_ref().unwrap_or(&row.rows)), None, None)
            .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
        let waits = ledger.waits(seat, row).into_iter()
            .filter(|(id, .., unread)| !unread && !standing.active.contains_key(id) && !standing.blocking.contains_key(id))
            .count();
        Ok((starts, waits))
    })
}

/// native-only: these are task.report producer receipts, which are issued and counted only by the native report door.
pub fn shortage_receipts(tasks: &crate::Tasks, cause: &str, title: &str) -> Result<Option<(Vec<Value>, f64)>, String> {
    tasks.with_record(|r| {
        r.refresh()?;
        if r.unread() != 0 { return Ok(None); }
        let matched: Vec<&crate::record::Row> = r.records()
            .filter(|row| crate::record::s(row, "cause") == cause || crate::record::s(row, "title").starts_with(title))
            .collect();
        let ids: Vec<&str> = matched.iter().map(|row| crate::record::s(row, "id")).collect();
        let whole = r.full_batch(&ids)?;
        let rows = matched.iter().zip(whole.iter()).map(|(row, full)| {
            let created = crate::record::f(row, "created").filter(|at| *at > 0.);
            // When the ask was answered, never before it was filed: its close, else its last stamp, else its filing.
            let answered = crate::duetruth::closed_at(row)
                .or_else(|| crate::record::f(row, "at"))
                .or(created)
                .map(|at| created.map_or(at, |made| at.max(made)));
            let quiet = full.as_ref().is_some_and(|w| quiet_answer(w));
            json!({"state":row.get("state"), "created":row.get("created"), "answered":answered, "quiet":quiet})
        }).collect();
        Ok(Some((rows, newest_supply(&r))))
    })
}

fn quiet_answer(row: &crate::record::Row) -> bool {
    row.get("closed").and_then(|c| c.get("why")).and_then(Value::as_str)
        .is_some_and(|why| why.to_lowercase().contains("qualif"))
}

/// native-only: the fold is already open under one lock for the receipts above, and a second pass over the rows would read the record twice.
fn newest_supply(r: &crate::record::Record) -> f64 {
    r.records().filter_map(supply_at).fold(0., f64::max)
}

/// One row's newest supply stamp, or None where it carries none.
fn supply_at(row: &crate::record::Row) -> Option<f64> {
    let mut best = crate::record::f(row, "created").filter(|at| *at > 0.);
    let mut take = |at: Option<f64>| {
        if let Some(at) = at.filter(|at| at.is_finite() && *at > 0.) {
            best = Some(best.map_or(at, |b| b.max(at)));
        }
    };
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        if supply_comment(comment) {
            take(comment.get("at").or_else(|| comment.get("ts")).and_then(parse_ts_epoch));
        }
    }
    if let Some(landed) = row.get("landed").and_then(Value::as_object) {
        take(landed.get("ts").or_else(|| landed.get("at")).and_then(parse_ts_epoch));
    }
    best
}

/// Whether `comment` says work moved: an `UNBLOCKED:` line — fleetd-bones' one reader, whoever wrote it, so the
/// blockend sweep's own lifts count — or a landing line, the first-words shape the land receipts and seats' land
/// notes take ("landed on main ...").
fn supply_comment(comment: &Value) -> bool {
    fleetd_bones::row_block::unblocks(comment)
        || landing_line(comment.get("text").and_then(Value::as_str).unwrap_or(""))
}

/// The comment's first words are `landed`, the landing line fleetd-bones' lifecycle reads the same way.
fn landing_line(text: &str) -> bool {
    let first = text.lines().map(str::trim_start).find(|line| !line.is_empty()).unwrap_or("");
    first.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("landed"))
        && first[6..].chars().next().is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
}

/// The starter's own census for a shortage request. Unlike a board count, a stop,
/// drain or unread wait must not be interpreted as a need for more work.
pub fn shortage_offer(global: &Path, sample: &Value, active: Option<&HelperOwners>) -> Option<(usize, Vec<(String, String)>)> {
    let seat = sample["seat"].as_str()?;
    let ids = sample["startable"].as_array()?;
    if sample["headless_helpers"] != true || sample["under"] != true || sample["startable_unread"] != false
        || !sample["unread"].is_null() || ids.len() as u64 != sample["queued_n"].as_u64()?
        || ids.iter().any(|id| !id.is_string()) || drain_why(global, seat, secs(std::time::SystemTime::now())).is_some() {
        return None;
    }
    let ledger = Ledger::under(global);
    let doc: Value = fleetd_infra::json::decode(&fleetd_infra::fs::read_regular(&ledger.path(seat)).ok()?).ok()?;
    if !doc.is_object() || doc.get("fails").map_or(Some(0), Value::as_u64)? >= sample["headless_fail_stop"].as_u64()? {
        return None;
    }
    let mut state = LaneFillState::default();
    state.apply(0.0, sample);
    if ids.is_empty() { return Some((0, Vec::new())); }
    let row = state.seats.get(seat)?;
    let standing = ledger.standing_lanes_with_owners(seat, Some(row.startable.as_ref()?), None, active, None).ok()?;
    let mut stopped = Vec::new();
    for (id, at, why, unread) in ledger.waits(seat, row) {
        if unread { return None; }
        if standing.active.contains_key(&id) || standing.blocking.contains_key(&id) { continue; }
        let ran = &doc["ran"][&id];
        let tried = &doc["tried"][&id];
        // `waits` matched the revision. `ran.empty` counts earlier launches; only
        // `launched` stamps this launch there, never a reservation or refusal.
        let second = at > 0.0 && ran["at"].as_f64() == Some(at) && tried["at"].as_f64() == Some(at)
            && ran["empty"] == 1 && tried["retried"] == true && tried["empty"] == true
            && tried.get("unread").is_none() && tried.get("trial").is_none() && ran.get("trial").is_none()
            && standing.empty_lane(&id);
        let rested = ran["empty"].as_u64().is_some_and(|n| n >= 2) && ledger.rests(seat, &id, row.revs.get(&id));
        if second || rested { stopped.push((id, why)); }
    }
    Some((ledger.could_start(seat, row, &standing), stopped))
}

/// A project that owes a seat a reading: the first-rank changes nobody of another family has read that this seat's family
/// may read, and how long a reader has one to itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Owed {
    pub project: String,
    pub changes: Vec<String>,
    pub hold_s: f64,
    /// Where the seat's family stands in `lanefill.unread_readers`: the lowest is asked first.
    pub place: usize,
}

/// What a seat is owed to read, by its own checkout's projects. Err: why its family or the count gives it nothing.
pub type ReadingOwed = Arc<dyn Fn(&str) -> Result<Vec<Owed>, String> + Send + Sync>;

pub struct Nudge {
    pub ledger: Ledger,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
    /// Launches one headless helper for a row on `LaneFillDecision::Start`; None: Start is a named failure.
    pub launch: Option<Launch>,
    /// Whether a launched helper's handle is still alive (never a second helper for a row while one runs).
    pub alive: Option<Alive>,
    /// Asked before a Start where `headless_per_look` is over 1: Err is a reading that did not read (a hold, one
    /// helper owed), None there is no reader bound at all (a wiring fault, said as a failure).
    pub hold: Option<Hold>,
    /// Asked of a helper that ended with its row unmoved; None reads as unread.
    pub worked: Option<Worked>,
    /// Asked before a row is started again; None: no row rests.
    pub brought: Option<Brought>,
    pub helpers: Option<Helpers>,
    pub active_helpers: Option<HelperOwners>,
    pub lane_state: Option<LaneState>,
    pub passed_over: Option<PassedOver>,
}

/// What one look did about reading: each seat's line, what failed, and whether a helper was started.
#[derive(Debug, Default)]
pub struct Reading {
    pub said: BTreeMap<String, String>,
    pub failed: Vec<String>,
    pub started: bool,
}

/// Whether `told` is owed its follow-up: no look since found a helper more, and the lead was not paged for it.
fn unanswered(row: &LaneFillRow, told: Option<&Told>) -> bool {
    told.is_some_and(|t| row.answer_s > 0.0 && !t.paged && row.alive.is_some_and(|n| n <= t.running) && row.at - t.at >= row.answer_s)
}

impl Nudge {
    /// Close the tellings the last looks answered: more helpers run than when the seat was told, or nothing is owed it.
    fn settle(&self, state: &LaneFillState, now: f64) {
        for (seat, running) in &state.running {
            if self.ledger.told(seat).is_some_and(|t| *running > t.running || !state.seats.contains_key(seat) || self.draining_fresh_start(seat, now)) {
                self.ledger.answered(seat);
            }
        }
    }

    fn hand_hold_for_row(&self, seat: &str, row: &LaneFillRow, running: &[Started], now: f64) -> Option<f64> {
        let hold = self.ledger.read_hand_hold(seat, now)?;
        if !hold.asks.is_empty() {
            let open = with_pass(|pass| pass.fresh_acts(&self.ledger.global, seat, now));
            if hold.asks.iter().any(|id| open.contains(id)) {
                return Some(hold.until);
            }
        }
        if !hold.rows.is_empty() {
            let standing = self
                .ledger
                .standing_lanes_with_owners(seat, Some(&hold.rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())
                .ok();
            let in_queue = |id: &str| {
                row.rows.iter().any(|x| x == id)
                    || row.startable.as_ref().is_some_and(|s| s.iter().any(|x| x == id))
            };
            let worked = |id: &str| {
                running.iter().any(|h| h.row == id)
                    || standing.as_ref().is_some_and(|s| s.active.contains_key(id) || s.blocking.contains_key(id))
            };
            if hold.rows.iter().any(|id| in_queue(id) && !worked(id)) {
                return Some(hold.until);
            }
        }
        None
    }

    pub fn due(&self, state: &LaneFillState, now: f64, window: f64) -> (Vec<String>, Option<f64>) {
        self.settle(state, now);
        let (mut keys, mut wake) = (Vec::new(), None::<f64>);
        for (seat, row) in &state.seats {
            let start = self.ledger.nudged_at(seat).unwrap_or(row.since);
            let draining = self.draining_fresh_start(seat, now);
            let mut hold_tag = "";
            if !draining && row.headless_helpers {
                let fill = self.filling(seat, row, now, window);
                if let Some(until) = self.hand_hold_for_row(seat, row, &fill.running, now) {
                    wake = Some(wake.map_or(until, |w| w.min(until)));
                    if let (Some(cap), Some(lanes)) = (row.cap, row.running) {
                        let raw_free = row.free.unwrap_or(cap - lanes) - since_sample(row, &fill.running);
                        if raw_free <= 1 {
                            hold_tag = "@hand";
                        }
                    }
                }
            }
            if !draining && (unanswered(row, self.ledger.told(seat).as_ref()) || self.owed_since(seat, row)) {
                keys.push(format!("{seat}@look@{}{hold_tag}", (row.at * 1e6).round() as i64));
            }
            let epoch = ((now - start) / window).floor() as i64;
            let at = if epoch >= 1 {
                if !draining {
                    keys.push(format!("{seat}@{}@{epoch}{hold_tag}", (start * 1e6).round() as i64));
                }
                start + (epoch + 1) as f64 * window
            } else {
                start + window
            };
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        (keys, wake)
    }

    /// Whether `seat` is paused for a queued fresh start (memory or node bound) inside its 4 h drain bound.
    fn draining_fresh_start(&self, seat: &str, now: f64) -> bool {
        drain_why(&self.ledger.global, seat, now).is_some()
    }

    /// Whether a helper ended, or a row was freed, after the seat was last told ([`LaneFillRow::owed_at`]).
    fn owed_since(&self, seat: &str, row: &LaneFillRow) -> bool {
        row.owed_at.is_some_and(|owed| self.ledger.nudged_at(seat).is_none_or(|at| at < owed))
    }

    /// Page the seat's lead once for the telling at `anchor`; Some is why the lead was not told.
    fn page_lead(&self, seat: &str, text: &str, anchor: f64, now: f64) -> Option<String> {
        let key = format!("lanefill-stopped/{seat}/{}", (anchor * 1e6).round() as i64);
        let why = match (self.lead)(seat) {
            Err(e) => Some(format!("its lead did not read ({e})")),
            Ok(None) => Some("no lead is bound for it".to_owned()),
            Ok(Some(lead)) => (self.tell)(&lead, &super::page(&lead, &format!("lanefill:{seat}"), text, &key), &key).err().filter(|e| !reused(e)),
        };
        if why.is_none() {
            self.ledger.record_page(seat, now);
        }
        why
    }

    /// Whether `h` still runs: a live handle, or a launch a crash cut short less than a window ago (its helper may be up with
    /// its handle unwritten).
    fn runs(&self, h: &Started, now: f64, window: f64) -> bool {
        if h.handle.is_empty() { now - h.at < window } else { self.alive.as_ref().is_some_and(|a| a(&h.handle)) }
    }

    fn filling(&self, seat: &str, row: &LaneFillRow, now: f64, window: f64) -> Filling {
        let mut running = self.ledger.started(seat);
        // One that ended is still the refill's to replace.
        let filled = !running.is_empty();
        running.retain(|h| self.runs(h, now, window));
        let doc = self.ledger.doc(seat);
        let active = filled || doc.get("filled_at").and_then(Value::as_f64).is_some_and(|at| at >= row.since);
        Filling { running, active, fails: doc.get("fails").and_then(Value::as_u64).unwrap_or(0) }
    }

    /// A seat that allows headless helpers and keeps a place free reads what landed unread: one helper a project, on the path rows take, and never a second while it lives.
    pub fn reading(&self, owed: &ReadingOwed, samples: &BTreeMap<String, Value>, state: &LaneFillState, now: f64, window: f64) -> Reading {
        let mut out = Reading::default();
        let mut seats: Vec<_> = samples.iter()
            .filter(|(_, sample)| sample["headless_helpers"] == true && sample["far"].is_null())
            .map(|(seat, sample)| (seat, sample, owed(seat)))
            .collect();
        seats.sort_by_key(|(.., due)| due.iter().flatten().map(|o| o.place).min());
        for (seat, sample, due) in seats {
            let line = match self.read_one(due, seat, sample, state.seats.get(seat), now, window, &mut out) {
                Ok(line) => line,
                Err(why) => format!("not started: {why}"),
            };
            out.said.insert(seat.clone(), format!("reading: {line}"));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn read_one(&self, due: Result<Vec<Owed>, String>, seat: &str, sample: &Value, row: Option<&LaneFillRow>, now: f64, window: f64, out: &mut Reading) -> Result<String, String> {
        let due: Vec<Owed> = due?.into_iter().filter(|o| !o.changes.is_empty()).collect();
        if due.is_empty() {
            return Ok(format!("no first-rank change is owed to {seat}"));
        }
        if !self.open(seat, now)? {
            return Ok(format!("not started: {seat} is walled, a test seat or waiting for its restart"));
        }
        let int = |key: &str| sample[key].as_i64();
        let mut running = self.ledger.started(seat);
        running.retain(|h| self.runs(h, now, window));
        let (Some(cap), Some(lanes)) = (int("cap"), int("running")) else { return Err("its budget or its lane count did not read".into()) };
        let raw_free = int("free").unwrap_or(cap - lanes) - (running.len() as i64 - int("helpers").unwrap_or(0)).max(0);
        if raw_free <= 0 {
            return Ok(format!("not started: no place of {seat} is free"));
        }
        let standing = if let Some(row) = row {
            if sample["startable_unread"] == true {
                return Err("which of its own rows can start did not read".into());
            }
            let ready = row.startable.as_ref().unwrap_or(&row.rows);
            Some(self.ledger.standing_lanes_with_owners(seat, Some(ready), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())?)
        } else {
            None
        };
        // A `[fleet hand]` hold keeps one place for the seat's own hand: with one place free the reader waits.
        if let Some(until) = self.ledger.hand_hold(seat, row, &running, standing.as_ref(), now) {
            if raw_free <= 1 {
                return Ok(format!("not started: {}", hand_hold_phrase(until)));
            }
        }
        match self.hold.as_ref().map(|hold| hold(seat, now)) {
            Some(Ok(None)) => {}
            Some(Ok(Some(why))) | Some(Err(why)) => return Ok(format!("not started: {why}")),
            None => return Err("no hold reader is bound here".into()),
        }
        let launch = self.launch.as_ref().ok_or("no helper launcher is bound here")?;
        let (mut waits, mut refused) = (Vec::new(), 0);
        for o in due {
            let (project, n) = (&o.project, o.changes.len());
            let kept = format!("unread-{project}");
            let last = self.ledger.started(&kept).into_iter().next();
            let by = self.ledger.doc(&kept).get("by").and_then(Value::as_str).unwrap_or("?").to_owned();
            let mut ids = o.changes.clone();
            ids.sort();
            let set = fleetd_infra::crypto::sha256_hex(ids.join("\n").as_bytes());
            if let Some(last) = last {
                if self.runs(&last, now, window) {
                    waits.push(format!("{n} first-rank changes of {project}: the reading helper of {by} runs"));
                    continue;
                }
                if last.rev == set && now - last.at < o.hold_s {
                    waits.push(format!("{n} first-rank changes of {project}: the helper of {by} read none, the next is due after its hold"));
                    continue;
                }
            }
            let mut helper = Started { row: format!("{}{project}", fleetd_seats::duty::READING_ROW), at: now, handle: String::new(), rev: set };
            // On disk before the launch, as for a row.
            let put = |helper: &[Started]| self.ledger.record_started(&kept, helper, |doc| drop(doc.insert("by".into(), json!(seat))));
            put(std::slice::from_ref(&helper))?;
            match launch(seat, &helper.row, None) {
                Ok(handle) => {
                    helper.handle = handle;
                    put(std::slice::from_ref(&helper))?;
                    invalidate_pass_seat(seat);
                    out.started = true;
                    return Ok(format!("{n} first-rank changes of {project} for {seat}"));
                }
                // Another start took the place: it stays due.
                Err(e) if e == NO_LANE => {
                    put(&[])?;
                    return Ok(format!("not started: {e}"));
                }
                // A rule holds all of this seat's starts: it stays due for the next seat, and no other project is asked.
                Err(e) if e.ends_with(SEAT_HELD_NOT_STARTING) => {
                    put(&[])?;
                    waits.push(format!("{project}: not started: {e}"));
                    break;
                }
                // A rule's no for this row is a decision: it stays due for the next seat, and this seat tries the next project.
                Err(e) if is_row_skip_refusal(&e) => {
                    put(&[])?;
                    waits.push(format!("{project}: not started: {e}"));
                }
                // The record stays, so a door that keeps refusing is asked once a window and not every look. One project's
                // refusal never stops the next; two are the door's answer and end the look, as for rows.
                Err(e) => {
                    out.failed.push(format!("{seat} (reading {project}: {e})"));
                    refused += 1;
                    if refused == 2 {
                        return Err(e);
                    }
                    waits.push(format!("{project}: not started: {e}"));
                }
            }
        }
        Ok(waits.join("; "))
    }

    /// Grant the exception to `tried` once, including for empty starts recorded before this
    /// release. Never infer emptiness from a missing handle, an unread job list or a refusal.
    fn qualify_retries(&self, seat: &str, row: &LaneFillRow, now: f64) -> Result<(), String> {
        let doc = self.ledger.doc(seat);
        let running = started_from_doc(&doc);
        let mut verdicts = Vec::new();
        for id in row.startable.iter().flatten() {
            let Some(rev) = row.revs.get(id) else { continue };
            let Some(t) = doc.get("tried").and_then(|rows| rows.get(id)) else { continue };
            if !proved_empty(t) || t.get("retry_rev").is_some()
                || !t["rev"].as_str().is_some_and(|was| unmoved(was, rev))
                || running.iter().any(|h| h.row == *id) { continue; }
            let Some(at) = t["at"].as_f64().filter(|at| *at > 0.0 && *at <= now) else { continue };
            let Some(ran) = doc.get("ran").and_then(|rows| rows.get(id)) else { continue };
            if ran["at"] != t["at"] || ran["empty"] != 0 || ran.get("trial").is_some()
                || ran.get("look").is_some() || ran.get("rest").is_some() { continue; }
            let ready = self.alive.is_some() && self.passed_over.as_ref().and_then(|read| read(id).ok().flatten())
                .and_then(|record| retry_note(&self.ledger.global, seat, id, &record, rev, at, now))
                .is_some() && self.brought.as_ref().is_some_and(|read| read(seat, id, at) == Ok(Some(false)));
            // A negative verdict also sticks: do not probe every stopped row on every tick.
            verdicts.push((id, t, ready.then_some(rev)));
        }
        if !verdicts.is_empty() {
            // A trunk read can be slow. Never overwrite a launch that happened during it.
            let mut current = self.ledger.doc(seat);
            if let Some(rows) = current.get_mut("tried") {
                for (id, was, verdict) in verdicts {
                    if rows[id] == *was { rows[id]["retry_rev"] = json!(verdict); }
                }
                self.ledger.try_write(seat, &current)?;
            }
        }
        Ok(())
    }

    pub fn refill(&self, state: &LaneFillState, now: f64, window: f64, look: f64) -> Result<(), String> {
        let mut failed = Vec::new();
        for (seat, row) in state.seats.iter().filter(|(_, row)| row.headless_helpers && row.far.is_none() && row.headless_per_look > 1) {
            // Rows that did not read judge no helper and offer none.
            let Some(startable) = &row.startable else { continue };
            match self.open_start(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let held = self.ledger.started(seat);
            let mut fill = self.filling(seat, row, now, window);
            let ended = fill.running.len() < held.len();
            let owed = self.ledger.waits(seat, row).into_iter().filter(|(.., unread)| *unread).map(|(id, at, ..)| (id, at));
            let mut stuck: Vec<(String, f64)> = owed.collect();
            for h in held.iter().filter(|h| !fill.running.contains(h)) {
                clear_ended_helper_outside_mark(self.ledger.global(), seat, &h.row);
                if row.revs.get(&h.row).is_some_and(|rev| unmoved(&h.rev, rev) || now - h.at < 2.0 * look) {
                    stuck.push((h.row.clone(), h.at));
                } else {
                    fill.fails = 0;
                }
            }
            if ended || !stuck.is_empty() {
                let left: Vec<(String, Result<bool, String>)> = stuck.into_iter().map(|(id, at)| {
                    let worked = self.worked.as_ref().map_or_else(|| Err("no reader of it is bound here".to_owned()), |worked| worked(seat, &id, at));
                    match worked {
                        Ok(true) => fill.fails = 0,
                        Ok(false) if self.ledger.tried_a_trial(seat, &id) => {}
                        Ok(false) => fill.fails += 1,
                        Err(_) => {}
                    }
                    (id, worked)
                }).collect();
                fill.active = true;
                if let Err(e) = self.ledger.record_started(seat, &fill.running, |doc| {
                    doc.insert("filled_at".into(), json!(now));
                    doc.insert("fails".into(), json!(fill.fails));
                    let Some(tried) = doc.get_mut("tried").and_then(Value::as_object_mut) else { return };
                    for (id, worked) in left {
                        if worked == Ok(true) {
                            tried.remove(&id);
                        } else if let Some(row) = tried.get_mut(&id).and_then(Value::as_object_mut) {
                            row.remove("unread");
                            row.insert("empty".into(), json!(worked == Ok(false)));
                            row.extend(worked.err().map(|why| ("unread".to_owned(), json!(why))));
                        }
                    }
                }) {
                    failed.push(format!("{seat} (lanefill refill: its ledger line did not write: {e})"));
                    continue;
                }
            }
            if let Err(e) = self.qualify_retries(seat, row, now) {
                failed.push(format!("{seat} (lanefill retry: its ledger line did not write: {e})"));
                continue;
            }
            self.ledger.record_stop(seat, now, fill.fails >= row.headless_fail_stop);
            if !fill.active {
                continue;
            }
            if fill.fails >= row.headless_fail_stop {
                let why = format!("{} helpers in a row ended or were refused with nothing moved: refilling stops until one gets somewhere", fill.fails);
                self.ledger.record_held(seat, now, &why);
                continue;
            }
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(startable), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (lanefill refill: standing lanes did not read: {why})"));
                    continue;
                }
            };
            if !self.ledger.fresh(seat, startable, row, &fill.running, &standing).is_empty() {
                let before_started = fill.running.len();
                failed.extend(self.start(seat, None, row, fill, &standing, now, &mut None));
                if self.ledger.started(seat).len() > before_started {
                    invalidate_pass_seat(seat);
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-fill refill: {}", failed.join("; "))) }
    }

    pub fn lane_left(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let (Some(helpers), Some(lane_state)) = (&self.helpers, &self.lane_state) else { return Ok(()) };
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            if !row.headless_helpers {
                continue;
            }
            if self.draining_fresh_start(seat, now) {
                continue;
            }
            // The rows this seat could be holding behind a lane: its queue and what may start.
            let known: BTreeSet<&str> = row.rows.iter().chain(row.startable.iter().flatten()).map(String::as_str).collect();
            let standing = match self.ledger.standing_lane_repos(seat, now) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            let living = match with_pass(|pass| pass.helpers(seat, helpers)) {
                Ok(l) => l,
                Err(why) => {
                    failed.push(format!("{seat} (its living helpers did not read: {why})"));
                    continue;
                }
            };
            // A lane is a candidate while its row has no living helper; every lane still standing for a known row
            // keeps its ledger entry, so a told tip is never told twice however the helper comes and goes.
            let mut candidates = Vec::new();
            let mut keep = BTreeSet::new();
            let mut seen = BTreeSet::new();
            for (id, lanes) in &standing {
                if !known.contains(id.as_str()) {
                    continue;
                }
                for (lane, repo) in lanes {
                    keep.insert(lane.clone());
                    if !living.contains(id) && seen.insert(lane.clone()) {
                        candidates.push((id.clone(), lane.clone(), repo.clone()));
                    }
                }
            }
            if let Err(e) = self.ledger.lane_left_prune(seat, &keep) {
                failed.push(format!("{seat} (its lane-left ledger did not write: {e})"));
                continue;
            }
            for (id, lane, repo) in candidates {
                let tip = match with_pass(|pass| pass.standing.tip(self.ledger.global(), &repo, &lane, Some(lane_state)).map(|t| t.cloned())) {
                    Ok(tip) => tip,
                    Err(why) => {
                        failed.push(format!("{seat} ({lane}: {why})"));
                        continue;
                    }
                };
                // Landed, or a branch that never was: nothing to land and nothing to say.
                let Some(tip) = tip.filter(|t| !t.on_main) else { continue };
                match self.ledger.lane_left_due(seat, &lane, &tip.sha, now, tell_s) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        continue;
                    }
                }
                let key = format!("lanefill-left:{seat}:{lane}:{}", tip.sha);
                let text = lane_left_line(seat, &id, &lane, tip.ahead);
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.lane_left_mark(seat, &lane, &tip.sha, now) {
                            failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.lane_left_mark(seat, &lane, &tip.sha, now) {
                            failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({lane}: {e})")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-left: {}", failed.join("; "))) }
    }

    /// Every headless seat's rows that no helper will be started on again — whose last helper left nothing, only commented, or two brought nothing to main — are named ONCE to the seat with the reason and the form that frees it (the row's `next` step when it names a file and line, else its end).
    pub fn passed_over_tell(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            if !row.headless_helpers {
                continue;
            }
            if self.draining_fresh_start(seat, now) {
                continue;
            }
            // A row a living helper or a standing lane holds is being worked, not passed over; the projection and the
            // tell name the same rows, so the same held set is skipped here.
            let query_rows: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(&query_rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            let mut held = BTreeSet::new();
            for id in row.rows.iter().chain(row.startable.iter().flatten()) {
                if standing.active.contains_key(id) || standing.blocking.contains_key(id) {
                    held.insert(id.as_str());
                }
            }
            for (id, _at, why, _unread) in self.ledger.waits(seat, row) {
                if held.contains(id.as_str()) {
                    continue;
                }
                match self.ledger.passed_over_due(seat, &id, now) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        continue;
                    }
                }
                let key = format!("lanefill-passed-over:{seat}:{id}");
                let text = passed_over_line(seat, &id, &why, &self.freed(&id, &why));
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.passed_over_mark(seat, &id, now) {
                            failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.passed_over_mark(seat, &id, now) {
                            failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({id}: {e}")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("passed-over: {}", failed.join("; "))) }
    }

    pub fn far_tell(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            let Some(node) = row.far.as_ref() else { continue };
            if !self.open(seat, now)? {
                continue;
            }
            // A row a living lane or helper holds is being worked, not free to be started there.
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(&row.rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            for id in &row.rows {
                if standing.active.contains_key(id) || standing.blocking.contains_key(id) {
                    continue;
                }
                let rev = row.revs.get(id).map(String::as_str);
                if let Some(at) = self.ledger.far_told(seat, id) {
                    let record = self.passed_over.as_ref().and_then(|read| read(id).ok().flatten());
                    if record.as_ref().is_some_and(|rec| row_answered(seat, rec, at)) {
                        continue;
                    }
                }
                match self.ledger.far_due(seat, id, rev, now, tell_s * 6.0) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        continue;
                    }
                }
                let record = self.passed_over.as_ref().and_then(|read| read(id).ok().flatten());
                let key = format!("lanefill-far:{seat}:{id}");
                let text = far_line(seat, node, id, record.as_ref());
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.far_mark(seat, id, rev, now) {
                            failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.far_mark(seat, id, rev, now) {
                            failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({id}: {e}")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("far: {}", failed.join("; "))) }
    }

    /// The form that frees a passed-over row, answered by the reason its last helper left it (`why`, the words [`Ledger::waits`] already gives): a row left with nothing, only commented, or two that brought nothing is freed by a new next step that names a file and line; a row that waits on another row or party by the end of that wait; a row that needs a brief by the brief labels still missing.
    fn freed(&self, id: &str, why: &str) -> String {
        if why.contains("left nothing") || why.contains("only commented") || why.contains("brought nothing") {
            return format!("a new next step that names a file and line: fleet step {id} --act 'path:line, what to change' --recheck 6h, or its close with a full sha");
        }
        if why.contains("waits on") {
            return "the end of that wait, named in the line".to_owned();
        }
        if why.contains("needs a brief") {
            return "the brief labels still missing".to_owned();
        }
        // A reason that fits none of the three reads as its end.
        "close it".to_owned()
    }

    /// The starts on `next` in a row that brought nothing, read before another; None: the row rests, and its lead was told
    /// when it began to. A reading that fails counts nothing and is said. A row with no revision never rests: nothing could
    /// end that. One start is enough for a row on main whose helper named nothing missing, unless it left a lane (`left`).
    fn empty_starts(&self, seat: &str, next: &str, rev: Option<&String>, left: bool, now: f64, failed: &mut Vec<String>) -> Option<u64> {
        let Some(ran) = self.ledger.ran(seat, next) else { return Some(0) };
        if ran.get("rest").is_some() {
            let rested_at = ran.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let row = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
            let woke = row
                .as_ref()
                .map(|row| comment_wakes_look(&self.ledger.global, &self.ledger.global, row, rested_at))
                .unwrap_or(false);
            return (!self.ledger.rests(seat, next, rev) || woke).then_some(0);
        }
        let looked = !left
            && ran.get("look").and_then(Value::as_str).is_some_and(|asked| {
                let row = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
                row.and_then(|row| asked_of(seat, &row)).as_deref() == Some(asked)
            });
        let after = REST_AFTER_EMPTY.min(if looked { 1 } else { u64::MAX });
        let (Some(brought), Some(rev), Some(at)) = (&self.brought, rev, ran.get("at").and_then(Value::as_f64)) else { return Some(0) };
        let before = ran.get("empty").and_then(Value::as_u64).unwrap_or(0);
        match brought(seat, next, at) {
            Ok(Some(true)) => return Some(0),
            // A trial says nothing about the row: its block comes back by itself.
            Ok(Some(false)) if ran.get("trial") == Some(&Value::Bool(true)) => return Some(before),
            Ok(Some(false)) if !fleetd_infra::outside::guests(&self.ledger.global, seat, None).is_ok_and(|held| held.is_empty()) => return Some(before),
            Ok(Some(false)) if after == 0 || before + 1 < after => return Some(before + 1),
            Ok(Some(false)) => {}
            Ok(None) => {
                eprintln!("lane-fill: {seat}: whether {next}'s last helper brought anything is unknown: its project's trunk does not read");
                return Some(before);
            }
            Err(why) => {
                failed.push(format!("{seat} (lanefill: whether {next}'s last helper brought anything did not read: {why})"));
                return Some(before);
            }
        }
        let empty = before + 1;
        let key = format!("lanefill-rests/{seat}/{next}/{}", (at * 1e6).round() as i64);
        let found = if looked { "commits on main name it, and the helper that looked named nothing missing".to_owned() } else { format!("{empty} helpers in a row brought nothing to main") };
        let text = format!("[fleet] lane-fill rests {next} of {seat}: {found}. It starts \
            none on it until somebody other than {seat} changes the row: say what done needs now, or close it.");
        let told = match (self.lead)(seat) {
            Err(e) => Err(format!("its lead did not read ({e})")),
            Ok(None) => {
                failed.push(format!("{seat} ({next} rests and no lead is bound to tell)"));
                Ok(())
            }
            Ok(Some(lead)) => (self.tell)(&lead, &super::page(&lead, &format!("lanefill:{seat}"), &text, &key), &key)
                .or_else(|e| if reused(&e) { Ok(()) } else { Err(e) }),
        };
        // Untold, the rest is not written: the next look judges and tells again, and starts nothing meanwhile.
        if let Err(e) = told.and_then(|()| self.ledger.record_rest(seat, next, json!({"at": now, "empty": empty, "rest": rev, "looked": looked}))) {
            failed.push(format!("{seat} ({next} rests; {e})"));
        }
        None
    }

    /// Start helpers for `seat`: `head` when none runs, then `row.startable`, one per row, one
    /// per free lane, `row.headless_per_look` at most. Above one a look a row already
    /// started at its revision is passed over, and after 3 failures one is tried at a time. One
    /// row's refusal never ends the pass; a second refused launch does: it is the door's answer then, not the row's.
    // The eight arguments are main's own shape and this change added none of them; the door reads a
    // warning in a file it touches as an error, so the count is allowed here rather than reshaped.
    #[allow(clippy::too_many_arguments)]
    fn start(&self, seat: &str, head: Option<&str>, row: &LaneFillRow, fill: Filling, standing: &StandingLanes, now: f64, ruled: &mut Option<String>) -> Vec<String> {
        if row.far.is_some() {
            return Vec::new();
        }
        let mut failed = Vec::new();
        let (per_look, mut helpers, mut fails) = (row.headless_per_look, fill.running, fill.fails);
        let many = per_look > 1;
        let (Some(cap), Some(lanes)) = (row.cap, row.running) else { return failed };
        let raw_free = row.free.unwrap_or(cap - lanes) - since_sample(row, &helpers);
        let kept = i64::from(self.ledger.hand_hold(seat, Some(row), &helpers, Some(standing), now).is_some());
        let free = usize::try_from(raw_free - kept).unwrap_or(0);
        if free == 0 || (!many && !helpers.is_empty()) {
            return failed;
        }
        let one = usize::from(helpers.is_empty());
        let mut owed = per_look.min(free);
        // What the hold reader could not read: kept to record after the launches, a launch clearing `held`.
        let mut unread: Option<String> = None;
        if many {
            match self.hold.as_ref() {
                // No reader at all is no reading that has not arrived: the front cannot know whether helpers may pile on.
                None => {
                    owed = owed.min(one);
                    failed.push(format!("{seat} (lanefill Start: no hold reader is bound here)"));
                }
                Some(hold) => match hold(seat, now) {
                    Ok(None) => {}
                    Ok(Some(why)) => {
                        self.ledger.record_held(seat, now, &why);
                        return failed;
                    }
                    // What did not read permits no extra helper; the first is owed as it always was. That is a HOLD, not a
                    // failed pass: at a release the stack look has not run yet, and a reading that stays missing is the
                    // stack-hub look's own alarm over its hub reading, not this pass's to say.
                    Err(why) => {
                        owed = owed.min(one);
                        unread = Some(why);
                    }
                },
            }
            if fails >= row.headless_fail_stop {
                owed = owed.min(one);
            }
        }
        let Some(launch) = &self.launch else {
            failed.push(format!("{seat} (lanefill Start: no helper launcher is bound here)"));
            return failed;
        };
        let first = head.filter(|_| helpers.is_empty());
        // At one a look the head alone is started unless it rests or is skipped as already worked/ineligible:
        // then the next named row is tried (a real launcher error still stops right after the head).
        let others = if many { row.startable.as_ref() } else { first.map(|_| &row.rows) };
        let extras = others.into_iter().flatten().map(String::as_str).filter(|next| Some(*next) != first);
        let mut refused = 0;
        for next in first.into_iter().chain(extras) {
            if owed == 0 || refused == 2 {
                break;
            }
            let rev = row.revs.get(next);
            if helpers.iter().any(|h| h.row == next)
                || standing.active.contains_key(next)
                || standing.blocking.contains_key(next)
            {
                continue;
            }
            let attempt = self.ledger.attempt(seat, next, row, standing);
            if many && attempt == Attempt::Wait { continue; }
            let retry = attempt == Attempt::Retry;
            if retry && (unread.is_some() || self.hold.is_none() || self.alive.is_none()) { continue; }
            let left = standing.left.contains_key(next);
            let Some(empty) = self.empty_starts(seat, next, rev, left, now, &mut failed) else { continue };
            // With zero previous empties at qualification, only a fresh negative trunk
            // reading yields one. A positive, absent or unread answer must not retry.
            if retry && empty != 1 { continue; }
            // The launch gives the row's room away: it and the lanes before it are asked afresh, not from a kept answer.
            with_pass(|pass| pass.standing.rooms.clear());
            let only = [next.to_owned()];
            let asked = fleetd_infra::roomstatus::fresh(|| {
                self.ledger.standing_lanes_with_owners(seat, Some(&only), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())
            });
            let now_standing = match asked {
                Ok(s) if !s.blocking.contains_key(next) && !s.active.contains_key(next) => s,
                Ok(_) => continue,
                Err(e) => {
                    failed.push(format!("{seat} (lanefill Start for {next}: not started, its lanes did not read: {e})"));
                    continue;
                }
            };
            let record = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
            let on_main = record.as_ref().and_then(|row| on_main_note(&self.ledger.global, row));
            let look = on_main.as_ref().filter(|note| note.look).and(record.as_ref()).and_then(|row| asked_of(seat, row));
            let last = self.ledger.ran(seat, next).and_then(|r| r.get("at")?.as_f64());
            if retry && (on_main.is_some() || !now_standing.empty_lane(next)) { continue; }
            let mut note = before_note(next, &now_standing, on_main.map(|note| note.words));
            if retry {
                let (Some(record), Some(rev), Some(at)) = (&record, rev, last) else { continue };
                let Some(words) = retry_note(&self.ledger.global, seat, next, record, rev, at, now) else { continue };
                note = Some(match note { Some(lane) => format!("{lane} {words}"), None => words });
            }
            let trial = record.is_some_and(|row| super::blockend::trial_of(&row, last));
            // On disk before the launch: a front that dies during it must not start this row again when it comes back.
            helpers.push(Started { row: next.to_owned(), at: now, handle: String::new(), rev: rev.cloned().unwrap_or_default() });
            let reserved = if retry {
                self.ledger.reserve_retry(seat, &helpers)
            } else {
                self.ledger.record_started(seat, &helpers, |_| ())
            };
            if let Err(e) = reserved {
                failed.push(format!("{seat} (lanefill Start for {next}: not started, its ledger line did not write: {e})"));
                return failed;
            }
            let wrote = match launch(seat, next, note.as_deref()) {
                Ok(handle) => {
                    owed -= 1;
                    let helper = helpers.last_mut().expect("just pushed");
                    helper.handle = handle;
                    let helper = helper.clone();
                    self.ledger.record_started(seat, &helpers, |doc| launched(doc, &helper, many.then_some(attempt), empty, trial, look.as_deref()))
                }
                // Another start reserved the place first: no failure of the row or the launcher. The row stays ready for
                // the next look, and no place is left for the ones behind it.
                Err(e) if e == NO_LANE => {
                    helpers.pop();
                    owed = 0;
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                // The row itself became closed, held/dropped, or already worked by another helper between the sample
                // and launch: pop the pending handle, leave `owed`/`refused`/`fails`/`failed` untouched, and advance
                // to the next candidate row instead of failing the timed pass.
                Err(e) if is_row_skip_refusal(&e) => {
                    helpers.pop();
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                // A rule holds the seat's starts: a decision, kept as the seat's hold, and no other row is asked.
                Err(e) if e.ends_with(SEAT_HELD_NOT_STARTING) => {
                    helpers.pop();
                    owed = 0;
                    let why = e.trim_end_matches(SEAT_HELD_NOT_STARTING);
                    self.ledger.record_held(seat, now, why);
                    *ruled = Some(why.to_owned());
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                Err(e) if e.contains(crate::work::OFF_LANE) => {
                    helpers.pop();
                    let what = e.split("; nothing claimed").next().unwrap_or(&e);
                    let key = format!("lanefill-folder:{seat}:{}", fleetd_infra::crypto::sha256_hex(what.as_bytes()));
                    let text = format!("@{seat} [fleet] wrong-folder: {next} is not started. {what}. It is left as it is: clear it (commit or land its work, leave the folder, `git switch` to its lane) and the next look starts the row.");
                    match (self.tell)(seat, &text, &key) {
                        Err(why) if !reused(&why) => failed.push(format!("{seat} (lanefill Start for {next}: {what}; the seat was not told: {why})")),
                        _ => {}
                    }
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                Err(e) => {
                    helpers.pop();
                    refused += 1;
                    fails += 1;
                    failed.push(format!("{seat} (lanefill Start for {next}: {e})"));
                    self.ledger.record_started(seat, &helpers, |doc| {
                        if many {
                            doc.insert("fails".into(), json!(fails));
                        }
                    })
                }
            };
            if let Err(e) = wrote {
                failed.push(format!("{seat} (lanefill Start for {next}: its handle did not write: {e})"));
                return failed;
            }
        }
        // After the launches: `launched` clears `held`, and the seat is still held at one while the reading is missing.
        if let Some(why) = unread {
            self.ledger.record_held(seat, now, &why);
        }
        failed
    }

    /// A WALLED SEAT IS OWED NOTHING (wall tooth fault a): no nudge, no row and no helper start while its rest or the wall
    /// door holds it, nor while the door owes it its resume; each line would be spent as a retry against the wall. The one
    /// wall reader decides, over the global records (lanefill holds no seat record, so a wall park or a freeze is read by the
    /// typer's own hold gate). A lapsed rest the door did not date is read again from its pane by the wall door's pass, which
    /// rests a still-walled seat again.
    fn open(&self, seat: &str, now: f64) -> Result<bool, String> {
        self.open_gate(seat, now, true)
    }

    fn open_start(&self, seat: &str, now: f64) -> Result<bool, String> {
        self.open_gate(seat, now, false)
    }

    /// `held`: whether a drain or a promised restart holds this ask; only the telling gate's checks ask that.
    fn open_gate(&self, seat: &str, now: f64, held: bool) -> Result<bool, String> {
        use fleetd_seats::relaunchqueue::{self as rq, FreshStartDrain};
        use fleetd_seats::walldoor::{wall_state, Records, WallState};
        let records_dir = self.ledger.global.join("fleetd-front/seats");
        if fleetd_seats::record::record_read_in_dir(&records_dir, seat)
            .ok()
            .flatten()
            .is_some_and(|rec| fleetd_seats::record::is_test_seat(&rec))
        {
            return Ok(false);
        }
        if held {
            match rq::fresh_start_drain(&records_dir, seat, now, rq::FRESH_START_DRAIN_DEFAULT_H) {
                Some(FreshStartDrain::Draining { .. }) => return Ok(false),
                Some(FreshStartDrain::Expired { .. }) => {}
                None if fleetd_seats::helperdoor::pauses(&records_dir, seat) => return Ok(false),
                None => {}
            }
        }
        match wall_state(&Records::global(&self.ledger.global), seat, now) {
            Ok(wall) => Ok(matches!(wall, WallState::Closed | WallState::Due { confirmed: false, .. })),
            Err(why) => Err(format!("{seat} (its wall did not read, so nothing was sent: {why})")),
        }
    }

    pub fn fire(&self, keys: &[String], state: &LaneFillState, now: f64, window: f64, stop_after: u64) -> Result<(), String> {
        let mut failed = Vec::new();
        for key in keys {
            let seat = key.split('@').next().unwrap_or_default();
            let Some(row) = state.seats.get(seat) else { continue };
            if row.far.is_some() {
                continue;
            }
            match self.open(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let candidates: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
            let live_lanes = match self.ledger.standing_lanes_with_owners(seat, Some(&candidates), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read, so nothing was sent: {why})"));
                    continue;
                }
            };
            let held = |id: &String| live_lanes.active.contains_key(id) || live_lanes.blocking.contains_key(id);
            let counted = LaneFillRow { queued_n: self.ledger.could_start(seat, row, &live_lanes), ..row.clone() };
            let row = &counted;
            let mut rows_free: Vec<String> = row.rows.iter().filter(|id| !held(id)).cloned().collect();
            if rows_free.len() < row.rows.len() {
                for id in row.startable.iter().flatten() {
                    if rows_free.len() >= row.rows.len() {
                        break;
                    }
                    if !held(id) && !rows_free.contains(id) {
                        rows_free.push(id.clone());
                    }
                }
            }
            let standing = seat_state(row.alive, row.queued_set.as_deref(), &rows_free);
            let (count, paged) = self.ledger.unchanged(seat, &standing);
            let anchor = self.ledger.nudged_at(seat);
            let told = self.ledger.told(seat);
            let late = stop_after > 0 && unanswered(row, told.as_ref());
            let (paged, told_at) = (paged || told.as_ref().is_some_and(|t| t.paged), told.map(|t| t.at).or(anchor).unwrap_or(0.0));
            let count = if late { count.max(stop_after) } else { count };
            let fill = if row.headless_helpers { self.filling(seat, row, now, window) } else { Filling { running: Vec::new(), active: false, fails: 0 } };
            let window = if late || self.owed_since(seat, row) { 0.0 } else { window };
            let many = row.headless_per_look > 1;
            let running = row.running.map(|n| n + since_sample(row, &fill.running));
            match lanefill_decide(row.cap, running, &rows_free, anchor, now, window, count, stop_after, row.headless_helpers) {
                // The refill owns a seat it fills: telling the seat to start the same rows itself would double them.
                LaneFillDecision::Nudge(_) if many && fill.active && fill.fails < row.headless_fail_stop => {}
                LaneFillDecision::Skip(_) => {}
                LaneFillDecision::Page(rows) => {
                    if paged {
                        continue;
                    }
                    let text = if late { unanswered_line(seat, row, told_at, now, None) } else { lanefill_stopped_line(seat, row.running, row.cap, &rows, count) };
                    if let Some(why) = self.page_lead(seat, &text, if late { told_at } else { anchor.unwrap_or(0.0) }, now) {
                        failed.push(format!("{seat} (stopped after {count} unchanged nudge(s); its lead was not told: {why})"));
                    }
                }
                LaneFillDecision::Start(head) => {
                    let mut ruled = None;
                    let refused = self.start(seat, Some(&head), row, fill, &live_lanes, now, &mut ruled);
                    // No helper of the seat's own and none fleet could start: only its lead can move it.
                    let why: Vec<&str> = refused.iter().chain(&ruled).map(String::as_str).collect();
                    if late && !paged && !why.is_empty() && self.ledger.started(seat).is_empty() {
                        let text = unanswered_line(seat, row, told_at, now, Some(&why.join("; ")));
                        failed.extend(self.page_lead(seat, &text, told_at, now).map(|why| format!("{seat} (its lead was not told: {why})")));
                    }
                    failed.extend(refused);
                }
                LaneFillDecision::Nudge(rows) => {
                    let mut sorted = rows.clone();
                    sorted.sort();
                    // The front has no pane waker, and the chat door drops a key it has seen. Each owed headless nudge is its
                    // own delivery, stable across retries until the ledger advances; for any other seat the same rows are one
                    // delivery until another helper ends. A held row still never counts twice.
                    let key_id = if row.headless_helpers && stop_after > 0 {
                        let at = (anchor.unwrap_or(row.since) * 1e6).round() as i64;
                        format!("lanefill:{seat}:headless:{at}:{}", sorted.join(","))
                    } else {
                        format!("lanefill:{seat}:{}:{}", (row.owed_at.unwrap_or(row.since) * 1e6).round() as i64, sorted.join(","))
                    };
                    let pane_why = match &self.waker {
                        None => "no pane waker is bound here".to_owned(),
                        Some(waker) => match waker(seat, &rows, row.cap) {
                            Ok((status, _)) if status == "sent" || status == "queued" => {
                                self.ledger.record_nudge(seat, now, &rows, &standing, true, None);
                                continue;
                            }
                            Ok((status, detail)) => format!("{status}: {detail}"),
                            Err(e) => e,
                        },
                    };
                    let held = self.ledger.chat_keys(seat).contains(&key_id);
                    let notes: Vec<String> = rows.iter()
                        .filter_map(|id| before_note(id, &live_lanes, None))
                        .collect();
                    let extra = if notes.is_empty() { String::new() } else { format!(" {}", notes.join(" ")) };
                    // A machine's row reaches a seat's conversation only when it names the seat (fleetd_chat deliverable.rs): without
                    // the name every telling lay unread in its inbox and its lead was paged for no answer.
                    match (self.tell)(seat, &format!("@{seat} {}{extra}", line(&rows, row.queued_n, row.cap)), &key_id) {
                        Ok(()) => self.ledger.record_nudge(seat, now, &rows, &standing, !held, Some(&key_id)),
                        Err(e) if reused(&e) => self.ledger.record_nudge(seat, now, &rows, &standing, false, Some(&key_id)),
                        Err(e) => failed.push(format!("{seat} (pane: {pane_why}; chat: {e})")),
                    }
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-fill nudge undelivered: {}", failed.join("; "))) }
    }
}

fn lane_left_line(seat: &str, row: &str, lane: &str, ahead: u64) -> String {
    let commits = if ahead == 1 { "1 commit".to_owned() } else { format!("{ahead} commits") };
    format!("@{seat} [fleet] lane-left: {lane} holds {row} with {commits} not on main and the helper that worked it \
        no longer lives. Three ways on: `fleet land enter` in the lane's room, keep working the lane there, or \
        release the lane and close {row}.")
}

fn far_line(seat: &str, node: &str, row: &str, record: Option<&crate::record::Row>) -> String {
    let word = |key: &str| record.and_then(|rec| rec.get(key)).and_then(Value::as_str)
        .map(str::trim).filter(|w| !w.is_empty()).unwrap_or("not named");
    let ready = fleetd_chat::beaconpass::READY_ON;
    format!("@{seat} {ready}{node}: {row}. Next: {}. Criterion: {}. Start it there; it is named again only \
        when {row} changes or after an hour.", word("next"), word("criteria"))
}

fn passed_over_line(seat: &str, row: &str, why: &str, freed: &str) -> String {
    format!("@{seat} [fleet] passed-over: {row} is not started on again because {why}. It is freed by {freed}. \
        It is named again only when it still stands after a day.")
}

fn row_answered(seat: &str, record: &crate::record::Row, at: f64) -> bool {
    if crate::record::closed(record) {
        return true;
    }
    let mine = |by: &str| !by.is_empty() && by.eq_ignore_ascii_case(seat);
    let stamp = |v: &Value| v.get("at").or_else(|| v.get("ts")).and_then(Value::as_f64).unwrap_or(0.0);
    let after = |v: &Value| stamp(v) >= at.floor();
    // A claim by this seat: the row's own claim event, written by it after the line.
    if record.get("ev").and_then(Value::as_str) == Some("claim")
        && record.get("by").and_then(Value::as_str).is_some_and(|by| mine(by))
        && after(&Value::Object(record.clone()))
    {
        return true;
    }
    // A landing for this seat: the row's landed record names this seat as its owner. A landing of another seat answers
    // nothing, as a comment of another agent does. The landed record the contract's own rows write carries `sha`, `land`
    // and `owner`, and no stamp at all, so the owner is the proof. A stamp, when the landed record carries one, must be
    // after the line: a landing that happened before the line was sent answers nothing, as a claim of the seat before
    // the line does.
    if let Some(landed) = record.get("landed").and_then(Value::as_object) {
        if landed.get("owner").and_then(Value::as_str).is_some_and(|by| mine(by)) {
            let stamped = landed.get("ts").is_some() || landed.get("at").is_some();
            if !stamped || after(&Value::Object(landed.clone())) {
                return true;
            }
        }
    }
    // A comment by this seat after the line.
    record.get("comments").and_then(Value::as_array).into_iter().flatten().any(|c| {
        c.get("by").and_then(Value::as_str).is_some_and(|by| mine(by)) && after(c)
    })
}

#[derive(Default)]
struct Shared {
    state: LaneFillState,
    /// Each named seat's last sample, and what the last look did about reading for it.
    samples: BTreeMap<String, Value>,
    reading: BTreeMap<String, String>,
    fired: BTreeSet<String>,
    /// When every named seat is next read; a look woken for one seat leaves it standing.
    next_look: f64,
}

enum Job {
    Tick(Names, Read, Option<Shortage>),
    Nudge(Arc<Nudge>, Option<ReadingOwed>),
    Query(crate::books::BookReader),
}

struct Part {
    job: Job,
    held: Arc<Mutex<Shared>>,
    root: PathBuf,
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(e) => return Outcome::Failed(e),
        };
        let now = secs(ctx.now);
        match &mut self.job {
            Job::Query(_) => Outcome::Unchanged,
            Job::Tick(names, read, shortage) => {
                if !k.enabled {
                    if let Some(see) = shortage { let _ = see(&[], now, k.look_s, true); }
                    ctx.wake_in(super::safe_duration(k.look_s));
                    return Outcome::Unchanged;
                }
                let freed: BTreeSet<String> = ctx.events().iter().filter_map(|e| e.data["seat"].as_str().map(str::to_owned)).collect();
                let due = hold(&self.held).next_look;
                let woken = ctx.trigger.starts_with("event:") && now < due;
                let next = if woken { due } else { now + k.look_s };
                ctx.wake_in(super::safe_duration(next - now));
                let (names_got, names_spent) = fleetd_bones::clock::Spent::of(|| names(&k.families));
                if let Some(bytes) = names_spent.read {
                    ctx.note_read("lane_names", bytes);
                }
                let mut seats = match names_got {
                    Ok(seats) => seats,
                    Err(why) => return Outcome::Failed(why),
                };
                seats.sort();
                let mut s = hold(&self.held);
                s.next_look = next;
                if seats.is_empty() && s.state.seats.is_empty() {
                    drop(s);
                    if let Some(see) = shortage { let _ = see(&[], now, k.look_s, true); }
                    return Outcome::Unchanged;
                }
                let mut observed = Vec::new();
                let mut look_read = 0u64;
                for seat in seats.iter().filter(|seat| !woken || freed.contains(*seat)) {
                    let (mut doc, seat_spent) = fleetd_bones::clock::Spent::of(|| read(seat, now));
                    look_read = look_read.saturating_add(seat_spent.read.unwrap_or(0));
                    if freed.contains(seat) {
                        doc["freed"] = json!(true);
                    }
                    // Half a look early, so the look that is due is never missed by the pass's own jitter.
                    doc["answer_s"] = json!((k.answer_looks - 0.5).max(0.0) * k.look_s);
                    if shortage.is_some() && doc["headless_helpers"] == true { observed.push(doc.clone()); }
                    s.state.apply(now, &doc);
                    s.samples.insert(seat.clone(), doc.clone());
                    ctx.emit("seat.lanefill", &format!("{seat}@{}", (now * 1e6).round() as i64), doc);
                }
                if look_read > 0 {
                    ctx.note_read("lane_look", look_read);
                }
                s.samples.retain(|seat, _| seats.contains(seat));
                s.reading.retain(|seat, _| seats.contains(seat));
                s.state.seats.retain(|seat, _| seats.contains(seat));
                s.state.blocked.retain(|seat, _| seats.contains(seat));
                s.state.running.retain(|seat, _| seats.contains(seat));
                drop(s);
                if let Some(see) = shortage {
                    let (result, cost) = fleetd_bones::clock::Spent::of(|| see(&observed, now, k.look_s, !woken));
                    ctx.note_part("lane_shortage", &cost);
                    if let Err(why) = result { eprintln!("lane-fill shortage request: {why}"); }
                }
                Outcome::Changed
            }
            Job::Nudge(nudge, owed) => {
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let state = hold(&self.held).state.clone();
                let _pass = PassScope::enter();
                let mut bad = Vec::new();
                let mut changed = false;
                if let Some(owed) = owed {
                    let samples = hold(&self.held).samples.clone();
                    let (read, spent) = fleetd_bones::clock::Spent::of(|| nudge.reading(owed, &samples, &state, now, k.window_s));
                    if let Some(bytes) = spent.read {
                        ctx.note_read("nudge_reading", bytes);
                    }
                    bad.extend(read.failed);
                    changed |= read.started;
                    hold(&self.held).reading = read.said;
                }
                let (filled, spent) = fleetd_bones::clock::Spent::of(|| nudge.refill(&state, now, k.window_s, k.look_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_refill", bytes);
                }
                let (left, spent) = fleetd_bones::clock::Spent::of(|| nudge.lane_left(&state, now, k.lane_left_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_lane_left", bytes);
                }
                let (over, spent) = fleetd_bones::clock::Spent::of(|| nudge.passed_over_tell(&state, now, k.passed_over_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_passed_over", bytes);
                }
                let (far, spent) = fleetd_bones::clock::Spent::of(|| nudge.far_tell(&state, now, k.passed_over_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_far", bytes);
                }
                for r in [filled, left, over, far] {
                    if let Err(e) = r {
                        bad.push(e);
                    }
                }
                let ((keys, wake), spent) = fleetd_bones::clock::Spent::of(|| nudge.due(&state, now, k.window_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_due", bytes);
                }
                if let Some(at) = wake {
                    ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
                }
                let fresh: Vec<String> = {
                    let mut s = hold(&self.held);
                    s.fired.retain(|f| keys.contains(f));
                    keys.into_iter().filter(|key| s.fired.insert(key.clone())).collect()
                };
                changed |= !fresh.is_empty();
                let fired = fleetd_bones::clock::Spent::of(|| nudge.fire(&fresh, &state, now, k.window_s, k.stop_after));
                if let Some(bytes) = fired.1.read {
                    ctx.note_read("nudge_fire", bytes);
                }
                if let Err(e) = fired.0 {
                    bad.push(e);
                }
                match (bad.is_empty(), changed) {
                    (false, _) => Outcome::Failed(bad.join("; ")),
                    (true, true) => Outcome::Changed,
                    (true, false) => Outcome::Unchanged,
                }
            }
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        match &self.job {
            Job::Query(reader) => Some(reader(args)),
            _ => None,
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub names: Names,
    pub read: Read,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
    pub launch: Option<Launch>,
    pub alive: Option<Alive>,
    pub hold: Option<Hold>,
    pub worked: Option<Worked>,
    pub brought: Option<Brought>,
    pub helpers: Option<Helpers>,
    pub active_helpers: Option<HelperOwners>,
    pub lane_state: Option<LaneState>,
    pub passed_over: Option<PassedOver>,
    /// The task rows `fleet q lane-fill` counts freed work from (`resident::after::freed_line`); None: no line.
    pub freed: Option<super::Rows>,
    /// The landed changes a seat is owed to read; None: nobody is started to read.
    pub owed: Option<ReadingOwed>,
}

fn headless_last_touched(global: &Path, seat: &str) -> BTreeMap<String, String> {
    let state_root = global.join("fleetd-front");
    let Ok(snap) = pass_headless(global, &state_root) else {
        return BTreeMap::new();
    };
    snap.helpers(Some(seat))
        .into_iter()
        .filter_map(|h| h.age().map(|age| (h.row, age)))
        .collect()
}

/// Why nothing starts for a seat already under its lane budget with queued rows: its ledger `held` reason
/// (fail-stop, hold reader, metered/SIP launch refusal), test-seat gate, non-headless drain, or wall hold.
fn not_starting_why(global: &Path, ledger: &Ledger, seat: &str, row: &LaneFillRow, now: f64) -> Option<String> {
    use fleetd_seats::walldoor::{wall_state, Hold, Records, WallState};
    let mut parts = Vec::new();
    if let Some(why) = ledger.held_why(seat) {
        parts.push(why);
    }
    let records_dir = global.join("fleetd-front/seats");
    if fleetd_seats::record::record_read_in_dir(&records_dir, seat)
        .ok()
        .flatten()
        .is_some_and(|rec| fleetd_seats::record::is_test_seat(&rec))
    {
        parts.push("test seat".to_owned());
    }
    if !row.headless_helpers {
        if let Some(why) = drain_why(global, seat, now) {
            parts.push(why);
        }
    }
    match wall_state(&Records::global(global), seat, now) {
        Ok(WallState::Open { hold: Hold::Rest(r), .. }) => {
            parts.push(format!("resting ({})", fleetd_seats::wake::rest::phrase_named(&r, &fleetd_seats::wake::rest::owner_names(global))));
        }
        Ok(WallState::Open { hold: Hold::Freeze(f), .. }) => {
            parts.push(format!("frozen ({})", f.reason.as_deref().filter(|s| !s.is_empty()).unwrap_or("frozen")));
        }
        Ok(WallState::Due { confirmed: true, .. }) => parts.push("wall resume owed".to_owned()),
        Ok(WallState::Closed | WallState::Due { confirmed: false, .. }) => {}
        Err(why) => parts.push(format!("its wall did not read: {why}")),
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    mount_with_shortage(bones, global, b, None)
}

/// Only fresh tick samples, never the plan, query or dry-run readers.
pub type Shortage = Box<dyn FnMut(&[Value], f64, f64, bool) -> Result<(), String> + Send>;

pub fn mount_with_shortage(bones: &Bones, global: &Path, b: Binds, shortage: Option<Shortage>) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let held: Arc<Mutex<Shared>> = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), root: root.clone() });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let reader: crate::books::BookReader = {
        let (held, global, ledger, helpers, active_helpers, lane_state) = (
            Arc::clone(&held),
            global.to_path_buf(),
            Ledger::under(global),
            b.helpers.clone(),
            b.active_helpers.clone(),
            b.lane_state.clone(),
        );
        let freed = b.freed.clone();
        let held_helpers = b.active_helpers.clone();
        Arc::new(move |args: &[String]| match args.iter().position(|a| a == "--hours") {
            Some(i) => use_lines(&global, args.get(i + 1).map_or("", String::as_str), secs(std::time::SystemTime::now())),
            None if args.iter().any(|a| a == "--helpers") => {
                let _pass = PassScope::enter();
                let seats: Vec<String> = hold(&held).state.seats.keys().cloned().collect();
                let mut out = Vec::new();
                for seat in &seats {
                    let owners = match held_helpers.as_ref().and_then(|read| read(seat).ok()) {
                        Some(owners) => owners,
                        None => {
                            out.push(format!("  {seat:<20} living headless helpers did not read"));
                            continue;
                        }
                    };
                    let touched = headless_last_touched(&global, seat);
                    for (row, who) in owners {
                        out.push(format!("  {seat:<20} {who}  {row}, last touched {}", touched.get(row.as_str()).map(String::as_str).unwrap_or("UNKNOWN")));
                    }
                }
                out.sort();
                if out.is_empty() {
                    vec!["lane-fill: no living headless helper of any seat".into()]
                } else {
                    out
                }
            }
            None => {
                let _pass = PassScope::enter();
                let now = secs(std::time::SystemTime::now());
                let (state, samples, reading) = {
                    let s = hold(&held);
                    (s.state.clone(), s.samples.clone(), s.reading.clone())
                };
                let (mut counted, mut out) = (state.clone(), Vec::new());
                let mut hand_shown = BTreeSet::new();
                for (seat, row) in &state.seats {
                    let mut standing_ids = BTreeSet::new();
                    let query_rows: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
                    let standing_res = ledger.standing_lanes_with_owners(seat, Some(&query_rows), helpers.as_ref(), active_helpers.as_ref(), lane_state.as_ref());
                    let running = ledger.started(seat);
                    if let Some(extra) = not_starting_why(&global, &ledger, seat, row, now) {
                        if let Some(counted) = counted.seats.get_mut(seat) {
                            match &mut counted.why {
                                Some(w) if !w.contains(&extra) => {
                                    w.push_str("; ");
                                    w.push_str(&extra);
                                }
                                None => counted.why = Some(extra),
                                Some(_) => {}
                            }
                        }
                    }
                    if let Some(until) = ledger.hand_hold(seat, Some(row), &running, standing_res.as_ref().ok(), now) {
                        hand_shown.insert(seat.clone());
                        out.push(format!("  {seat:<20} {}", hand_hold_phrase(until)));
                    }
                    match standing_res {
                        Ok(standing) => {
                            if let Some(counted) = counted.seats.get_mut(seat) {
                                counted.queued_n = ledger.could_start(seat, row, &standing);
                            }
                            let mut seen = BTreeSet::new();
                            for id in row.rows.iter().chain(row.startable.iter().flatten()) {
                                if !seen.insert(id.as_str()) {
                                    continue;
                                }
                                if let Some(who) = standing.active.get(id) {
                                    standing_ids.insert(id.as_str());
                                    out.push(format!("  {seat:<20} waits: {who}, {id}"));
                                } else if let Some(lanes) = standing.blocking.get(id) {
                                    standing_ids.insert(id.as_str());
                                    if let Some(reason) = settle_hold_reason(&standing, id) {
                                        out.push(format!("  {seat:<20} waits: {reason}, {id}"));
                                    } else {
                                        let noun = if lanes.len() == 1 { "standing lane" } else { "standing lanes" };
                                        out.push(format!("  {seat:<20} waits: {noun} {}, {id}", lanes.join(", ")));
                                    }
                                }
                            }
                        }
                        Err(why) => out.push(format!("  {seat:<20} waits: standing lanes did not read ({why})")),
                    }
                    out.extend(ledger.waits(seat, row).into_iter()
                        .filter(|(id, ..)| !standing_ids.contains(id.as_str()))
                        .map(|(id, _, why, _)| format!("  {seat:<20} waits: {why}, {id}")));
                    if let Some(node) = row.far.as_ref() {
                        out.extend(row.rows.iter().filter_map(|id| ledger.far_told(seat, id).map(|at| {
                            format!("  {seat:<20} told on {node}, {}, {id}", fleetd_infra::time::age_m_hm(now - at))
                        })));
                    }
                }
                out.splice(0..0, counted.query());
                for (seat, sample) in &samples {
                    if !hand_shown.contains(seat) {
                        let free = sample["free"].as_i64().or_else(|| Some(sample["cap"].as_i64()? - sample["running"].as_i64()?));
                        if free.is_some_and(|n| n > 0) {
                            let running = ledger.started(seat);
                            if let Some(until) = ledger.hand_hold(seat, None, &running, None, now) {
                                out.push(format!("  {seat:<20} {}", hand_hold_phrase(until)));
                            }
                        }
                    }
                    if let Some(held_brief) = sample.get("brief_held").and_then(Value::as_array) {
                        let items: Vec<String> = held_brief
                            .iter()
                            .filter_map(|item| {
                                let id = item.get("id").and_then(Value::as_str)?;
                                let owed = item.get("owed_by").and_then(Value::as_str).filter(|s| !s.is_empty());
                                Some(match owed {
                                    Some(who) => format!("{id} (owed by {who})"),
                                    None => id.to_owned(),
                                })
                            })
                            .collect();
                        if !items.is_empty() {
                            out.push(format!("  {seat:<20} held for a brief: {}", items.join(", ")));
                        }
                    }
                }
                out.extend(reading.iter().map(|(seat, line)| format!("  {seat:<20} {line}")));
                if let Some(rows) = &freed {
                    let rules = super::offer::Rules::of_root(&global);
                    let because = |id: &str, task: &Map<String, Value>| {
                        if let Some(why) = rules.held_why(task, now) {
                            return why;
                        }
                        let owner = task.get("owner").and_then(Value::as_str).unwrap_or("");
                        let Some(sample) = samples.get(owner) else {
                            return if owner.is_empty() { "it has no owner".to_owned() } else { format!("the starter reads no seat {owner}") };
                        };
                        if let Some(owed) = sample.get("brief_held").and_then(Value::as_array).and_then(|arr| {
                            arr.iter()
                                .find(|it| it.get("id").and_then(Value::as_str) == Some(id))
                                .map(|it| it.get("owed_by").and_then(Value::as_str).unwrap_or(""))
                        }) {
                            return if owed.is_empty() {
                                "held for a brief".to_owned()
                            } else {
                                format!("held for a brief (owed by {owed})")
                            };
                        }
                        if sample["under"] != true {
                            let why = sample["why"].as_str().map_or_else(String::new, |why| format!(" ({why})"));
                            return format!("{owner} has no free helper place{why}");
                        }
                        if let Some(why) = drain_why(&global, owner, now) {
                            return format!("{owner} takes no new row: {why}");
                        }
                        let ids = [id.to_owned()];
                        let standing = match ledger.standing_lanes_with_owners(owner, Some(&ids), helpers.as_ref(), active_helpers.as_ref(), lane_state.as_ref()) {
                            Ok(standing) => standing,
                            Err(why) => return format!("standing lanes did not read ({why})"),
                        };
                        if let Some(who) = standing.active.get(id) {
                            return format!("{who} works it with no start stamp");
                        }
                        if let Some(lanes) = standing.blocking.get(id) {
                            return format!("it stands on lane {}", lanes.join(", "));
                        }
                        state.seats.get(owner).and_then(|seat| ledger.waits(owner, seat).into_iter().find(|w| w.0 == id)).map_or_else(
                            || format!("{owner} has a free place and has started no helper on it"),
                            |w| w.2,
                        )
                    };
                    out.push(match rows() {
                        Ok(rows) => super::after::freed_line(&rows, now, &because),
                        Err(why) => format!("freed work: UNKNOWN, the task rows did not read ({why})"),
                    });
                }
                out
            }
        })
    };
    crate::books::register(bones.state_root(), "lane-fill", &reader);
    bones.project("lane-fill", 8, mount(Vec::new(), false, "seats under their lane budget with owned rows queued [--hours N: each seat's helpers of its width]", part(Job::Query(reader))))?;
    let nudge = Arc::new(Nudge { ledger: Ledger::under(global), waker: b.waker, tell: b.tell, lead: b.lead, launch: b.launch, alive: b.alive, hold: b.hold, worked: b.worked, brought: b.brought, helpers: b.helpers, active_helpers: b.active_helpers, lane_state: b.lane_state, passed_over: b.passed_over });
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each seat a window past its last nudge, typed or posted once",
        part(Job::Nudge(nudge, b.owed))))?;
    bones.mount(TICK, mount(vec![Input::Event(super::after::FREED.into()), Input::Event(super::after::READY.into())], true, "each named vendor-CLI seat's lane budget, running lanes and queued rows",
        part(Job::Tick(b.names, b.read, shortage))))
}

/// Clear the outside `works_for` mark of the specific headless helper that ended on `row` (never a sibling `-b` second try).
pub fn clear_ended_helper_outside_mark(global: &Path, seat: &str, row: &str) {
    let helper_id = fleetd_seats::duty::helper_agent_id(seat, row);
    if let Err(why) = fleetd_infra::outside::helper_over(global, seat, &helper_id) {
        eprintln!("lane-fill: helper {helper_id} ended on {row} and its outside mark stayed ({why})");
    }
}
