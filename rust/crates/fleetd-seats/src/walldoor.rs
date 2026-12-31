//! A provider refusal reroutes the work, it never holds it.
//!
//! ONE DOOR, four steps, each through a door fleet already has ([`Seams`]):
//! 1. REST until T (the wall plus `bones.seathealth.dated_wait_grace_s`, the reading's `wait_until`): the record
//!    `fleet seat rest SEAT --until T` writes ([`crate::wake::rest::mark`]), so nothing wakes it and no work is offered.
//! 2. REROUTE each in-flight lane the lane ledger holds for it that has not landed: one [ACT] row (branch, tip, worktree)
//!    to its rescuer and lead. Post its undone tasks to their project rooms without changing ownership.
//! 3. STOP it, unless it holds a queued land ticket ([`tickets_of`]), runs a turn, tool call or helper, or a census of
//!    these does not read: what holds it is named, nothing is stopped, and the door asks again on each later tick. A wall
//!    shorter than `bones.seathealth.wall_door_stop_min_s` only rests it.
//! 4. RESUME it at T from the door's own tick: the rest it wrote is ended (never one another hand wrote since: that one
//!    RELEASES the entry, and a hand that ends this one early releases it at that moment: [`Door::release`]), and a stopped
//!    seat is resumed with a first line, a running one typed that line. RESUMED means its model answered after the wall
//!    ([`Door::with_answered`]): until then the entry stays open and is tried again every `WALL_CONTINUE_RETRY_S`, and
//!    after five tries the entry is released and the lead told once. A new wall is a new entry.
//!
//! THE RECORD (`<global>/.state/wall-door.json`) holds one entry per seat, so a restart resumes on time and never rests,
//! reroutes or stops twice for one wall. An entry's `until` is the wall's identity, the page's stated date, which every
//! look at that page reads the same; `resume_at` is when its rest ends. The meter is read once, at entry, so a later
//! reading seconds apart, or none, moves nothing.

use crate::health::ApiReading;
use crate::recipe::{Lookup, Settings};
use crate::wake::{read, rest, Reader};
use fleetd_infra::fs::{create_private_dirs, LockGuard};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Seconds between looks after a wall-continue miss (120 s).
pub const WALL_CONTINUE_RETRY_S: i64 = 120;
/// Looks before the lead is paged once when a wall-continue turn misses.
pub const WALL_CONTINUE_MAX_MISSES: i64 = 5;
/// Seconds past a stated vendor reset before its turn is typed.
pub const WALL_CONTINUE_SKEW_S: i64 = 30;
/// Seconds within which two stated resets count as one wall (matches `fleetd_planner::publisher::RESET_TOLERANCE_S`).
pub const RESET_TOLERANCE_S: i64 = 300;
/// How long after a wall rest a non-Claude seat's write still counts as the walled turn's own, not progress past the wall (prior default of seats.wall_ran_past_grace_s).
pub const RAN_PAST_GRACE_DEFAULT_S: f64 = 120.0;
pub const LINE_DEFAULT: &str = "[fleet wall-wake] your wall reset at {reset} and nothing ran after it. Please continue the work you were doing, and re-arm your beacon if it is down.";
/// `seats.wall_continue_line`: the turn a wall's end types; `{reset}` is the stated reset's clock. Empty is the rollback.
pub const LINE_KEY: &str = "seats.wall_continue_line";
/// The waker's answers that END a wall's continue.
pub const CONTINUED: [&str; 4] = ["sent", "queued", "already", "running"];
/// The waker's answers no later look can change (`blind` / `stuck`): stop looking and page the lead once.
pub const FINAL: [&str; 2] = ["blind", "stuck"];
/// Machine sender a missed turn's page is written from.
pub const SENDER: &str = "wall-wake";
/// Shared typed-row key prefix: `wall-turn/<seat>@<int stated reset>`.
const TURN_LEAD: &str = "wall-turn/";

/// Wall-turn thresholds, each with its shipped default when its setting does not read.
#[derive(Debug, Clone, PartialEq)]
pub struct Knobs {
    pub line: String,
    pub retry_s: i64,
    pub max_misses: i64,
    pub skew_s: i64,
    pub tolerance_s: i64,
}

impl Knobs {
    /// The wall's continue turn: [`LINE_KEY`] when the home holds a string for it, [`LINE_DEFAULT`] when it holds none
    /// or anything else (an unreadable home is UNKNOWN and takes the default too, never a refusal of the wall).
    pub fn read(settings: &dyn Settings) -> Knobs {
        let line = match settings.setting(LINE_KEY) {
            Lookup::Value(Value::String(line)) => line,
            _ => LINE_DEFAULT.to_owned(),
        };
        Knobs { line, retry_s: WALL_CONTINUE_RETRY_S, max_misses: WALL_CONTINUE_MAX_MISSES, skew_s: WALL_CONTINUE_SKEW_S, tolerance_s: RESET_TOLERANCE_S }
    }

    /// Continue line with `{reset}` replaced by the stated reset's `HH:MMZ`, whitespace collapsed. Empty is off.
    pub fn line_for(&self, reset_at: f64) -> String {
        let at = if reset_at != 0.0 { crate::health::clock_hm(reset_at) } else { "its stated reset".to_owned() };
        self.line.replace("{reset}", &at).split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// The ONE typed-row key for a seat's turn at one stated reset.
pub fn turn_key(seat: &str, reset_at: f64) -> String {
    format!("{TURN_LEAD}{seat}@{}", reset_at.trunc() as i64)
}

/// Key of a turn already typed into `seat` for a stated reset within `slack` seconds of `reset_at`, else None.
pub fn typed_near(rows: &BTreeMap<String, Value>, seat: &str, reset_at: f64, slack: i64) -> Option<String> {
    let lead = format!("{TURN_LEAD}{seat}@");
    rows.keys().find(|key| {
        key.strip_prefix(&lead).and_then(|at| at.trim().parse::<i64>().ok()).is_some_and(|at| (at as f64 - reset_at).abs() <= slack as f64)
    }).cloned()
}

/// The pane waker a wall's continue types through (`panewake.resume` and its typed-row ledger).
pub trait Waker {
    /// Restore a pane watcher's original banner digest and reset on a door wake after restart.
    fn restore_told(&self, _seat: &str, _told: &str) {}
    /// `(status, detail)` of one guarded continue into `seat` under `key`; `Ok(None)` when it found no record or pane.
    fn resume(&self, seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String>;
    /// [`Waker::resume`] through the wall rest that began at `rest_at`, and through no other hold.
    fn ask(&self, seat: &str, line: &str, key: &str, _rest_at: f64) -> Result<Option<(String, String)>, String> { self.resume(seat, line, key) }
    /// The seat's typed-row ledger (an unreadable ledger is empty).
    fn typed_rows(&self, seat: &str) -> BTreeMap<String, Value>;
    fn relaunch(&self, _seat: &str) -> Result<Said, String> {
        Ok(Said { ok: false, words: "no seat domain is bound here, so nothing was restarted".to_owned() })
    }
}

/// One guarded continue look: `unbound` when no waker is bound, `off` for the rollback's empty line, `already` when a
/// turn for this stated reset is on the ledger; every other word is the waker's own.
pub fn type_continue(waker: Option<&dyn Waker>, seat: &str, line: &str, key: &str, reset_at: f64, slack: i64) -> (String, String) {
    let Some(waker) = waker else { return ("unbound".into(), "no pane waker is bound here".into()) };
    if line.is_empty() {
        return ("off".into(), format!("{LINE_KEY} is empty: no turn is typed (the rollback)"));
    }
    if let Some(typed) = typed_near(&waker.typed_rows(seat), seat, reset_at, slack) {
        return ("already".into(), format!("this wall's turn was already typed into its pane ({typed})"));
    }
    match waker.resume(seat, line, key) {
        Ok(Some(got)) => got,
        Ok(None) => ("skipped".into(), "the waker found no record or pane to type into".into()),
        Err(err) => ("skipped".into(), err),
    }
}

/// The lead a missed turn pages and the door it goes through: `deliver(to, text, key)`.
pub struct Pager<'a> {
    pub lead: &'a dyn Fn(&Map<String, Value>) -> Option<String>,
    pub deliver: &'a dyn Fn(&str, &str, &str) -> Result<(), String>,
}

/// Tell the seat's lead once that its wall ended and fleet could not type its turn -> the lead told, else None.
/// `off` and `unbound` page nobody.
#[allow(clippy::too_many_arguments)]
pub fn page_missed_turn(pager: Option<&Pager<'_>>, record: &Map<String, Value>, seat: &str, reset_at: f64, misses: i64, status: &str, detail: &str, key: &str) -> Option<String> {
    if matches!(status, "off" | "unbound") {
        return None;
    }
    let pager = pager?;
    let lead = (pager.lead)(record)?;
    let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let text = format!(
        "[fleet wall-wake] @{seat}'s wall reset at {}, but fleet could not type its continue turn ({misses} look(s); last: {status}: {detail}). It may sit idle: type into its pane or `fleet seat doctor {seat}`.",
        crate::health::clock_hm(reset_at)
    );
    (pager.deliver)(&lead, &text, key).ok().map(|()| lead)
}

/// One stated wall's owed turn (used by `wallfront` and short non-rested walls).
#[derive(Debug, Clone, PartialEq)]
pub struct Owed {
    pub key: String,
    pub reset_at: f64,
    pub next_at: f64,
    pub misses: i64,
    pub done: bool,
}

impl Owed {
    pub fn due(&self, now: f64) -> bool {
        !self.done && now >= self.next_at && now >= self.reset_at
    }
}

/// Whether two told keys (`<window>|<reset epoch>[|<digest>]`) name one wall within `slack` seconds.
pub fn same_wall(told: &str, key: &str, slack: i64) -> bool {
    let (old, new): (Vec<&str>, Vec<&str>) = (told.split('|').collect(), key.split('|').collect());
    if old.len() < 2 || new.len() < 2 || old[0] != new[0] {
        return false;
    }
    matches!((old[1].trim().parse::<i64>(), new[1].trim().parse::<i64>()), (Ok(a), Ok(b)) if slack >= 0 && a.abs_diff(b) <= slack as u64)
}

/// The turns stated walls owe, by seat.
#[derive(Debug, Clone, Default)]
pub struct Owing {
    pub owed: BTreeMap<String, Owed>,
}

impl Owing {
    pub fn owe(&mut self, seat: &str, key: &str, reset_at: f64, slack: i64, now: f64, knobs: &Knobs) {
        if !reset_at.is_finite() || reset_at <= now {
            return;
        }
        if self.owed.get(seat).is_some_and(|prior| prior.key == key || same_wall(&prior.key, key, slack)) {
            return;
        }
        self.owed.insert(seat.to_owned(), Owed { key: key.to_owned(), reset_at, next_at: reset_at + knobs.skew_s as f64, misses: 0, done: false });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restore(&mut self, seat: &str, key: &str, reset_at: f64, next_at: f64, misses: i64, now: f64, knobs: &Knobs) -> bool {
        let bound = reset_at + knobs.skew_s as f64 + knobs.retry_s as f64 * knobs.max_misses as f64;
        let sane = reset_at.is_finite() && reset_at > 0.0 && next_at.is_finite() && next_at >= reset_at && now.is_finite();
        if !sane || !(0..knobs.max_misses).contains(&misses) || now > bound {
            return false;
        }
        self.owed.insert(seat.to_owned(), Owed { key: key.to_owned(), reset_at, next_at, misses, done: false });
        true
    }

    pub fn continue_owed(&mut self, seat: &str, record: &Map<String, Value>, now: f64, knobs: &Knobs, waker: Option<&dyn Waker>, pager: Option<&Pager<'_>>) -> Option<(String, String, Option<String>)> {
        let owed = self.owed.get_mut(seat).filter(|o| o.due(now))?;
        let key = turn_key(seat, owed.reset_at);
        let (status, detail) = type_continue(waker, seat, &knobs.line_for(owed.reset_at), &key, owed.reset_at, knobs.tolerance_s);
        if CONTINUED.contains(&status.as_str()) {
            owed.done = true;
            return Some((status, detail, None));
        }
        owed.misses += 1;
        let quiet = matches!(status.as_str(), "unbound" | "off");
        if !quiet && !FINAL.contains(&status.as_str()) && owed.misses < knobs.max_misses {
            owed.next_at = now + knobs.retry_s as f64;
            return Some((status, detail, None));
        }
        owed.done = true;
        let lead = page_missed_turn(pager, record, seat, owed.reset_at, owed.misses, &status, &detail, &format!("wall-turn-missed:{key}"));
        Some((status, detail, lead))
    }
}

/// What holds a seat now (the one wall reader, reading `seat-rest`, `wall-door.json`, and freeze records).
#[derive(Debug, Clone, PartialEq)]
pub enum Hold {
    /// Its rest record, not ended and not past its `until` (an owner's pause, a hand's or the wall door's wall rest).
    Rest(rest::RestRecord),
    /// Its freeze record, not past its `until`.
    Freeze(crate::lifecycle::FreezeRecord),
}

/// A seat's wall at one instant.
#[derive(Debug, Clone, PartialEq)]
pub enum WallState {
    /// Held now, until `resume_at` (None: open-ended or UNKNOWN).
    Open { resume_at: Option<f64>, hold: Hold },
    /// Its rest's date has passed and no hand ended it: the wall's close is owed.
    Due { confirmed: bool, rest: rest::RestRecord },
    /// No rest or freeze stands.
    Closed,
}

/// The records [`wall_state`] reads: `seat-rest`, `wall-door.json`, and optional freeze records.
#[derive(Clone, Copy)]
pub struct Records<'a> {
    pub global: &'a Path,
    pub freeze_dir: Option<&'a str>,
    pub rest_dir: Option<&'a Path>,
    pub passes: Option<&'a dyn Fn(&rest::RestRecord) -> bool>,
}

impl<'a> Records<'a> {
    pub fn global(global: &'a Path) -> Records<'a> {
        Records { global, freeze_dir: Some(crate::lifecycle::FREEZE_RECORD_DIR), rest_dir: None, passes: None }
    }
}

/// THE ONE WALL READER: `seat`'s wall at `now`, from its rest record, `wall-door.json` and its freeze record.
pub fn wall_state(at: &Records<'_>, seat: &str, now: f64) -> Result<WallState, String> {
    let mut due = None;
    let rested = match at.rest_dir {
        Some(dir) => read::rest_record_in(dir, seat),
        None => read::rest_record(at.global, seat),
    };
    match rested {
        Reader::Unknown(why) => return Err(format!("its rest record does not read: {why}")),
        Reader::Read(r) if r.ended.is_none() && at.passes.is_none_or(|passes| !passes(&r)) => {
            if !rest::over(&r, now) {
                return Ok(WallState::Open { resume_at: r.until, hold: Hold::Rest(r) });
            }
            due = Some(r);
        }
        _ => {}
    }
    if let Some(dir) = at.freeze_dir {
        match crate::lifecycle::read_freeze(at.global, dir, seat) {
            (_, Some(why)) => return Err(format!("its freeze record does not read: {why}")),
            (Some(f), None) if !f.until.is_some_and(|u| u <= now) => {
                return Ok(WallState::Open { resume_at: f.until, hold: Hold::Freeze(f) });
            }
            _ => {}
        }
    }
    Ok(match due {
        Some(rest) => WallState::Due { confirmed: dated_by_door(at.global, seat, &rest), rest },
        None => WallState::Closed,
    })
}

fn dated_by_door(global: &Path, seat: &str, rested: &rest::RestRecord) -> bool {
    Door::new(global).held().and_then(|held| held.get(seat).and_then(Value::as_object).cloned()).is_some_and(|entry| {
        open(&entry) && num(&entry, "rest_at") == Some(rested.at)
    })
}

/// Outcome of [`Door::unpark`].
#[derive(Debug, Clone, PartialEq)]
pub enum Unparked {
    Released { id: String, until: f64 },
    Unchanged { state: String },
}

pub const RECORD: &str = "wall-door.json";
/// Who the rest record names, and the role a derived rest writes.
pub const BY: &str = "seat-health wall door";
pub const ROLE: &str = "derived";
pub const ENABLED_KEY: &str = "bones.seathealth.wall_door";
/// Shortest wall (seconds ahead) that enters the wall door rather than a short waiting continue.
pub const WALL_DOOR_MIN_DEFAULT_S: f64 = 1800.0;
pub const LOOK_KEY: &str = "bones.seathealth.look_s";
/// Whether the door's tick resumes a hand's wall rest ([`Door::adopt`]) at its date (default on; off is the rollback).
pub const HAND_KEY: &str = "seats.wall_rest_resume";
/// The shortest wall (from its page to its rest's end) at which the door stops the seat's process, not only rests
/// it.
const STOP_MIN_DEFAULT_S: f64 = 5400.0;
/// How long a wall's rest must have held, with no served turn, before the seat's work is offered to others (300 s).
/// 0 offers it at once (tests).
pub const COVER_AFTER_DEFAULT_S: f64 = 300.0;
/// The shortest wall (its page to its rest's end) that moves everything unfinished; a shorter one the door opens for moves
/// only what something waits on.
pub const MOVE_ALL_KEY: &str = "seats.wall_move_all_min_s";
const MOVE_ALL_DEFAULT_S: f64 = 3600.0;
/// How long a pool seat rests before its pool is asked again, while another account has room or the pool does not read.
const POOL_LOOK_DEFAULT_S: f64 = 300.0;
/// [`Door::post_rows`]' answer for a seat that owes no open task.
const NOTHING_POSTED: &str = "0 open task(s) posted for cover";
const DATED_WAIT_GRACE_DEFAULT_S: f64 = 60.0;
/// A seat entry's owed wall turn ([`Door::owed`], [`Door::keep_owed`]): `{key, reset_at, next_at, misses}`.
pub const OWED_FIELD: &str = "owed_turn";
/// What a hand's wall rest's seat reads at its date: the end of the latest window its own pool's meter still reads spent
/// (its reset plus the grace), None when none reads spent or none reads; and whether its process is proven stopped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HandLook {
    pub spent_until: Option<f64>,
    pub stopped: bool,
}
pub type HandFn<'a> = dyn Fn(&str, f64) -> HandLook + 'a;

/// Whether a seat's model answered since an instant, in the reader's words ([`Door::with_answered`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// A model turn that is no error ran after it.
    Answered(String),
    /// The seat's records read, and none did.
    Not(String),
    /// No record of this seat says.
    Unread(String),
}
/// `(seat, since, now)` -> [`Answer`].
pub type AnsweredFn = std::sync::Arc<dyn Fn(&str, f64, f64) -> Answer + Send + Sync>;

/// What the pool of the switched fleet home says beside the account a seat was refused on.
#[derive(Debug, Clone, PartialEq)]
pub enum PoolLook {
    /// The refused account itself reads room, in a reading newer than the refusal.
    Active(String),
    /// Another account of the pool has room.
    Room(String),
    /// Every other account is at its limit; the soonest of them works again then (infinite when no other can take a seat).
    Walled(f64),
}
/// `(the refused account, when it refused, now)` -> [`PoolLook`], or why the pool does not read.
pub type PoolFn = std::sync::Arc<dyn Fn(&str, f64, f64) -> Result<PoolLook, String> + Send + Sync>;

/// Freeze seam: `(seat, until, because, now)` -> `Ok(true)` frozen, `Ok(false)` no cgroup slice, `Err` refused.
pub type FreezeFn = std::sync::Arc<dyn Fn(&str, f64, &str, f64) -> Result<bool, String> + Send + Sync>;
/// Retained-freeze check after a freeze refusal: `Ok(true)` record still stands, `Ok(false)` clean refusal.
pub type FreezeRetainedFn = std::sync::Arc<dyn Fn(&str) -> Result<bool, String> + Send + Sync>;
/// Thaw seam: `(seat, now)` -> `Ok(true)` thawed (or not frozen), `Ok(false)` / `Err` thaw unproven or failed.
pub type ThawFn = std::sync::Arc<dyn Fn(&str, f64) -> Result<bool, String> + Send + Sync>;

/// Optional cgroup freeze/thaw hooks bound onto [`Door`] (`walldoor` step 3 hold and step 4 release/wake).
#[derive(Clone)]
pub struct FreezerSeam {
    pub freeze: FreezeFn,
    pub retained: FreezeRetainedFn,
    pub thaw: ThawFn,
}

/// Outcome of carrying a live `wall_park` episode into `walldoor` ([`Door::carry_over_wall_park`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarryOver {
    /// Carried into a `walldoor` rest record and open `wall-door.json` entry.
    Adopted,
    /// Seat already holds a standing rest (e.g. an owner's pause); left untouched and tombstoned.
    KeptStandingRest,
    /// `wall-door.json` already holds an open entry for the seat.
    AlreadyHeld,
}

/// Seat -> the login its running process is proven to use and how, or why it is UNKNOWN ([`crate::served::running_login`]).
pub(crate) type LoginFn<'a> = dyn Fn(&str) -> Result<(String, String), String> + 'a;

/// How the door sees a seat beyond its own record: the home its record names now, and the login its running process is
/// proven to use ([`crate::served::running_login`]).
#[derive(Clone, Copy)]
pub(crate) struct Sight<'a> {
    pub home: &'a SeatHomeFn<'a>,
    pub login: &'a LoginFn<'a>,
    /// How a model answered the seat after a time, None when nothing shows it ([`crate::served::answered_since`]).
    pub served: &'a dyn Fn(&str, f64) -> Option<String>,
}

/// When a pool seat is looked at again ([`Door::pool_end`]).
struct PoolEnd { until: f64, polling: bool, source: &'static str, because: String, active: bool }

/// Whether an entry's home moved off the account it is walled on ([`Door::moved_off`]).
#[derive(Debug, Clone, PartialEq)]
enum Moved {
    No,
    /// It moved, and which login the seat's process uses is UNKNOWN, because of this.
    Unproven(String),
    /// (home, the walled account, the account it names now), the seat's process proven off the walled one.
    Off(String, String, String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub ok: bool,
    pub words: String,
}

pub type LanesFn<'a> = dyn Fn(&str) -> (Vec<Value>, Option<String>) + 'a;
pub type TicketsFn<'a> = dyn Fn(&str) -> (Option<Vec<String>>, Option<String>) + 'a;
pub type VerbFn<'a> = dyn Fn(&str, &str) -> Result<Said, String> + 'a;
pub type QuietFn<'a> = dyn Fn(&str, &str) -> String + 'a;
/// `(cli, window, now)` -> the reset the meter of the pool that CLI's login on this host draws names for its spent
/// `window` (`5h`, `daily`, `weekly`, `monthly`), or why that reading is not one to rest a seat by.
pub type MeterFn<'a> = dyn Fn(&str, &str, f64) -> Result<f64, String> + 'a;
pub(crate) type SeatHomeFn<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// One wall as its error page states it. `until` is the reading's `wait_until` and names the wall: every look at one page
/// reads the same instant. `meter` is asked once, when the wall is entered: its end by the seat's own pool's meter, grace
/// included, or why the stated wait stands. `login` is the config home the seat starts on and the account that home's login
/// names when the wall is entered, `(home, account)`: the wall is that account's, so its rest ends when the home moves off it.
#[derive(Clone, Copy)]
pub struct Wall<'a> {
    pub until: f64,
    pub reading: &'a str,
    pub since: f64,
    pub meter: &'a dyn Fn() -> Result<f64, String>,
    pub login: Option<(&'a str, &'a str)>,
    pub refused_at: Option<f64>,
}

/// The doors the wall door goes through. `lanes(seat)` -> (rows, why); `tickets(seat)` -> (ids, why); `stop(seat,
/// reason)` and `resume(seat, first line)` are the seat domain's verbs (unbound: the seat is not stopped); `quiet(seat,
/// because)` the shared rest door; `tell(seat, text, key)` pages the seat's rescuer and lead. `hands(seat, now)` reads a hand's
/// wall rest's seat at its date (unbound: `seats.wall_rest_resume` is off, and a hand's wall rest is left alone).
#[derive(Clone, Copy)]
pub struct Seams<'a> {
    pub lanes: &'a LanesFn<'a>,
    pub tickets: &'a TicketsFn<'a>,
    pub stop: Option<&'a VerbFn<'a>>,
    pub resume: Option<&'a VerbFn<'a>>,
    pub waker: Option<&'a dyn Waker>,
    pub quiet: Option<&'a QuietFn<'a>>,
    pub tell: &'a dyn Fn(&str, &str, &str),
    pub hands: Option<&'a HandFn<'a>>,
}

/// The words the door's rest for a prepaid key at EMPTY begins with.
pub(crate) const CREDIT_USED: &str = "its prepaid credit is used up";
/// What an entry's `refilled` holds when the ledger, not a meter, says it may come back.
const CREDIT_BACK: &str = "the ledger holds its key empty no longer";


/// A dated credit wall.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CreditRest {
    pub since: f64,
    pub until: f64,
    pub retry_after_renewal: Option<f64>,
    pub refused_at: Option<f64>,
}

/// Each readable key's wall by seat; None means open, absence means unknown.
pub type CreditFn = std::sync::Arc<dyn Fn(f64) -> BTreeMap<String, Option<CreditRest>> + Send + Sync>;

pub fn opens(enabled: bool, min_s: f64, reading: &ApiReading, now: f64) -> Option<f64> {
    if reading.remedy.as_deref() != Some("continue") { return None; }
    eligible(enabled, min_s, reading.wait_until?, now)
}

pub(crate) fn eligible(enabled: bool, min_s: f64, until: f64, now: f64) -> Option<f64> {
    (enabled && now.is_finite() && min_s.is_finite() && until.is_finite() && until - now >= min_s).then_some(until)
}

#[derive(Clone)]
pub struct Door {
    global_dir: PathBuf,
    path: PathBuf,
    rows: Option<(crate::healthtick::RowsFn, crate::duty::RoomNotice)>,
    stood_down: Option<crate::healthtick::StoodDownFn>,
    answered: Option<AnsweredFn>,
    pool: Option<PoolFn>,
    freezer: Option<FreezerSeam>,
    meters: Option<(MetersFn, SetterFn)>,
    credit: Option<CreditFn>,
    cover_after_s: Option<f64>,
}

/// `now` -> each seat the planner's mode picture puts on a meter: (percent left, when that reading was taken).
pub type MetersFn = std::sync::Arc<dyn Fn(f64) -> std::collections::BTreeMap<String, (f64, f64)> + Send + Sync>;
/// `(who set a rest, text, key)`: told when that rest ends before its date.
pub type SetterFn = std::sync::Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

/// How long a hand on the door's record waits for another: its tick may be typing a seat's first line under the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

fn num(entry: &Map<String, Value>, key: &str) -> Option<f64> {
    entry.get(key).and_then(Value::as_f64)
}

fn open(entry: &Map<String, Value>) -> bool {
    entry.get("resumed").is_none_or(Value::is_null) && entry.get("released").is_none_or(Value::is_null)
}

fn open_credit(entry: &Map<String, Value>) -> bool {
    open(entry) && entry.get("reading").and_then(Value::as_str).is_some_and(|r| r.starts_with(CREDIT_USED))
}

pub fn entry_open(entry: Option<&Map<String, Value>>) -> bool {
    entry.is_some_and(open)
}

pub fn entry_released_after(entry: Option<&Map<String, Value>>, refused_at: Option<f64>) -> bool {
    refused_at.is_some_and(|refused| {
        entry.is_some_and(|e| num(e, "released").is_some_and(|at| at >= refused))
    })
}

/// Live claimsbook leases held by `seat` at `now`, sorted (`fleetd_infra::claimsbook`), or why the book did not read.
pub(crate) fn held_leases(global: &Path, seat: &str, now: f64) -> Result<Vec<String>, String> {
    let path = fleetd_infra::claimsbook::path(global)?;
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Value::Object(book) = fleetd_infra::json::decode_strict(&raw).map_err(|e| format!("{}: {e}", path.display()))? else {
        return Err(format!("{}: claims book is not a JSON object", path.display()));
    };
    let mut held = Vec::new();
    for (resource, grant) in book.iter().filter(|(k, _)| k.as_str() != "_fence") {
        let Some(row) = grant.as_object() else { return Err(format!("{}: malformed grant for {resource}", path.display())); };
        if row.get("exp_wall").is_some_and(|w| w.as_f64().is_none_or(|f| !f.is_finite())) {
            return Err(format!("{}: non-finite exp_wall for {resource}", path.display()));
        }
        if row.get("holder").and_then(Value::as_str) == Some(seat) && fleetd_infra::claimsbook::live(grant, now) {
            held.push(resource.clone());
        }
    }
    held.sort();
    Ok(held)
}

/// Concise clause naming live claimsbook leases held by `seat`, or `UNKNOWN` if unreadable; `None` when none are held.
pub(crate) fn lease_note(global: &Path, seat: &str, now: f64) -> Option<String> {
    match held_leases(global, seat, now) {
        Ok(list) if list.is_empty() => None,
        Ok(list) => Some(format!("holds live lease(s): {}", list.join(", "))),
        Err(why) => Some(format!("live leases UNKNOWN ({why})")),
    }
}

/// Whether the entry's seat keeps its process and is only watched ([`Door::enter_watch`], [`Door::enter_pane`]).
pub(crate) fn watch_only(entry: &Map<String, Value>) -> bool {
    entry.get("watch_only").and_then(Value::as_bool) == Some(true)
}

/// The hand whose wall rest the entry holds ([`Door::adopt`]), None for the door's own.
fn hand(entry: &Map<String, Value>) -> Option<&str> {
    entry.get("hand").and_then(Value::as_str)
}

/// Who wrote the rest the entry holds now: the hand's, until the door carries it to its pool's reset.
fn holder(entry: &Map<String, Value>) -> String {
    entry.get("by").and_then(Value::as_str).unwrap_or(BY).to_owned()
}

/// When an entry's rest ends: the date it was rested by, which is its page's `until` unless its pool's meter dated it.
fn wall_end(entry: &Map<String, Value>) -> f64 {
    num(entry, "resume_at").or_else(|| num(entry, "until")).unwrap_or(0.0)
}

/// An entry's kept owed turn ([`OWED_FIELD`]); one that does not read whole is none (a half-read debt types nothing).
fn owed_of(doc: &Value) -> Option<Owed> {
    let field = |k: &str| doc.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
    Some(Owed {
        key: doc.get("key").and_then(Value::as_str).filter(|k| !k.is_empty())?.to_owned(),
        reset_at: field("reset_at").filter(|at| *at > 0.0)?,
        next_at: field("next_at")?,
        misses: doc.get("misses").and_then(Value::as_i64).filter(|m| *m >= 0)?,
        done: false,
    })
}

/// Parse a non-negative `state_age` span (`0s`, `45s`, `4m`, `3h12m`) into seconds.
fn parse_state_age_s(text: &str) -> Option<f64> {
    let mut left = text.trim();
    if left.is_empty() {
        return None;
    }
    let mut total = 0.0;
    while !left.is_empty() {
        let digits = left.find(|c: char| !c.is_ascii_digit()).unwrap_or(left.len());
        if digits == 0 {
            return None;
        }
        let n: f64 = left[..digits].parse().ok()?;
        left = &left[digits..];
        let unit = left.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(left.len());
        total += n * match &left[..unit] {
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        left = left[unit..].trim_start();
    }
    total.is_finite().then_some(total)
}

fn pane_writing_after_wall(status: &str, detail: &str, wall_at: f64, now: f64) -> Option<f64> {
    if status != "running" || !wall_at.is_finite() || !now.is_finite() || now < wall_at {
        return None;
    }
    let age_str = detail.trim().strip_prefix("its pane wrote output ")?.strip_suffix(" ago")?;
    let age_s = parse_state_age_s(age_str)?;
    let wrote_at = now - age_s;
    (wrote_at >= wall_at).then_some(wrote_at)
}

/// Close `entry`: its seat is back, by `did`; its lead is told once. -> the line.
fn resumed(seams: &Seams<'_>, entry: &mut Map<String, Value>, seat: &str, did: &str, now: f64) -> String {
    entry.insert("resumed".into(), json!(now));
    entry.insert("resume_said".into(), json!(did));
    let (until, since) = (rest::epoch_ts(wall_end(entry)), num(entry, "since").unwrap_or(0.0) as i64);
    let passed = match (entry.get("moved_to").and_then(Value::as_str), entry.get("home").and_then(Value::as_str)) {
        (Some(onto), home) => format!("wall is gone before {until}: its home {} moved off {}, onto {onto}", home.unwrap_or("UNKNOWN"), entry.get("account").and_then(Value::as_str).unwrap_or("the account before it")),
        (None, _) => format!("wall passed at {until}"),
    };
    (seams.tell)(seat, &format!("[fleet wall door] @{seat}'s {passed}: {did}."), &format!("bones/wall-door/{seat}@{since}/resume"));
    format!("{seat}: wall door {did}")
}

/// How many times the door tried to resume the entry's seat ([`Door::tick`]) without an answer yet.
fn tries(entry: &Map<String, Value>) -> i64 {
    entry.get("resume_tries").and_then(Value::as_i64).unwrap_or(0)
}

/// Why the door let a seat go without resuming it, on its entry.
fn let_go(entry: &mut Map<String, Value>, why: &str, now: f64) {
    entry.insert("released".into(), json!(now));
    entry.insert("release_why".into(), json!(why));
}

fn unfinished(row: &Map<String, Value>) -> bool {
    let word = |key: &str| row.get(key).and_then(Value::as_str);
    !matches!(word("state"), Some("done" | "abandoned")) && matches!(word("status"), Some("open" | "in_progress"))
}

/// Whether `text` names `word` whole: `task/1` is not named by `task/12`, nor lane `a` by `a-b`.
fn names(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '/');
    !word.is_empty() && text.match_indices(word).any(|(at, _)| !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part))
}

/// Whether another unfinished row waits on `name`: its `--after` (until freed) or its `--waits-for` words name it.
/// `not_of` leaves that seat's own rows out (a lane it "asked" itself for is asked by nobody).
fn waited_on(rows: &BTreeMap<String, std::sync::Arc<Map<String, Value>>>, name: &str, not_of: Option<&str>) -> bool {
    rows.iter().any(|(id, row)| {
        let text = |key: &str| row.get(key).and_then(Value::as_str);
        let after = row.get("after_freed").is_none_or(Value::is_null)
            && row.get("after").and_then(Value::as_array).into_iter().flatten().any(|item| item.as_str() == Some(name));
        id != name && unfinished(row) && !not_of.is_some_and(|seat| text("owner").is_some_and(|o| o.trim().eq_ignore_ascii_case(seat)))
            && (after || text("waits_for").is_some_and(|words| names(words, name)))
    })
}

/// Only the current holder needs cover. As in IdleIndex, a claim can hold an ownerless row;
/// unlike a workload count, a handoff to another claimant must not ask for cover again.
fn needs_cover(row: &Map<String, Value>, seat: &str) -> bool {
    // The union also projects goals as in_progress. Legacy tasks need not carry a kind.
    let word = |key: &str| row.get(key).and_then(Value::as_str);
    if !matches!(word("kind"), None | Some("" | "task")) || !unfinished(row) { return false; }
    let mut mine = row.get("owner").and_then(Value::as_str).is_some_and(|s| s.trim().eq_ignore_ascii_case(seat));
    for mark in row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if let Some((kind, who)) = mark.split_once(':') {
            if kind.eq_ignore_ascii_case("claimed") {
                if !who.eq_ignore_ascii_case(seat) { return false; }
                mine = true;
            }
        }
    }
    mine
}

impl Door {
    pub fn new(global_dir: &Path) -> Door {
        Door { global_dir: global_dir.to_owned(), path: global_dir.join(".state").join(RECORD), rows: None, stood_down: None, answered: None, pool: None, freezer: None, meters: None, credit: None, cover_after_s: None }
    }

    /// Override how long a wall's rest waits before offering work to others (default [`COVER_AFTER_DEFAULT_S`] = 300 s; tests).
    pub fn with_cover_after(mut self, s: f64) -> Self {
        self.cover_after_s = Some(s.max(0.0));
        self
    }

    /// Bind optional cgroup freeze/thaw hooks so step 3 can hold a seat in its cgroup and step 4 / release thaws it.
    pub fn with_freezer(mut self, freezer: FreezerSeam) -> Self {
        self.freezer = Some(freezer);
        self
    }

    /// Thaw `seat` when a cgroup freeze was taken: uses the bound [`FreezerSeam`] when present, else falls back to
    /// [`crate::freezer::thaw`] over this global dir so early `fleet seat rest --end` never leaves a seat frozen.
    fn thaw_seat(&self, seat: &str, now: f64) -> Result<bool, String> {
        if let Some(f) = &self.freezer {
            return (f.thaw)(seat, now);
        }
        let knobs = crate::freezer::Knobs::read(&self.global_dir);
        match crate::freezer::thaw(&knobs, seat, Some(BY), now)? {
            crate::freezer::Thawed::Unproven(why) => Err(why),
            _ => Ok(true),
        }
    }

    /// Step 3 hold: try cgroup freeze first when bound; fall back to [`Self::stop_step`] on no slice or clean refusal.
    /// -> `(frozen, stopped, tickets, hold_kind, freeze_why, words)`.
    fn hold_step(&self, seams: &Seams<'_>, seat: &str, until: f64, because: &str, length: f64, now: f64) -> (bool, bool, Vec<String>, &'static str, Option<String>, String) {
        let mut freeze_why = None;
        if let Some(f) = &self.freezer {
            match (f.freeze)(seat, until, because, now) {
                Ok(true) => return (true, false, Vec::new(), "freeze", None, "frozen in its cgroup".to_owned()),
                Ok(false) => {}
                Err(why) => {
                    let msg = if why.is_empty() { "the freeze refused with no stated reason".to_owned() } else { why };
                    match (f.retained)(seat) {
                        Ok(false) => freeze_why = Some(msg),
                        Ok(true) => return (true, false, Vec::new(), "freeze", Some(msg.clone()), format!("not stopped: freeze custody retained after refusal ({msg})")),
                        Err(err) => return (true, false, Vec::new(), "freeze", Some(format!("{msg}; {err}")), format!("not stopped: freeze custody UNKNOWN after refusal ({msg}; {err})")),
                    }
                }
            }
        }
        let (stopped, tickets, said) = self.stop_step(seams, seat, because, length);
        (false, stopped, tickets, if stopped { "stop" } else { "watch" }, freeze_why, said)
    }

    /// Bind the reader of the switched fleet home's account pool. Unbound, the pool reads UNKNOWN.
    pub fn with_pool(mut self, read: PoolFn) -> Self {
        self.pool = Some(read);
        self
    }

    /// Bind the seat-health task fold and project-room writer only on the mounted door.
    pub fn with_rows(mut self, read: crate::healthtick::RowsFn, post: crate::duty::RoomNotice) -> Self {
        self.rows = Some((read, post));
        self
    }

    pub fn with_stood_down(mut self, held: crate::healthtick::StoodDownFn) -> Self {
        self.stood_down = Some(held);
        self
    }

    /// Bind the ledger's reading of the prepaid keys ([`CreditFn`]).
    pub fn with_credit(mut self, read: CreditFn) -> Self {
        self.credit = Some(read);
        self
    }

    pub(crate) fn empty_credit(&self, now: f64) -> BTreeMap<String, Option<CreditRest>> {
        self.credit.as_ref().map_or_else(BTreeMap::new, |read| read(now))
    }

    /// The automatic prepaid wake owns the turn until the door records an answer or releases it.
    /// `tick_due` ends the rest *before* typing, so neither the rest nor its deadline says this.
    pub fn owes_credit_turn(&self, seat: &str) -> bool {
        self.held_shared().is_some_and(|held| {
            held.get(seat).and_then(Value::as_object).is_some_and(|e| hand(e).is_none() && open_credit(e))
        })
    }

    /// CREDIT BACK BEFORE THE RENEWAL: a rest this door wrote for an empty key is due now once the ledger READS that key
    /// as empty no longer (another request of it was served, or its budget word was renewed). An unread key ends nothing.
    pub(crate) fn topped_up(&self, credit: &BTreeMap<String, Option<CreditRest>>, grace_s: f64, now: f64) -> Vec<String> {
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return vec![format!("wall door: {why}")] };
        let Some(mut held) = self.held() else { return Vec::new() };
        let mut lines = Vec::new();
        for (seat, entry) in held.iter_mut() {
            let Some(entry) = entry.as_object_mut().filter(|e| open_credit(e)) else { continue };
            let Some(wall) = credit.get(seat) else { continue };
            if let Some(wall) = wall {
                // A fresh refusal answered the last wake. Retire its unanswered-line retry BEFORE tick;
                // the ordinary entry pass below will write the next wall, unless a hand owns the rest.
                if tries(entry) > 0 && num(entry, "resume_from").is_some_and(|at| wall.since >= at)
                    && entry.get("frozen") != Some(&Value::Bool(true)) {
                    let_go(entry, "the vendor refused the new request", now);
                    lines.push(format!("{seat}: wall door: the vendor refused the new request"));
                } else if tries(entry) == 0 && wall.retry_after_renewal.is_some()
                    && num(entry, "resume_at").is_some_and(|at| at > wall.until) {
                    // A previous version may already have rested this key for the whole month.
                    entry.insert("resume_at".into(), json!(wall.until));
                    lines.push(format!("{seat}: wall door: ask again at {}", rest::epoch_ts(wall.until)));
                }
                continue;
            }
            // At the renewal itself the rest keeps its grace.
            if tries(entry) != 0 || !num(entry, "resume_at").is_some_and(|at| at > now)
                || !num(entry, "until").is_some_and(|until| now < until - grace_s) { continue; }
            entry.insert("refilled".into(), json!(CREDIT_BACK));
            entry.insert("resume_at".into(), json!(now));
            lines.push(format!("{seat}: wall door: {CREDIT_BACK}, so its rest ends now"));
        }
        match if lines.is_empty() { Ok(()) } else { self.save(&held) } {
            Ok(()) => lines,
            Err(why) => vec![format!("wall door: its record did not write ({why})")],
        }
    }

    /// Bind the reader of a seat's own answer, so `resumed` means the seat ran a model turn after its wall. Unbound, the
    /// door can know no more than that its line went in, and says that.
    pub fn with_answered(mut self, read: AnsweredFn) -> Self {
        self.answered = Some(read);
        self
    }

    /// Bind the planner's mode picture (seat, its meter, percent left) and the line to whoever set a hand rest. Unbound,
    /// wall rests wait for their date ([`Self::refilled_for`]).
    pub fn with_meters(mut self, read: MetersFn, setter: SetterFn) -> Self {
        self.meters = Some((read, setter));
        self
    }

    pub(crate) fn refilled_for(&self, seams: &Seams<'_>, hands_on: bool, now: f64) -> Vec<String> {
        let Some((read, setter)) = &self.meters else { return Vec::new() };
        let owners = rest::owner_names(&self.global_dir);
        let waits = |e: &Map<String, Value>| {
            open(e)
                && tries(e) == 0
                && (hands_on || hand(e).is_none())
                && !hand(e).is_some_and(|by| rest::is_owner_name(by, &owners))
                && e.get("pooled").and_then(Value::as_bool) != Some(true)
                && e.get("no_rest").and_then(Value::as_bool) != Some(true)
                && num(e, "resume_at").is_some_and(|at| at > now)
        };
        if !self.held().is_some_and(|held| held.values().any(|e| e.as_object().is_some_and(waits))) {
            return Vec::new();
        }
        // Read outside the lock: the picture is the whole fleet's.
        let meters = read(now);
        if meters.is_empty() {
            return Vec::new();
        }
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return vec![format!("wall door: {why}")] };
        let Some(mut held) = self.held() else { return vec!["wall door: its record does not read".into()] };
        let (mut requests, mut changed) = (Vec::new(), false);
        for (seat, entry) in held.iter_mut() {
            let Some(entry) = entry.as_object_mut().filter(|e| waits(e)) else { continue };
            let Some(&(left, at)) = meters.get(seat).filter(|(left, at)| left.is_finite() && at.is_finite() && *at <= now) else { continue };
            if left <= 0.0 {
                changed |= entry.remove("meter_room_at").is_some() | (entry.insert("meter_spent_at".into(), json!(at)) != Some(json!(at)));
                continue;
            }
            let since = num(entry, "since").unwrap_or(now);
            if at <= since || !num(entry, "meter_spent_at").is_some_and(|spent| at > spent) {
                continue;
            }
            match num(entry, "meter_room_at") {
                None => {
                    entry.insert("meter_room_at".into(), json!(at));
                    changed = true;
                }
                Some(first) if at > first && matches!(read::rest_record(&self.global_dir, seat), Reader::Read(r) if r.ended.is_none() && r.by == holder(entry) && Some(r.at) == num(entry, "rest_at")) => {
                    let was = rest::epoch_ts(wall_end(entry));
                    let left = format!("{left:.0} percent");
                    let said = format!("[fleet wall door] @{seat}: early resume requested before {was}; its meter reads {left} left.");
                    let key = format!("bones/wall-door/{seat}@{}/refilled", since as i64);
                    requests.push((seat.clone(), hand(entry).filter(|b| !b.is_empty()).map(str::to_owned), said, key));
                    entry.insert("refilled".into(), json!(left));
                    entry.insert("resume_at".into(), json!(now));
                    changed = true;
                }
                Some(_) => {}
            }
        }
        if changed {
            if let Err(why) = self.save(&held) {
                return vec![format!("wall door: its record did not write ({why})")];
            }
        }
        drop(_held_lock);
        let mut lines = Vec::new();
        for (seat, by, said, key) in requests {
            (seams.tell)(&seat, &said, &key);
            if let Some(by) = by {
                setter(&by, &said, &format!("{key}/setter"));
            }
            lines.push(said);
        }
        lines
    }

    /// One of the host's own overrides, a number at least 0, else the shipped default.
    fn number(&self, key: &str, default: f64) -> f64 {
        crate::duty::read_settings_cached(&self.global_dir).ok()
            .and_then(|s| s.get(key).and_then(Value::as_f64)).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default)
    }

    /// Step 3 for a wall `length` seconds long: (stopped, the queued land tickets that hold it, the words).
    fn stop_step(&self, seams: &Seams<'_>, seat: &str, because: &str, length: f64) -> (bool, Vec<String>, String) {
        let (tickets, tickets_why) = (seams.tickets)(seat);
        let tickets = tickets.unwrap_or_default();
        let min = STOP_MIN_DEFAULT_S;
        let (stopped, said) = if let Some(why) = &tickets_why {
            (false, format!("not stopped: its land tickets did not read ({why})"))
        } else if !tickets.is_empty() {
            (false, format!("not stopped: it holds queued land ticket(s) {}, which a stop would orphan", tickets.join(", ")))
        } else if length < min {
            (false, format!("not stopped: its wall is {} s, shorter than wall door stop min ({} s), so it only rests", length as i64, min as i64))
        } else if let Some(stop) = seams.stop {
            match stop(seat, because) {
                Ok(said) => (said.ok, if said.words.is_empty() { (if said.ok { "stopped" } else { "?" }).to_owned() } else { said.words }),
                Err(why) => (false, format!("the stop failed ({why})")),
            }
        } else {
            (false, "not stopped: no seat domain is bound here".to_owned())
        };
        (stopped, tickets, said)
    }

    /// Whether the door still owes `entry`'s seat its stop: its own open wall, long enough to stop for, not stopped, not yet
    /// due, with at least `bones.seathealth.wall_door_min_s` of it left. A hand's rest is that hand's to stop.
    fn stop_owed(&self, seat: &str, entry: &Map<String, Value>, now: f64, sight: Option<&Sight<'_>>) -> bool {
        let (end, since) = (wall_end(entry), num(entry, "since").unwrap_or(f64::MAX));
        open(entry) && hand(entry).is_none() && tries(entry) == 0
            && entry.get("watch_only").and_then(Value::as_bool) != Some(true)
            && entry.get("stopped").and_then(Value::as_bool) != Some(true)
            && entry.get("frozen").and_then(Value::as_bool) != Some(true)
            // An asked seat was thawed to answer; a stop would end the process that is to answer.
            && entry.get("login_asks").is_none()
            && end - since >= STOP_MIN_DEFAULT_S && end - now >= WALL_DOOR_MIN_DEFAULT_S
            && self.moved_off(seat, entry, sight) == Moved::No
            && matches!(read::rest_record(&self.global_dir, seat), Reader::Read(r) if r.by == BY && Some(r.at) == num(entry, "rest_at") && r.ended.is_none())
    }

    /// Step 3 tried again on a later tick, for each seat a queued ticket, a running tool call or helper, or an unread census
    /// kept running (or that the pane's own door entered, which stops nothing itself). -> one line per change of its words.
    fn stop_again(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>) -> Vec<String> {
        let owed = |held: &Map<String, Value>| -> Vec<String> {
            held.iter().filter(|(seat, e)| e.as_object().is_some_and(|e| self.stop_owed(seat, e, now, sight))).map(|(seat, _)| seat.clone()).collect()
        };
        if seams.stop.is_none() || self.held().is_none_or(|held| owed(&held).is_empty()) { return Vec::new(); }
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return vec![format!("wall door: {why}")] };
        let Some(mut held) = self.held() else { return vec!["wall door: its record does not read".into()] };
        let mut lines = Vec::new();
        for seat in owed(&held) {
            let Some(entry) = held.get_mut(&seat).and_then(Value::as_object_mut) else { continue };
            let end = wall_end(entry);
            let since = num(entry, "since").unwrap_or(now);
            let because = format!("walled until {}", rest::epoch_ts(end));
            let (stopped, tickets, said) = self.stop_step(seams, &seat, &because, end - since);
            if !stopped && entry.get("stop").and_then(Value::as_str) == Some(said.as_str()) { continue; }
            entry.insert("stopped".into(), json!(stopped));
            entry.insert("tickets".into(), json!(tickets));
            entry.insert("stop".into(), json!(said));
            if stopped {
                (seams.tell)(&seat, &format!("[fleet wall door] @{seat} is stopped now ({said}); fleet resumes it at {}.", rest::epoch_ts(end)), &format!("bones/wall-door/{seat}@{}/stopped", since as i64));
            }
            lines.push(format!("{seat}: wall door: {said}"));
        }
        if !lines.is_empty() {
            if let Err(why) = self.save(&held) { lines.push(format!("wall door: its record did not write ({why})")); }
        }
        lines
    }

    /// Step 2, by how long the wall keeps the seat from `since`: nothing, only what something waits on, or everything
    /// unfinished. -> the lanes named, why none read, and what was done with the rows.
    #[allow(clippy::too_many_arguments)]
    fn offer(&self, seams: &Seams<'_>, seat: &str, (since, stated, end): (f64, f64, f64), polling: bool, source: &str, key: &str, now: f64) -> (Vec<String>, Option<String>, String) {
        let min = WALL_DOOR_MIN_DEFAULT_S;
        // A poll schedules a look, not a reset. Only then does the refused account's date measure the wall.
        let length = (if polling { stated } else { end }) - since;
        if length < min {
            return (Vec::new(), None, format!("{NOTHING_POSTED}: a wall under {} s moves nothing", min as i64));
        }
        let waited = length < self.number(MOVE_ALL_KEY, MOVE_ALL_DEFAULT_S);
        let asked = waited.then(|| self.rows.as_ref().and_then(|(read, _)| read().ok()).unwrap_or_default());
        let (moved, lanes_why, kept) = self.reroute(seams, seat, end, source, key, asked.as_deref());
        let mut tasks = self.post_rows(seat, stated, end, now, waited);
        if kept > 0 { tasks.push_str(&format!("; {kept} lane(s) nobody else asked for by name kept")); }
        (moved, lanes_why, tasks)
    }

    /// Step 2's first half: one [ACT] row per in-flight lane that has not landed, under `asked` only the lanes another
    /// holder's row names. -> the lanes named, why none read, and how many were kept.
    fn reroute(&self, seams: &Seams<'_>, seat: &str, until: f64, source: &str, key: &str, asked: Option<&BTreeMap<String, std::sync::Arc<Map<String, Value>>>>) -> (Vec<String>, Option<String>, usize) {
        let (rows, lanes_why) = (seams.lanes)(seat);
        let (mut moved, mut kept) = (Vec::new(), 0);
        for row in &rows {
            let Some(branch) = row.get("branch").and_then(Value::as_str).filter(|b| !b.is_empty()) else { continue };
            let landed = |k: &str| row.get(k).is_some_and(|v| !v.is_null() && v != &json!(false) && v != &json!(""));
            if landed("landed_tip") || landed("on_main") { continue; }
            let short = branch.strip_prefix("lane/").unwrap_or(branch);
            if asked.is_some_and(|rows| !waited_on(rows, branch, Some(seat)) && !waited_on(rows, short, Some(seat))) {
                kept += 1;
                continue;
            }
            let tip: String = row.get("tip").and_then(Value::as_str).unwrap_or("UNKNOWN").chars().take(12).collect();
            let line = format!("{branch} (tip {tip}, worktree {})", row.get("worktree").and_then(Value::as_str).unwrap_or("UNKNOWN"));
            (seams.tell)(seat, &format!(
                "[ACT] reroute @{seat}'s lane {line}: @{seat} rests until {} at a wall {source} dates. Hand it to a seat with room now; it carries the lane on from that tip. A provider refusal reroutes the work, it never holds it.",
                rest::epoch_ts(until)
            ), &format!("{key}/lane/{branch}"));
            moved.push(line);
        }
        (moved, lanes_why, kept)
    }

    /// Step 2 once a rest has held for [`COVER_AFTER_DEFAULT_S`] (300 s): each open entry that still owes it, whose own rest stands
    /// and whose home did not move. A served turn closed its entry before this ([`crate::served::end_by_served_turn`]).
    fn cover_later(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>) -> Vec<String> {
        let owed = |held: &Map<String, Value>| -> Vec<String> {
            held.iter().filter(|(seat, e)| e.as_object().is_some_and(|e| {
                open(e) && tries(e) == 0 && num(e, "cover_at").is_some_and(|at| now >= at) && now < num(e, "until").unwrap_or(0.0)
                    && matches!(read::rest_record(&self.global_dir, seat), Reader::Read(r) if r.by == BY && Some(r.at) == num(e, "rest_at") && r.ended.is_none())
                    && self.moved_off(seat, e, sight) == Moved::No
            })).map(|(seat, _)| seat.clone()).collect()
        };
        if self.held().is_none_or(|held| owed(&held).is_empty()) { return Vec::new(); }
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return vec![format!("wall door: {why}")] };
        let Some(mut held) = self.held() else { return vec!["wall door: its record does not read".into()] };
        let mut lines = Vec::new();
        for seat in owed(&held) {
            let Some(entry) = held.get_mut(&seat).and_then(Value::as_object_mut) else { continue };
            let (stated, end) = (num(entry, "until").unwrap_or(now), wall_end(entry));
            let key = format!("bones/wall-door/{seat}@{}", num(entry, "since").unwrap_or(now) as i64);
            let source = entry.get("source").and_then(Value::as_str).unwrap_or("its error").to_owned();
            let since = num(entry, "since").unwrap_or(now);
            // Entries written before pool_poll kept no distinction. Preserve their short-rest rule until a fresh look.
            let polling = entry.get("pool_poll").and_then(Value::as_bool).unwrap_or_else(|| {
                entry.get("pooled").and_then(Value::as_bool) == Some(true) && end - since < WALL_DOOR_MIN_DEFAULT_S
            });
            let (moved, lanes_why, tasks) = self.offer(seams, &seat, (since, stated, end), polling, &source, &key, now);
            let said = format!("{} in-flight lane(s) posted for reroute; {tasks}", moved.len());
            entry.insert("rerouted".into(), json!(moved));
            entry.insert("lanes_why".into(), json!(lanes_why));
            entry.insert("tasks".into(), json!(tasks));
            entry.insert("cover_at".into(), Value::Null);
            // Nothing of it is anyone else's to take: its lead heard the wall once, when it was entered.
            if moved.is_empty() && (self.rows.is_none() || (tasks.starts_with(NOTHING_POSTED) && !tasks.contains("not posted:"))) { continue; }
            (seams.tell)(&seat, &format!("[fleet wall door] @{seat}'s wall has held with no served turn: {said}."), &format!("{key}/cover"));
            lines.push(format!("{seat}: wall door: {said}"));
        }
        if let Err(why) = self.save(&held) { lines.push(format!("wall door: its record did not write ({why})")); }
        lines
    }

    /// Step 2's second half: the seat's undone tasks, posted to their project rooms for cover without changing who holds
    /// them; under `waited` only those another row waits on. A row a live stand-down holds is left out and counted, as
    /// every nudge and the placer leave it out.
    fn post_rows(&self, seat: &str, stated: f64, until: f64, now: f64, waited: bool) -> String {
        let Some((read, post)) = &self.rows else { return "no task reader is bound here".into() };
        let rows = match read() {
            Ok(rows) => rows,
            Err(why) => return format!("the task record did not read ({why})"),
        };
        let held = self.stood_down.as_ref().map(|held| held(&rows, now)).unwrap_or_default();
        let mut posted = 0;
        let mut held_back = 0;
        let mut kept = 0;
        let mut failed = Vec::new();
        for (id, row) in rows.iter().filter(|(_, row)| needs_cover(row, seat)) {
            if held.contains(id) {
                held_back += 1;
                continue;
            }
            if waited && !waited_on(&rows, id, None) {
                kept += 1;
                continue;
            }
            let field = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
            let Some(room) = field("project") else { failed.push(format!("{id}: no project room")); continue };
            let priority = field("priority").unwrap_or("UNKNOWN");
            let revision = if let Some(tip) = field("tip") {
                format!("last tip {tip}")
            } else if let Some(sha) = row.get("landed").and_then(|v| v.get("sha")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                format!("last tip UNKNOWN, landed {sha}")
            } else {
                "last tip UNKNOWN".to_owned()
            };
            let text = format!("[ACT] {id} ({priority}, {revision}) needs cover: {seat} is walled until {}. The wall door has not reassigned it.", rest::epoch_ts(until));
            // The page's stated reset identifies this wall even if a restart changes `since` or the meter.
            match post(room, &text, &format!("bones/wall-door/{seat}@{stated}/row/{id}")) {
                Ok(()) => posted += 1,
                Err(why) => failed.push(format!("{id}: {why}")),
            }
        }
        let mut said = format!("{posted} open task(s) posted for cover");
        if held_back > 0 {
            said.push_str(&format!("; {held_back} under a stand-down {} not (it is work for no seat while the hold stands)", if held_back == 1 { "was" } else { "were" }));
        }
        if kept > 0 { said.push_str(&format!("; {kept} that nothing waits on kept")); }
        if !failed.is_empty() { said.push_str(&format!("; not posted: {}", failed.join(", "))); }
        said
    }

    /// The record's one writer, on a lock file beside it: the bones' tick and a person's `fleet seat rest SEAT --end`
    /// ([`Door::release`]) each hold a `Door` of their own, and neither may write the record over the other.
    fn locked(&self) -> Result<LockGuard, String> {
        if let Some(dir) = self.path.parent() { create_private_dirs(dir).map_err(|e| format!("its lock did not open: {e}"))?; }
        let lock = PathBuf::from(format!("{}.lock", self.path.display()));
        LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, Duration::from_millis(20)).map_err(|e| format!("its lock was not taken: {e}"))
    }

    /// The door's record as an `Arc`-shared map through a bounded stat-keyed cache (2 s racy-write
    /// settle guard, symlink-refusing, fail-closed on unreadable/corrupt): `Some({})` when absent,
    /// `None` when it does not read. Zero disk reads and zero JSON parses while the settled stamp holds.
    pub fn held_shared(&self) -> Option<std::sync::Arc<Map<String, Value>>> {
        use fleetd_infra::filecache::FileStamp;
        use std::sync::{Arc, Mutex, OnceLock};
        const CACHE_CAP: usize = 16;
        type Entry = (PathBuf, FileStamp, Arc<Map<String, Value>>);
        static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
        static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();

        let before = fleetd_infra::filecache::settled_file(&self.path);
        if let Some((stamp, true)) = before {
            let mut held = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, s, _)| p == &self.path && *s == stamp) {
                let doc = Arc::clone(&held[pos].2);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Some(doc);
            }
        }
        match read::read_regular(&self.path) {
            Ok(Some(bytes)) => {
                let map = Arc::new(serde_json::from_slice::<Value>(&bytes).ok()?.as_object().cloned()?);
                if let Some((stamp, true)) = before {
                    if let Some((after_stamp, true)) = fleetd_infra::filecache::settled_file(&self.path) {
                        if after_stamp == stamp {
                            let mut held = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
                            fleetd_infra::filecache::hold_newest(
                                &mut held,
                                CACHE_CAP,
                                (self.path.clone(), stamp, Arc::clone(&map)),
                                |a, b| a.0 == b.0,
                            );
                        }
                    }
                }
                Some(map)
            }
            Ok(None) => Some(Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))),
            Err(_) => None,
        }
    }

    /// The door's record: `Some({})` when absent, `None` when it does not read.
    pub fn held(&self) -> Option<Map<String, Value>> {
        #[cfg(test)]
        HELD_CLONES.with(|c| c.set(c.get() + 1));
        self.held_shared().map(|m| (*m).clone())
    }

    /// Canonical episode identifier for a `wall-door.json` entry (`walldoor:<seat>@<since>`).
    pub fn episode_id_of(seat: &str, entry: &Map<String, Value>) -> String {
        let since = num(entry, "since").or_else(|| num(entry, "rest_at")).unwrap_or(0.0) as i64;
        format!("walldoor:{seat}@{since}")
    }

    fn matches_episode(seat: &str, entry: &Map<String, Value>, expected: &str) -> bool {
        let id = Self::episode_id_of(seat, entry);
        let prefix_match = |full: &str| full == expected || (expected.chars().count() >= crate::lifecycle::SHORT_ID && full.starts_with(expected));
        prefix_match(&id)
            || entry.get("migrated_from_wall_park").and_then(Value::as_str).is_some_and(prefix_match)
    }

    /// Open `wall-door.json` entry for `seat`, if any (`resumed` null and `released` null).
    pub fn open_entry<'a>(held: &'a Map<String, Value>, seat: &str) -> Option<&'a Map<String, Value>> {
        held.get(seat).and_then(Value::as_object).filter(|e| open(e))
    }

    /// `(wall_end, hold_kind, episode_id)` if `seat` holds an open wall-door entry past `now` in a loaded `wall-door.json` map.
    pub fn open_wall_in(held: &Map<String, Value>, seat: &str, now: f64) -> Option<(f64, String, String)> {
        let entry = Self::open_entry(held, seat)?;
        let end = wall_end(entry);
        if !end.is_finite() || end <= now {
            return None;
        }
        let hold = entry.get("hold").and_then(Value::as_str)
            .unwrap_or_else(|| if entry.get("frozen").and_then(Value::as_bool) == Some(true) { "freeze" } else if entry.get("stopped").and_then(Value::as_bool) == Some(true) { "stop" } else { "watch" })
            .to_owned();
        Some((end, hold, Self::episode_id_of(seat, entry)))
    }

    /// `(wall_end, hold_kind, episode_id)` if `seat` currently holds an open wall-door entry past `now`.
    pub fn open_wall_at(&self, seat: &str, now: f64) -> Result<Option<(f64, String, String)>, String> {
        let held = self.held_shared().ok_or("wall-door: its record does not read")?;
        Ok(Self::open_wall_in(&held, seat, now))
    }

    /// Launch/fold admission gate over `wall-door.json`: `Ok(None)` admits; `Ok(Some(why))` holds while an open wall
    /// stands past `now`; `Err(why)` fails closed when `wall-door.json` does not read.
    pub fn admission_reason(&self, seat: &str, now: f64) -> Result<Option<String>, String> {
        Ok(self.open_wall_at(seat, now)?.map(|(end, hold, id)| {
            format!("seat wall door {id} ({hold}) holds it until {}; unpark releases only this machine hold", rest::epoch_ts(end))
        }))
    }

    /// The reset instant a seat's `wall-door.json` entry exempts Layer 7 comms until:
    /// - open entry (`resumed` null, `released` null): `wall_end`
    /// - cleanly resumed entry (`resumed` finite, `released` null): `wall_end.min(resumed)` (early-lift bound invariant)
    /// - released/cancelled/missing entry: `None`.
    pub fn comms_walled_until_of(entry: Option<&Value>) -> Option<f64> {
        let obj = entry?.as_object()?;
        let end = wall_end(obj);
        if !end.is_finite() || end <= 0.0 {
            return None;
        }
        if obj.get("released").is_some_and(|v| !v.is_null()) {
            return None;
        }
        if let Some(ended_at) = obj.get("resumed").and_then(Value::as_f64).filter(|v| v.is_finite()) {
            return Some(end.min(ended_at));
        }
        Some(end)
    }

    /// Whether any open watch-only entry is due for wake at `now` ([`Self::tick_watches`]).
    pub(crate) fn has_due_watch(&self, now: f64) -> bool {
        if !now.is_finite() { return false; }
        self.held().is_some_and(|held| {
            held.values().any(|v| v.as_object().is_some_and(|e| {
                open(e)
                    && watch_only(e)
                    && (tries(e) > 0 || self.due_at(e).is_some_and(|at| now >= at))
            }))
        })
    }

    /// Watch-only wall entry into `walldoor` (used by vendor walls like Devin hourly free limit, OpenCode free limit,
    /// agy dated banners, and `fleet seat park` on vendor CLIs). NEVER stops or freezes the pane (`watch_only: true`,
    /// `hold: "watch"`, `stopped: false`, `frozen: false`). Respects `derived_rest_gate` so an owner's manual rest is
    /// never overwritten, and extends an existing open watch entry when a longer reset arrives (`defer_reset`).
    /// -> `Ok((episode_id, changed))` (`changed == true` when newly entered or extended).
    #[allow(clippy::too_many_arguments)]
    pub fn enter_watch(&self, seat: &str, until: f64, reading: &str, since: f64, now: f64, told: Option<&str>, by: &str) -> Result<(String, bool), String> {
        if !until.is_finite() || !since.is_finite() || !now.is_finite() || until <= now {
            return Err("wall reset UNKNOWN or already passed".into());
        }
        // A clock drawn to the minute is cut, so the turn goes in a little after it.
        let end = until + WALL_CONTINUE_SKEW_S as f64;
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        if let Some(existing) = held.get_mut(seat).and_then(Value::as_object_mut) {
            if open(existing) {
                let current_end = wall_end(existing);
                if end <= current_end + 1.0 {
                    return Ok((Self::episode_id_of(seat, existing), false));
                }
                // Longer reset observed on the same walled seat: carry the standing rest forward.
                if let Reader::Read(was_rest) = read::rest_record(&self.global_dir, seat) {
                    if was_rest.ended.is_none() && was_rest.by == BY && num(existing, "rest_at") == Some(was_rest.at) {
                        let because = format!("walled until {} (extended by {by})", rest::epoch_ts(until));
                        match rest::mark_over(&self.global_dir, seat, &was_rest, &because, BY, ROLE, Some(end), now) {
                            Ok(record) => {
                                existing.insert("until".into(), json!(until));
                                existing.insert("resume_at".into(), json!(end));
                                existing.insert("rest_at".into(), json!(record.at));
                                existing.insert("reading".into(), json!(reading.chars().take(300).collect::<String>()));
                                if let Some(t) = told { existing.insert("pane_told".into(), json!(t)); }
                                let id = Self::episode_id_of(seat, existing);
                                self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
                                return Ok((id, true));
                            }
                            Err(rest::Unwritten::Replaced(why) | rest::Unwritten::Failed(why)) => return Err(why),
                        }
                    }
                }
                // Its rest is over: the seat was woken at that wall's end, its turn met this later one, and the entry only
                // waited for an answer. This wall is a new one. Any rest that stands, and a freeze not thawed yet, keep theirs.
                let stands = match read::rest_record(&self.global_dir, seat) {
                    Reader::Read(r) => r.ended.is_none() && !rest::over(&r, now),
                    Reader::Unknown(_) => true,
                    Reader::Absent => false,
                };
                if stands || existing.get("frozen").and_then(Value::as_bool) == Some(true) {
                    return Ok((Self::episode_id_of(seat, existing), false));
                }
            }
            // Do not re-enter the exact same stated reset that was explicitly released early.
            let served = if existing.get("served") == Some(&Value::Bool(true)) { num(existing, "released") } else { num(existing, "served") };
            let lifted = existing.get("moved_to").is_some_and(|v| !v.is_null()) || existing.get("refilled").is_some_and(|v| !v.is_null());
            let over = served.is_some_and(|at| since > at)
                || lifted && ["released", "resumed"].iter().any(|k| num(existing, k).is_some_and(|at| since > at));
            if num(existing, "until").is_some_and(|u| (u - until).abs() <= 1.0) && !over {
                return Ok((Self::episode_id_of(seat, existing), false));
            }
        }
        use crate::wake::policy::{derived_rest_gate, DerivedRestAction};
        if derived_rest_gate(&read::rest_record(&self.global_dir, seat), now).action != DerivedRestAction::Write {
            return Err(format!("the wall door left {seat}'s existing or unreadable rest alone"));
        }
        let because = format!("walled until {} by its pane ({by}; watch-only)", rest::epoch_ts(until));
        let record = rest::mark(&self.global_dir, seat, &because, BY, ROLE, Some(end), now)?;
        let doc = json!({
            "until": until, "since": since, "rest_at": record.at,
            "reading": reading.chars().take(300).collect::<String>(),
            "tasks": "none posted: watched vendor wall", "rerouted": [], "lanes_why": null,
            "stopped": false, "frozen": false, "hold": "watch", "watch_only": true,
            "tickets": [], "stop": "not stopped: a vendor CLI is never stopped by its wall, only watched",
            "quiet": null, "resume_at": end, "resumed": null, "released": null,
            "source": "its pane", "pane_told": told, "parked_by": by,
        });
        let id = Self::episode_id_of(seat, doc.as_object().unwrap());
        held.insert(seat.to_owned(), doc);
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
        Ok((id, true))
    }

    fn thaw_entry(&self, seat: &str, entry: &mut Map<String, Value>, now: f64) -> Result<(), String> {
        if entry.get("frozen").and_then(Value::as_bool) == Some(true) {
            match self.thaw_seat(seat, now) {
                Ok(true) => {
                    entry.insert("frozen".into(), json!(false));
                    entry.insert("was_frozen".into(), json!(true));
                }
                Ok(false) => return Err("the freeze did not read thawed".into()),
                Err(err) => return Err(format!("the freeze did not thaw: {err}")),
            }
        }
        Ok(())
    }

    /// Release an open `walldoor` wall hold (`fleet seat unpark` and `autoswitch` lift): thaws any cgroup freeze first
    /// (failing closed if thaw fails), ends the walldoor rest record via `rest::end_over` (never touching an owner rest),
    /// and marks the `wall-door.json` entry released.
    pub fn unpark(&self, seat: &str, expected: Option<&str>, by: &str, why: &str, now: f64) -> Result<Unparked, String> {
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        let Some(entry) = held.get_mut(seat).and_then(Value::as_object_mut) else {
            return match expected {
                Some(_) => Err("wall episode changed/UNKNOWN".into()),
                None => Ok(Unparked::Unchanged { state: "not parked".into() }),
            };
        };
        if let Some(exp) = expected {
            if !Self::matches_episode(seat, entry, exp) {
                return Err("wall episode changed/UNKNOWN".into());
            }
        }
        if !open(entry) {
            let state = if entry.get("resumed").is_some_and(|v| !v.is_null()) { "resumed" } else { "released" };
            return Ok(Unparked::Unchanged { state: state.to_owned() });
        }
        self.thaw_entry(seat, entry, now)?;
        let rest_at = num(entry, "rest_at");
        let holder_by = holder(entry);
        if let Some(at) = rest_at {
            if let Reader::Read(standing) = read::rest_record(&self.global_dir, seat) {
                if standing.ended.is_none() && standing.by == holder_by && standing.at == at {
                    if let Err(rest::Unwritten::Failed(err)) = rest::end_over(&self.global_dir, seat, &standing, by, "owner", Some(why), now) {
                        return Err(format!("the wall rest did not end: {err}"));
                    }
                }
            }
        }
        let id = Self::episode_id_of(seat, entry);
        let until = wall_end(entry);
        let_go(entry, why, now);
        entry.insert("ended_by".into(), json!(by));
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
        Ok(Unparked::Released { id, until })
    }

    /// Open wall entries whose rest record is currently standing at `now`, shaped as minimal wall episodes for
    /// `wallhandoff` (`{id, observed_at, phase, reset_at}`). Err when `wall-door.json` does not read.
    pub fn standing_walls(&self, now: f64) -> Result<std::collections::BTreeMap<String, Value>, String> {
        let held = self.held().ok_or("wall-door: its record does not read")?;
        let mut out = std::collections::BTreeMap::new();
        for (seat, val) in &held {
            let Some(entry) = val.as_object().filter(|e| open(e)) else { continue };
            let end = wall_end(entry);
            if !end.is_finite() || end <= now { continue; }
            if !matches!(read::rest_record(&self.global_dir, seat), Reader::Read(r) if r.ended.is_none() && !rest::over(&r, now)) {
                continue;
            }
            let since = num(entry, "since").or_else(|| num(entry, "rest_at")).unwrap_or(now);
            out.insert(seat.clone(), json!({
                "id": Self::episode_id_of(seat, entry),
                "observed_at": since,
                "phase": "parked",
                "reset_at": end,
            }));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn carry_over_wall_park(&self, seat: &str, id: &str, phase: &str, hold: &str, reset_at: f64, observed_at: f64, now: f64) -> Result<CarryOver, String> {
        if !reset_at.is_finite() || !now.is_finite() {
            return Err("non-finite timestamp in wall_park episode".into());
        }
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        match read::rest_record(&self.global_dir, seat) {
            Reader::Unknown(why) => return Err(format!("rest record unreadable ({why})")),
            Reader::Read(r) if r.ended.is_none() && !rest::over(&r, now) => {
                if hold == "freeze" {
                    match self.thaw_seat(seat, now) {
                        Ok(true) => {}
                        Ok(false) => return Err("the freeze did not read thawed".into()),
                        Err(why) => return Err(format!("the freeze did not thaw ({why})")),
                    }
                }
                if !held.get(seat).and_then(Value::as_object).is_some_and(open) {
                    held.insert(seat.to_owned(), json!({
                        "until": reset_at, "since": observed_at, "rest_at": null,
                        "reading": format!("carried over from wall_park {id} (phase {phase})"),
                        "tasks": "none posted: carried over under standing rest", "rerouted": [], "lanes_why": null,
                        "stopped": false, "frozen": false, "hold": hold, "tickets": [],
                        "stop": "not stopped: standing rest kept", "quiet": null, "resume_at": reset_at,
                        "resumed": null, "released": now,
                        "release_why": "carried over from wall_park under standing rest",
                        "source": "carried over from wall_park", "migrated_from_wall_park": id, "migrated_phase": phase,
                    }));
                    self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
                }
                return Ok(CarryOver::KeptStandingRest);
            }
            _ => {}
        }
        if held.get(seat).and_then(Value::as_object).is_some_and(open) {
            return Ok(CarryOver::AlreadyHeld);
        }
        let since = if observed_at.is_finite() && observed_at > 0.0 { observed_at } else { now };
        let because = format!("walled until {} (carried over from wall_park {id}, phase {phase})", rest::epoch_ts(reset_at));
        let record = rest::mark(&self.global_dir, seat, &because, BY, ROLE, Some(reset_at), now)?;
        let (frozen, stopped) = (hold == "freeze", hold == "stop");
        held.insert(seat.to_owned(), json!({
            "until": reset_at, "since": since, "rest_at": record.at,
            "reading": format!("carried over from wall_park {id} (phase {phase})"),
            "tasks": "none posted: carried over from wall_park", "rerouted": [], "lanes_why": null,
            "stopped": stopped, "frozen": frozen, "hold": hold, "tickets": [],
            "stop": if stopped { "stopped by wall_park" } else if frozen { "frozen by wall_park" } else { "watched by wall_park" },
            "quiet": null, "resume_at": reset_at, "resumed": null, "released": null,
            "source": "carried over from wall_park", "pane_told": null,
            "migrated_from_wall_park": id, "migrated_phase": phase,
        }));
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
        Ok(CarryOver::Adopted)
    }

    /// Whether the door holds `seat` at `now`: its entry is open and its rest has not ended. Err when the record does not read.
    pub fn walled_until(&self, seat: &str, now: f64) -> Result<bool, String> {
        let held = self.held().ok_or("wall-door: its record does not read")?;
        Ok(held.get(seat).and_then(Value::as_object).is_some_and(|entry| open(entry) && wall_end(entry) > now))
    }

    /// When the rest of `seat`'s open entry ends, None when the door holds no open entry for it or its record does not read.
    pub fn wall_end_of(&self, seat: &str) -> Option<f64> {
        self.held()?.get(seat).and_then(Value::as_object).filter(|entry| open(entry)).map(wall_end)
    }

    fn save(&self, held: &Map<String, Value>) -> Result<(), String> {
        crate::wake::write_atomic_json(&self.path, &Value::Object(held.clone()))
    }

    pub(crate) fn rename_entry(&self, old: &str, new: &str) -> Result<Option<Value>, String> {
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        if held.contains_key(new) { return Err(format!("wall-door: {new} already has an entry")); }
        let entry = held.remove(old);
        if entry.as_ref().is_some_and(|v| !v.is_object()) {
            return Err(format!("wall-door: invalid entry for {old}"));
        }
        Ok(entry)
    }

    /// Keep tick, release and enter outside the entire publication and any compensation, even if
    /// there was no wall at preview. A changed entry belongs to a later pass, not this rename.
    pub(crate) fn lock_rename(&self, old: &str, new: &str, expected: &Option<Value>) -> Result<LockGuard, String> {
        let guard = self.locked()?;
        if self.rename_entry(old, new)? != *expected { return Err("wall-door changed since preview".into()); }
        Ok(guard)
    }

    pub(crate) fn move_entry_locked(&self, old: &str, new: &str, entry: &Value) -> Result<(), String> {
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        if held.contains_key(new) || held.get(old) != Some(entry) { return Err("wall-door changed during rename".into()); }
        held.remove(old);
        held.insert(new.to_owned(), entry.clone());
        self.save(&held)
    }

    /// Steps 1-3: rest, reroute and stop `seat` until `wall` ends, the rest and the resume sharing one instant. -> the
    /// sentence its page carries.
    pub fn enter(&self, seams: &Seams<'_>, seat: &str, wall: &Wall<'_>, now: f64) -> String {
        self.enter_pane(seams, seat, wall, now, None)
    }

    pub(crate) fn enter_pane(&self, seams: &Seams<'_>, seat: &str, wall: &Wall<'_>, now: f64, told: Option<&str>) -> String {
        let Wall { until: stated, reading, since, meter, login, refused_at } = *wall;
        if !stated.is_finite() || !since.is_finite() || !now.is_finite() {
            return "the wall door received a non-finite timestamp, so nothing was rested".into();
        }
        let key = format!("bones/wall-door/{seat}@{}", since as i64);
        let (until, source, moved, lanes_why, tasks, stopped, stop_said) = {
            let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return format!("the wall door: {why}, so nothing was rested") };
            let Some(mut held) = self.held() else {
                return "the wall door's record does not read, so nothing was rested, rerouted or stopped".into();
            };
            let served = |p: &Map<String, Value>| if p.get("served") == Some(&Value::Bool(true)) { num(p, "released") } else { num(p, "served") };
            let lifted = |p: &Map<String, Value>| p.get("moved_to").is_some_and(|v| !v.is_null()) || p.get("refilled").is_some_and(|v| !v.is_null());
            let refused_after = |p: &Map<String, Value>| refused_at.is_some_and(|refused| num(p, "released").is_some_and(|at| refused > at));
            let over = |p: &Map<String, Value>| served(p).is_some_and(|at| since > at)
                || lifted(p) && ["released", "resumed"].iter().any(|k| num(p, k).is_some_and(|at| since > at))
                || refused_after(p);
            if let Some(entry) = held.get(seat).and_then(Value::as_object).filter(|p| num(p, "until") == Some(stated) && !over(p)) {
                return if open(entry) {
                    format!("the wall door already holds {seat} for this wall")
                } else {
                    format!("the wall door let {seat} go from this wall ({}), so it is not rested again", entry.get("release_why").and_then(Value::as_str).unwrap_or("it was resumed"))
                };
            }
            use crate::wake::policy::{derived_rest_gate, DerivedRestAction};
            if told.is_some() && derived_rest_gate(&read::rest_record(&self.global_dir, seat), now).action != DerivedRestAction::Write {
                return format!("the wall door left {seat}'s existing or unreadable rest alone");
            }
            if let Reader::Read(standing) = read::rest_record(&self.global_dir, seat) {
                if let Some(his) = rest::owners_pause(&standing, &rest::owner_names(&self.global_dir), now) {
                    return format!("the wall door left {seat}'s rest alone: {} set it himself", his.by);
                }
            }
            // REFUSED BEFORE ITS HOME MOVED: the refusal is the account's the home left, so no rest is written. The tick types
            // the one line it owes.
            if let Some((home, onto)) = login.filter(|(home, _)| crate::served::home_moved(Path::new(home)).is_some_and(|moved| moved > since)) {
                let said = format!("{seat} is not rested: it was refused at {}, and its home moved onto {onto} after that; fleet asks it to go on", rest::epoch_ts(since));
                held.insert(seat.to_owned(), json!({
                    "until": stated, "since": since, "rest_at": null, "reading": reading.chars().take(300).collect::<String>(),
                    "tasks": "none posted: no rest was written", "rerouted": [], "lanes_why": null, "stopped": false, "tickets": [],
                    "stop": "not stopped: no rest was written", "quiet": null, "resume_at": now, "resumed": null, "released": null,
                    "source": "its home's move", "pane_told": told, "home": home, "account": null, "moved_to": onto, "no_rest": true,
                }));
                return match self.save(&held) { Ok(()) => said, Err(why) => format!("{said}, but the wall door's record did not write ({why})") };
            }
            let pooled = login.filter(|(home, _)| told.is_none() && self.on_pool_home(Path::new(home)));
            let by_pool = pooled.map(|(_, account)| self.pool_end(account, stated, since, now));
            let polling = by_pool.as_ref().is_some_and(|end| end.polling);
            let (until, source, because) = if let Some(end) = by_pool { (end.until, end.source, end.because) } else if reading.starts_with(CREDIT_USED) {
                (stated, "its prepaid credit", reading.to_owned())
            } else { match meter().and_then(|at| if at.is_finite() && at > now { Ok(at) } else { Err("the reset it names has passed".into()) }) {
                Ok(at) if at == stated => (at, "its pool's meter", format!("walled until {} by its pool's meter (its error states no date)", rest::epoch_ts(at))),
                Ok(at) => (at, "its pool's meter", format!("walled until {} by its pool's meter (its error's stated wait said {})", rest::epoch_ts(at), rest::epoch_ts(stated))),
                Err(why) => (stated, "its error", format!("walled until {} by its error's stated wait (its pool's meter: {why})", rest::epoch_ts(stated))),
            } };
            let record = match rest::mark(&self.global_dir, seat, &because, BY, ROLE, Some(until), now) {
                Ok(record) => record,
                Err(why) => {
                    let said = format!("{seat}'s rest did not write ({why}), so nothing was rerouted or stopped");
                    (seams.tell)(seat, &format!("[ACT] @{seat} is walled until {}, and the wall door failed: {said}.", rest::epoch_ts(until)), &format!("{key}/failed"));
                    return said;
                }
            };
            let quiet = seams.quiet.map_or_else(|| "no rest door is bound here".to_owned(), |q| q(seat, &because));
            let cover_after = self.cover_after_s.unwrap_or(COVER_AFTER_DEFAULT_S);
            let cover_at = (cover_after > 0.0).then_some(now + cover_after);
            let (moved, lanes_why, tasks) = match cover_at {
                None => self.offer(seams, seat, (since, stated, until), polling, source, &key, now),
                Some(at) => (Vec::new(), None, format!("its work is offered to others from {} if no model has answered it by then", rest::epoch_ts(at))),
            };
            let (frozen, stopped, tickets, hold_kind, freeze_why, stop_said) = if told.is_some() {
                (false, false, Vec::new(), "watch", None, "not stopped: a vendor CLI is never stopped by its wall, only watched".to_owned())
            } else {
                self.hold_step(seams, seat, until, &because, until - since, now)
            };
            let mut doc = json!({
                "until": stated, "since": since, "rest_at": record.at, "reading": reading.chars().take(300).collect::<String>(),
                "tasks": tasks, "rerouted": moved, "lanes_why": lanes_why, "stopped": stopped, "frozen": frozen, "hold": hold_kind,
                "watch_only": told.is_some(),
                "tickets": tickets, "stop": stop_said, "quiet": quiet, "resume_at": until, "resumed": null, "released": null,
                "source": source, "pane_told": told,
                "home": login.map(|(home, _)| home), "account": login.map(|(_, account)| account),
                "cover_at": cover_at, "pooled": pooled.is_some(), "pool_poll": polling,
            });
            if let (Some(why), Some(obj)) = (freeze_why, doc.as_object_mut()) {
                obj.insert("freeze_why".into(), json!(why));
            }
            held.insert(seat.to_owned(), doc);
            if let Err(why) = self.save(&held) {
                let said = format!("{seat} rests until {}, but the wall door's record did not write ({why}), so fleet will not resume it", rest::epoch_ts(until));
                (seams.tell)(seat, &format!("[ACT] @{seat}: {said}."), &format!("{key}/failed"));
                return said;
            }
            (until, source, moved, lanes_why, tasks, stopped, stop_said)
        };
        let lanes = if !moved.is_empty() {
            format!("{} in-flight lane(s) posted for reroute", moved.len())
        } else {
            match lanes_why {
                Some(why) => format!("no lane was posted for reroute because its lanes did not read ({why})"),
                None => "no in-flight lane to reroute".to_owned(),
            }
        };
        let stop = if stopped { "stopped, so its helpers cannot resume stale work".to_owned() } else { stop_said };
        let leases = lease_note(&self.global_dir, seat, now).map(|l| format!("; {l}")).unwrap_or_default();
        let said = format!(
            "@{seat} is at a wall {source} dates: it is RESTING until {} (the wall plus its grace); {lanes}; {tasks}; {stop}{leases}; fleet resumes it at {} with a first line naming what moved.",
            rest::epoch_ts(until), rest::epoch_ts(until)
        );
        (seams.tell)(seat, &format!("[fleet wall door] {said}"), &key);
        said
    }

    /// Let `seat` go from the rest this door wrote at `rest_at`, because `why`: that rest was ended by another hand, so the
    /// tick has nothing to end or resume. No open entry for that rest is nothing to write.
    pub fn release(&self, seat: &str, rest_at: f64, why: &str, now: f64) -> Result<(), String> {
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        match held.get_mut(seat).and_then(Value::as_object_mut) {
            Some(entry) if open(entry) && num(entry, "rest_at") == Some(rest_at) => {
                self.thaw_entry(seat, entry, now)?;
                let_go(entry, why, now);
            }
            _ => return Ok(()),
        }
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))
    }

    /// Close `seat`'s open entry as RESUMED at `now` with `did` (a guest told in its own inbox), the way [`resumed`] does
    /// but without paging the lead: the guest's own machine reads its inbox, so nobody here is asked. The door's own standing
    /// rest is ended first, as a normal resume ends it. -> Err when the record does not read or does not write.
    pub fn told(&self, seat: &str, did: &str, now: f64) -> Result<(), String> {
        self.close_open(seat, |entry| {
            // End the door's own standing rest, as [`Self::tick_due`] does before closing, so no open rest is left behind.
            let rest_at = num(entry, "rest_at");
            if let Reader::Read(was_rest) = read::rest_record(&self.global_dir, seat) {
                if was_rest.by == BY && was_rest.ended.is_none() && Some(was_rest.at) == rest_at {
                    let _ = rest::end_over(&self.global_dir, seat, &was_rest, BY, ROLE, Some(did), now);
                }
            }
            entry.insert("resumed".into(), json!(now));
            entry.insert("resume_said".into(), json!(did));
        }, now)
    }

    /// Release `seat`'s open entry with `why` (the door's own `let_go`), thawing a freeze first. Used where a seat is let go
    /// without being resumed and no page follows. -> Err when the record does not read or does not write.
    pub fn released(&self, seat: &str, why: &str, now: f64) -> Result<(), String> {
        self.close_open(seat, |entry| let_go(entry, why, now), now)
    }

    /// Under the record's lock, thaw and mutate `seat`'s open entry (`f`), then write: the one place the guest's told and
    /// released closes share. -> Err when the lock, record or write fails.
    fn close_open(&self, seat: &str, f: impl FnOnce(&mut Map<String, Value>), now: f64) -> Result<(), String> {
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        let Some(entry) = held.get_mut(seat).and_then(Value::as_object_mut).filter(|e| open(e)) else { return Ok(()) };
        self.thaw_entry(seat, entry, now)?;
        f(entry);
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))
    }

    /// A WALL RUN PAST: `seat`'s derived wall rest `lapsed`, past its date with no hand's ending, whose seat's own run since
    /// that date is `evidence`, is ended by this door (`wall over: <evidence>`), and the entry that held it records the same
    /// release, with when it ran (`ran`) as `served`. Its seat is never resumed: it already runs. -> the ending's words, Err when the rest is no longer `lapsed`
    /// (a hand replaced or ended it) or a record does not write.
    pub fn close_run_past(&self, seat: &str, lapsed: &rest::RestRecord, evidence: &str, ran: f64, now: f64) -> Result<String, String> {
        let why = format!("wall over: {evidence}");
        rest::end_over(&self.global_dir, seat, lapsed, BY, ROLE, Some(&why), now)
            .map_err(|(rest::Unwritten::Replaced(said) | rest::Unwritten::Failed(said))| said)?;
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        match held.get_mut(seat).and_then(Value::as_object_mut) {
            Some(entry) if num(entry, "rest_at") == Some(lapsed.at) && entry.get("released").is_none_or(Value::is_null) => {
                if entry.get("frozen").and_then(Value::as_bool) == Some(true) && self.thaw_seat(seat, now) == Ok(true) {
                    entry.insert("frozen".into(), json!(false));
                    entry.insert("was_frozen".into(), json!(true));
                }
                entry.insert("served".into(), json!(ran));
                let_go(entry, &why, now);
            }
            _ => return Ok(why),
        }
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))?;
        Ok(why)
    }

    /// A HAND'S WALL: `seat`'s rest `rest`, written by a hand with `--until T --wall`, becomes this door's to end at T
    /// ([`Door::tick`]), with the same first line and the same release when a hand ends it early. -> Err when it is no
    /// dated rest or the record does not write. It replaces an entry the seat held: that entry's rest is gone with it.
    pub fn adopt(&self, seat: &str, rest: &rest::RestRecord) -> Result<(), String> {
        let until = rest.until.filter(|until| until.is_finite() && *until > rest.at).ok_or("an open-ended rest is an owner's pause, never a wall's")?;
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        let prior = held.get(seat).and_then(Value::as_object).filter(|e| open(e));
        let rerouted = prior.and_then(|e| e.get("rerouted")).filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([]));
        let home = prior.and_then(|e| e.get("home")).filter(|v| !v.is_null()).cloned();
        let account = prior.and_then(|e| e.get("account")).filter(|v| !v.is_null()).cloned();
        let mut next = json!({
            "until": until, "since": rest.at, "rest_at": rest.at, "reading": rest.because.chars().take(300).collect::<String>(),
            "tasks": "none posted: a hand rested it", "rerouted": rerouted, "lanes_why": null, "stopped": false, "tickets": [],
            "stop": "not stopped: a hand rested it", "quiet": null, "resume_at": until, "resumed": null, "released": null,
            "source": "a hand's wall rest", "pane_told": null, "hand": rest.by, "by": rest.by,
        });
        if let Some(obj) = next.as_object_mut() {
            if let Some(h) = home { obj.insert("home".into(), h); }
            if let Some(a) = account { obj.insert("account".into(), a); }
        }
        held.insert(seat.to_owned(), next);
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))
    }

    /// THE OWED TURN, KEPT (wall tooth fault d; wall refactor step 2b): a stated wall the door did not rest owes its seat one turn at its reset ([`crate::wallturn::Owing`]).
    pub fn owed(&self) -> Option<std::collections::BTreeMap<String, Owed>> {
        let held = self.held()?;
        Some(held.iter().filter_map(|(seat, entry)| owed_of(entry.get(OWED_FIELD)?).map(|owed| (seat.clone(), owed))).collect())
    }

    /// Keep `seat`'s owed turn as `owed`, None (or a closed one) when it is paid or gone. An open entry this door rests the
    /// seat by owns its wall's turn (its resume types the first line), so no second turn is written into it. An entry that
    /// held only an owed turn goes with it.
    pub fn keep_owed(&self, seat: &str, owed: Option<&Owed>) -> Result<(), String> {
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        if held.get(seat).is_some_and(|e| !e.is_object()) {
            return Err(format!("its entry for {seat} is not an object"));
        }
        match owed.filter(|o| !o.done) {
            Some(owed) => {
                let doc = json!({"key": owed.key, "reset_at": owed.reset_at, "next_at": owed.next_at, "misses": owed.misses});
                let entry = held.entry(seat.to_owned()).or_insert_with(|| json!({}));
                let Some(entry) = entry.as_object_mut() else { return Ok(()) };
                if (open(entry) && num(entry, "until").is_some()) || entry.get(OWED_FIELD) == Some(&doc) {
                    return Ok(());
                }
                entry.insert(OWED_FIELD.into(), doc);
            }
            None => {
                let Some(entry) = held.get_mut(seat).and_then(Value::as_object_mut) else { return Ok(()) };
                if entry.remove(OWED_FIELD).is_none() {
                    return Ok(());
                }
                if entry.is_empty() {
                    held.remove(seat);
                }
            }
        }
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))
    }

    /// Carry a hand's wall rest whose pool's meter still reads it spent to `end`: the door rests the seat until then and its
    /// entry ends there. -> the line; a rest that does not write lets the seat go, said.
    fn carry(&self, seams: &Seams<'_>, entry: &mut Map<String, Value>, seat: &str, was_rest: &rest::RestRecord, end: f64, now: f64) -> String {
        let (was, since) = (rest::epoch_ts(wall_end(entry)), num(entry, "since").unwrap_or(0.0) as i64);
        let because = format!("walled until {} by its pool's meter, which still read its window spent when {}'s wall rest ended at {was}", rest::epoch_ts(end), holder(entry));
        match rest::mark_over(&self.global_dir, seat, was_rest, &because, BY, ROLE, Some(end), now) {
            Ok(record) => {
                entry.insert("rest_at".into(), json!(record.at));
                entry.insert("by".into(), json!(BY));
                entry.insert("resume_at".into(), json!(end));
                entry.insert("source".into(), json!("its pool's meter"));
                (seams.tell)(seat, &format!("[fleet wall door] @{seat}'s wall rest ended at {was}, but its pool's meter still reads its window spent: it rests until {}, and fleet resumes it then.", rest::epoch_ts(end)), &format!("bones/wall-door/{seat}@{since}/carried@{}", end as i64));
                format!("{seat}: wall door carried its rest to {}: its pool's meter still reads it spent", rest::epoch_ts(end))
            }
            Err(rest::Unwritten::Replaced(why)) => {
                let_go(entry, &why, now);
                format!("{seat}: wall door released: {why}")
            }
            Err(rest::Unwritten::Failed(why)) => {
                let said = format!("its rest was not carried to its pool's reset {} ({why})", rest::epoch_ts(end));
                (seams.tell)(seat, &format!("[ACT] @{seat}'s wall rest ended at {was} with its pool still spent, and {said}: fleet will not resume it."), &format!("bones/wall-door/{seat}@{since}/failed"));
                let_go(entry, &said, now);
                format!("{seat}: wall door released: {said}")
            }
        }
    }

    /// Carry a pool seat's rest to its pool's next look ([`Door::pool_end`]). It was told once, so this says only a change.
    fn look_again(&self, entry: &mut Map<String, Value>, seat: &str, was_rest: &rest::RestRecord, end: &PoolEnd, now: f64) -> Option<String> {
        match rest::mark_over(&self.global_dir, seat, was_rest, &end.because, BY, ROLE, Some(end.until), now) {
            Ok(record) => {
                let changed = entry.get("source").and_then(Value::as_str) != Some(end.source);
                entry.insert("rest_at".into(), json!(record.at));
                entry.insert("resume_at".into(), json!(end.until));
                entry.insert("pool_poll".into(), json!(end.polling));
                entry.insert("source".into(), json!(end.source));
                changed.then(|| format!("{seat}: {}", end.because))
            }
            Err(rest::Unwritten::Replaced(why)) => { let_go(entry, &why, now); Some(format!("{seat}: wall door released: {why}")) }
            Err(rest::Unwritten::Failed(why)) => Some(format!("{seat}: wall door could not carry its rest to its pool's next look: {why}")),
        }
    }

    /// The freeze this door took keeps its own line out and lets no turn run, so it is thawed for the ask — including a
    /// wallfront refreeze taken after an earlier proof turn cleared `entry.frozen`. A freeze whose record names another
    /// deadman than the door's freezer ([`crate::wallfront`]) is a hand's, and stays.
    fn thaw_to_ask(&self, seat: &str, entry: &mut Map<String, Value>, now: f64) -> Result<(), String> {
        let entry_frozen = entry.get("frozen").and_then(Value::as_bool) == Some(true);
        let (record, why) = crate::lifecycle::read_freeze(&self.global_dir, crate::lifecycle::FREEZE_RECORD_DIR, seat);
        if let Some(why) = why { return Err(why); }
        let Some(rec) = record else {
            return if entry_frozen { self.thaw_entry(seat, entry, now) } else { Ok(()) };
        };
        if !rec.rest.get("deadman").and_then(Value::as_str).is_some_and(|d| d.ends_with(":wallfront")) {
            return Err("a freeze another hand wrote stands on it, which the door leaves".into());
        }
        match self.thaw_seat(seat, now) {
            Ok(true) => {
                entry.insert("frozen".into(), json!(false));
                entry.insert("was_frozen".into(), json!(true));
                Ok(())
            }
            Ok(false) => Err("the freeze did not read thawed".into()),
            Err(err) => Err(format!("the freeze did not thaw: {err}")),
        }
    }

    /// Its home moved and its process may hold the old login, UNKNOWN because of `why`: the rest stands, and one line asks
    /// ([`Waker::ask`]), through that rest and no other hold. The turn that line starts is the proof: a served one ends the
    /// rest, a refused one leaves it. Each move of the home is asked anew. A line that did not go in is tried again at each
    /// look, up to five tries in all, and then the seat's lead is told once.
    fn ask_login(&self, seams: &Seams<'_>, entry: &mut Map<String, Value>, seat: &str, why: &str, now: f64) -> Option<String> {
        let moved = entry.get("home").and_then(Value::as_str).and_then(|home| crate::served::home_moved(Path::new(home))).map_or(0, |at| at as i64);
        if entry.get("login_moved").and_then(Value::as_i64) != Some(moved) {
            entry.remove("login_asks");
            entry.remove("login_said");
            entry.insert("login_moved".into(), json!(moved));
        }
        let asked = entry.get("login_asks").and_then(Value::as_i64).unwrap_or(0);
        let max = WALL_CONTINUE_MAX_MISSES;
        let last = entry.get("login_said").and_then(Value::as_str) == Some("sent") || asked >= max;
        let rest_at = num(entry, "rest_at").filter(|_| !last)?;
        let since = num(entry, "since").unwrap_or(now) as i64;
        let line = "[fleet wall door] Your last turn was refused at an account's limit, and your home has moved onto another account since. Go on with your work: your next answer shows fleet which account you run on.";
        let (status, detail) = match self.thaw_to_ask(seat, entry, now).map(|()| seams.waker.map(|w| w.ask(seat, line, &format!("wall-door/{seat}@{since}/login@{moved}"), rest_at))) {
            Err(why) => ("frozen".into(), why),
            Ok(Some(Ok(Some(said)))) => said,
            Ok(Some(Ok(None))) => ("no pane".into(), "it has none to type into".into()),
            Ok(Some(Err(why))) => ("failed".into(), why),
            Ok(None) => ("unbound".into(), "no pane waker is bound here".into()),
        };
        let status = if status == "already" { "sent".to_owned() } else { status };
        if status != "sent" && asked + 1 >= max {
            (seams.tell)(seat, &format!("[ACT] @{seat}'s home moved off the account it was walled on, and fleet could not ask it to prove the new login in {max} looks (last: {status}: {detail}). Its wall rest stands until {}: once it runs on the new account, `fleet seat rest {seat} --end`.", rest::epoch_ts(wall_end(entry))), &format!("bones/wall-door/{seat}@{since}/login-unasked@{moved}"));
        }
        let said = format!("{seat}: which login its process uses is UNKNOWN ({why}), so its rest stands; asked it to go on: {status} ({detail})");
        entry.insert("login_asks".into(), json!(asked + 1));
        entry.insert("login_unread".into(), json!(why));
        entry.insert("login_said".into(), json!(status));
        entry.insert("login_asked_at".into(), json!(now));
        Some(said)
    }

    /// The line a resumed seat starts on.
    pub fn first_line(entry: &Map<String, Value>) -> String {
        let moved: Vec<&str> = entry.get("rerouted").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let what = if moved.is_empty() {
            "No in-flight lane of yours was rerouted.".to_owned()
        } else {
            format!("While you rested fleet posted these lanes for reroute: {}.", moved.join("; "))
        };
        let end = wall_end(entry);
        // The door's own stop ended them; a seat that kept its process still has them.
        let ended = if ["stopped", "was_stopped"].iter().any(|k| entry.get(*k).and_then(Value::as_bool) == Some(true)) && hand(entry).is_none() {
            " Your process was stopped for the wall, and its Monitors and background waiter ended with it: arm again what you still need."
        } else { "" };
        if let Some(left) = entry.get("refilled").and_then(Value::as_str) {
            return format!("[fleet wall door] You are back before the date your wall rest gave: {}. {what}{ended} Read your room before you continue: work may have moved, and do not resume a lane another seat now carries.", if left == CREDIT_BACK { left.to_owned() } else { format!("your meter reads {left} left") });
        }
        if let Some(onto) = entry.get("moved_to").and_then(Value::as_str) {
            let was = entry.get("account").and_then(Value::as_str).map_or_else(|| "an account's limit".to_owned(), |was| format!("{was}'s limit"));
            return format!(
                "[fleet wall door] Your last turn was refused at {was}, and since then your home moved onto {onto}, so nothing of that limit holds you: go on with your work. {what} Read your room before you continue: work may have moved, and do not resume a lane another seat now carries."
            );
        }
        let metered = entry.get("source").and_then(Value::as_str).map_or(num(entry, "until") != Some(end), |s| s == "its pool's meter");
        let source = match hand(entry) {
            _ if metered => "your pool's meter".to_owned(),
            Some(by) => format!("the wall rest {by} wrote"),
            None => "your error's stated wait".to_owned(),
        };
        format!(
            "[fleet wall door] You were walled until {} by {source} and rested until then. {what}{ended} Read your room before you continue: work may have moved, and do not resume a lane another seat now carries.",
            rest::epoch_ts(end)
        )
    }

    /// `switchrule.excluded_homes` from this global dir's settings, failing closed (`None`) if settings do not read
    /// or the key is malformed. Absent settings or absent key is an empty list.
    fn excluded_homes(&self) -> Option<Vec<String>> {
        let settings = crate::duty::read_settings_cached(&self.global_dir).ok()?;
        match settings.get("switchrule.excluded_homes") {
            None => Some(Vec::new()),
            Some(v @ Value::Array(_)) => Some(crate::rehome::words(Some(v))),
            Some(_) => None,
        }
    }

    /// Whether `home` is the switched fleet home (`accounts.fleet_home_path`): its seats live on a pool of accounts the host
    /// switches between. A seat on any other home is pinned to that home's account. Unread settings make no home the pool's.
    pub(crate) fn on_pool_home(&self, home: &Path) -> bool {
        let Ok(settings) = crate::duty::read_settings_cached(&self.global_dir) else { return false };
        let shipped = json!("{fleet}/fleet-claude-home");
        crate::rehome::fleet_home(Some(settings.get("accounts.fleet_home_path").unwrap_or(&shipped)), &self.global_dir).is_some_and(|pool| pool == home)
    }

    /// When a pool seat refused on `account` is looked at again, and why. `stated` is that account's own date.
    fn pool_end(&self, account: &str, stated: f64, since: f64, now: f64) -> PoolEnd {
        let look = self.pool.as_ref().map_or_else(|| Err("no reader of it is bound here".to_owned()), |read| read(account, since, now));
        let again = stated.min(now + POOL_LOOK_DEFAULT_S);
        let (reset, source, why, active) = match look {
            Ok(PoolLook::Walled(at)) if at > now => {
                let until = stated.min(at + DATED_WAIT_GRACE_DEFAULT_S);
                (Some(until), "its pool's meter", format!("every account of its pool is at its limit, and the soonest works again at {}", rest::epoch_ts(until)), false)
            }
            Ok(PoolLook::Walled(_)) => (None, "its pool's meter", "the soonest account of its pool is due back now".to_owned(), false),
            Ok(PoolLook::Room(other)) => (None, "its pool's meter", format!("{other} has room and its home is not on it yet"), false),
            Ok(PoolLook::Active(label)) => (None, "its pool's meter", format!("{label} reads room again"), true),
            Err(why) => (None, "its error", format!("its pool did not read ({why})"), false),
        };
        let until = reset.unwrap_or(again);
        PoolEnd { until, polling: reset.is_none(), source, active, because: format!("walled with its home on {account} (the refusal's own date: {}); {why}; fleet looks again at {}", rest::epoch_ts(stated), rest::epoch_ts(until)) }
    }

    /// When the tick looks at an entry again: its rest's end, and for a pool seat's a little before it, so a rest carried on
    /// never lapses between two looks.
    fn due_at(&self, entry: &Map<String, Value>) -> Option<f64> {
        let at = num(entry, "resume_at")?;
        let pooled = entry.get("pooled").and_then(Value::as_bool) == Some(true) && tries(entry) == 0 && num(entry, "until").is_some_and(|stated| at < stated);
        Some(if pooled { at - 1.5 * self.number(LOOK_KEY, 60.0) } else { at })
    }

    fn moved_off(&self, seat: &str, entry: &Map<String, Value>, sight: Option<&Sight<'_>>) -> Moved {
        let Some((home, was, now)) = self.home_left(seat, entry, sight) else { return Moved::No };
        // A seat the door stopped has no process to hold the old login: its next one reads the home.
        if entry.get("stopped").and_then(Value::as_bool) == Some(true) { return Moved::Off(home, was, now); }
        match sight.map(|s| (s.login)(seat)) {
            Some(Ok(_)) => Moved::Off(home, was, now),
            Some(Err(why)) => Moved::Unproven(why),
            None => Moved::Unproven("no reader of its process's login is bound here".into()),
        }
    }

    /// (home, the account it was walled on, the account it names now), when the entry's home left the walled account.
    fn home_left(&self, seat: &str, entry: &Map<String, Value>, sight: Option<&Sight<'_>>) -> Option<(String, String, String)> {
        if hand(entry).is_some() {
            return None;
        }
        let home = entry.get("home").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty())?;
        let was = entry.get("account").and_then(Value::as_str).map(str::trim).filter(|a| !a.is_empty() && a.contains('@'))?;
        if let Some(sight) = sight {
            let cur = (sight.home)(seat)?;
            if Path::new(cur.trim()) != Path::new(home) {
                return None;
            }
        }
        let now = crate::rehome::account_of(Path::new(home))?;
        if !now.contains('@') {
            return None;
        }
        let excluded = self.excluded_homes()?;
        // Only the account it names now counts: one it was walled on and left holds nothing.
        if excluded.iter().any(|e| e.eq_ignore_ascii_case(&now)) {
            return None;
        }
        if now.eq_ignore_ascii_case(was) {
            let moved = crate::served::home_moved(Path::new(home))?;
            let named_late = num(entry, "since").is_some_and(|since| moved > since) && num(entry, "rest_at").is_some_and(|rested| moved < rested);
            return named_late.then(|| (home.to_owned(), format!("the account it named before {}", rest::epoch_ts(moved)), now));
        }
        Some((home.to_owned(), was.to_owned(), now))
    }

    /// Whether the door's tick needs a pane waker at `now`: an open, unstopped entry is due by date OR because its
    /// home moved off the walled account. Shares the exact `due` predicate with [`Self::tick_for`] so an early switch
    /// lift never skips binding the pane waker.
    pub(crate) fn needs_waker(&self, now: f64, hands_on: bool, sight: Option<&Sight<'_>>) -> bool {
        if !now.is_finite() {
            return false;
        }
        let Some(held) = self.held() else { return false };
        held.iter().any(|(seat, entry)| {
            entry.as_object().is_some_and(|e| {
                open(e)
                    && (hands_on || hand(e).is_none())
                    && e.get("stopped").and_then(Value::as_bool) != Some(true)
                    && (tries(e) > 0 || self.due_at(e).is_some_and(|at| now >= at) || self.moved_off(seat, e, sight) != Moved::No)
            })
        })
    }

    /// Step 4, the door's own tick: each held seat whose wall passed is resumed once. -> one line per act.
    pub fn tick(&self, seams: &Seams<'_>, now: f64) -> Vec<String> {
        self.tick_for(seams, now, None)
    }

    pub(crate) fn tick_for(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>) -> Vec<String> {
        self.tick_where(seams, now, sight, &|_| true)
    }

    /// The due watches alone, between two of the door's own ticks. Its caller holds no lane ledger and no reader of a home's
    /// login, so nothing is offered for cover, stopped or asked its login here, and no other entry is looked at.
    pub(crate) fn tick_watches(&self, seams: &Seams<'_>, now: f64) -> Vec<String> {
        if !now.is_finite() { return Vec::new(); }
        self.tick_due(seams, now, None, &watch_only, Vec::new(), None)
    }

    /// The door's own tick over the entries `may` lets come back: a watch waits out a whole-fleet hold.
    pub(crate) fn tick_where(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>, may: &dyn Fn(&Map<String, Value>) -> bool) -> Vec<String> {
        self.tick_where_with_retry(seams, now, sight, may, None)
    }

    pub(crate) fn tick_where_with_retry(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>, may: &dyn Fn(&Map<String, Value>) -> bool, retry_override: Option<f64>) -> Vec<String> {
        if !now.is_finite() {
            return vec!["wall door: clock is not finite".into()];
        }
        let mut lines = self.cover_later(seams, now, sight);
        lines.extend(self.stop_again(seams, now, sight));
        self.tick_due(seams, now, sight, may, lines, retry_override)
    }

    /// Step 4 over each due entry `may` takes, its lines after `lines`.
    fn tick_due(&self, seams: &Seams<'_>, now: f64, sight: Option<&Sight<'_>>, may: &dyn Fn(&Map<String, Value>) -> bool, mut lines: Vec<String>, retry_override: Option<f64>) -> Vec<String> {
        let due_of = |held: &Map<String, Value>| -> Vec<String> {
            held.iter()
                .filter(|(seat, e)| e.as_object().is_some_and(|e| open(e) && may(e) && (seams.hands.is_some() || hand(e).is_none())
                    && (tries(e) > 0 || self.due_at(e).is_some_and(|at| now >= at) || self.moved_off(seat, e, sight) != Moved::No)))
                .map(|(seat, _)| seat.clone())
                .collect()
        };
        // A look with nothing due takes no lock; one with something due reads the record again under it.
        let unread = |mut lines: Vec<String>, why: String| { lines.push(format!("wall door: {why}")); lines };
        match self.held() {
            None => return unread(lines, "its record does not read".into()),
            Some(held) if due_of(&held).is_empty() => return lines,
            Some(_) => {}
        }
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return unread(lines, why) };
        let Some(mut held) = self.held() else { return unread(lines, "its record does not read".into()) };
        let due = due_of(&held);
        let (retry_s, max_tries) = (retry_override.unwrap_or(WALL_CONTINUE_RETRY_S as f64), WALL_CONTINUE_MAX_MISSES);
        for seat in &due {
            let Some(entry) = held.get_mut(seat).and_then(Value::as_object_mut) else { continue };
            let holder = holder(entry);
            let tried = tries(entry);
            let since = num(entry, "since").unwrap_or(0.0) as i64;
            // RESUMED MEANS IT ANSWERED. A try is not the end: until the seat's own model turn, no error, is read after the
            // wall, the entry stays open and is tried again `WALL_CONTINUE_RETRY_S` later, and after five tries its lead is
            // told once.
            let mut unread = false;
            if tried > 0 {
                let still_frozen = entry.get("frozen").and_then(Value::as_bool) == Some(true);
                let why = if still_frozen {
                    entry.get("thaw_why").and_then(Value::as_str).unwrap_or("its cgroup is still frozen").to_owned()
                } else {
                    let past = num(entry, "resume_from").unwrap_or(now);
                    match self.answered.as_ref().map(|read| read(seat, past, now)) {
                        Some(Answer::Answered(how)) => {
                            let did = format!("{}; it answered: {how}", entry.get("resume_said").and_then(Value::as_str).unwrap_or("resumed"));
                            lines.push(resumed(seams, entry, seat, &did, now));
                            continue;
                        }
                        Some(Answer::Not(why)) => why,
                        Some(Answer::Unread(why)) => { unread = true; format!("whether it answered is UNKNOWN: {why}") }
                        None => "no reader of its answers is bound here".to_owned(),
                    }
                };
                if num(entry, "resume_next_at").is_some_and(|at| now < at) { continue; }
                if tried >= max_tries || entry.get("resume_final").and_then(Value::as_bool) == Some(true) {
                    if unread && entry.get("resume_reached").and_then(Value::as_bool) == Some(true) {
                        lines.push(resumed(seams, entry, seat, "its line is in; whether it answered cannot be read", now));
                        continue;
                    }
                    let did = entry.get("resume_said").and_then(Value::as_str).unwrap_or("nothing").to_owned();
                    let said = format!("not resumed: no answer after {tried} tries (last: {did}; {why})");
                    (seams.tell)(seat, &format!("[ACT] @{seat}'s wall passed at {}, but fleet could not bring it back: {said}. Look at its pane or run `fleet seat doctor {seat}`.", rest::epoch_ts(wall_end(entry))), &format!("bones/wall-door/{seat}@{since}/unanswered"));
                    let_go(entry, &said, now);
                    lines.push(format!("{seat}: wall door {said}"));
                    continue;
                }
            }
            // Its home moved off the walled account before the date: the wall is gone now, whatever any meter reads.
            let seen = if tried == 0 { self.moved_off(seat, entry, sight) } else { Moved::No };
            let moved = if let Moved::Off(home, was, onto) = &seen { Some((home.clone(), was.clone(), onto.clone())) } else { None };
            // Recheck the rest after the meter look, including recovery when there is no end_over to do it.
            let hand_look = hand(entry).and(seams.hands).filter(|_| moved.is_none()).map(|look| look(seat, now));
            // EXACTLY ONE TURN (wall tooth fault h): the open entry is the turn the wall owes, saved when the seat was rested
            // and so before its rest ends. A rest this door ended itself (its end names [`BY`]) over an entry still open is
            // the window a restart fell into, between the release and the turn: the turn is still owed, and only a rest
            // replaced or ended by another hand lets the seat go. The turn's key keeps a restart after it from typing twice.
            let ours = match read::rest_record(&self.global_dir, seat) {
                Reader::Read(r) if r.by == holder && Some(r.at) == num(entry, "rest_at") && r.ended.is_none() => Ok(Some(r)),
                Reader::Read(r) if r.by == holder && Some(r.at) == num(entry, "rest_at") && r.ended.as_ref().is_some_and(|e| e.by == BY) => Ok(None),
                Reader::Unknown(why) => Err(why.to_string()),
                // No rest was written for a refusal from before its home moved; any rest that stands now is another hand's.
                Reader::Read(r) if entry.get("no_rest").and_then(Value::as_bool) == Some(true) && rest::over(&r, now) => Ok(None),
                Reader::Absent if entry.get("no_rest").and_then(Value::as_bool) == Some(true) => Ok(None),
                _ => Err("its rest is no longer the wall door's (ended or replaced by another hand)".to_owned()),
            };
            // A HAND'S WALL ends only once its pool's meter no longer reads it spent; a stopped seat is resumed, a live one typed.
            if let (Ok(standing), Some(look)) = (&ours, hand_look) {
                if let Some(end) = look.spent_until.filter(|end| end.is_finite() && *end > now) {
                    if let Some(was_rest) = standing {
                        lines.push(self.carry(seams, entry, seat, was_rest, end, now));
                    }
                    continue;
                }
                // The previous pass may have ended this hand's rest before saving its stop decision.
                // Recover from the current seat, not the initial stopped=false written by adopt.
                entry.insert("stopped".into(), json!(look.stopped));
            }
            // THE POOL AND THE LOGIN, before the walled account's own date: a rest whose home did not provably leave that account
            // is carried to its pool's next look, and one whose process may hold the old login is asked one line.
            if let (Ok(standing), None, true) = (&ours, &moved, tried == 0 && num(entry, "until").is_some_and(|stated| now < stated)) {
                if entry.get("pooled").and_then(Value::as_bool) == Some(true) && self.due_at(entry).is_some_and(|at| now >= at) {
                    let account = entry.get("account").and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
                    let end = self.pool_end(&account, num(entry, "until").unwrap_or(now), num(entry, "since").unwrap_or(now), now);
                    let login = sight.map_or_else(|| Err("no reader of its process's login is bound here".to_owned()), |s| (s.login)(seat));
                    if !(end.active && seen == Moved::No && login.is_ok()) {
                        if let Some(was_rest) = standing { lines.extend(self.look_again(entry, seat, was_rest, &end, now)); }
                        if !open(entry) { continue; }
                        if seen == Moved::No {
                            // The account its home names has room, so what refuses it may be a login its process still holds.
                            if let (true, Err(why)) = (end.active, login) { lines.extend(self.ask_login(seams, entry, seat, &why, now)); }
                            continue;
                        }
                    }
                }
                if let Moved::Unproven(why) = &seen {
                    lines.extend(self.ask_login(seams, entry, seat, why, now));
                    continue;
                }
            }
            if tried == 0 && entry.get("no_rest").and_then(Value::as_bool) == Some(true) {
                if let Some(how) = sight.and_then(|s| (s.served)(seat, num(entry, "since").unwrap_or(now))) {
                    lines.push(resumed(seams, entry, seat, &format!("typed nothing: it had answered already ({how})"), now));
                    continue;
                }
            }
            if entry.get("frozen").and_then(Value::as_bool) == Some(true) {
                let thaw_err = match self.thaw_seat(seat, now) {
                    Ok(true) => None,
                    Ok(false) => Some("the kernel did not read thawed".to_owned()),
                    Err(why) => Some(why),
                };
                if let Some(why) = thaw_err {
                    let did = format!("did not thaw: {why}");
                    entry.insert("thaw_why".into(), json!(why));
                    entry.insert("resume_tries".into(), json!(tried + 1));
                    entry.insert("resume_next_at".into(), json!(now + retry_s));
                    entry.insert("resume_reached".into(), json!(false));
                    entry.insert("resume_final".into(), json!(false));
                    entry.insert("resume_said".into(), json!(did));
                    lines.push(format!("{seat}: wall door {did}; try {} of {max_tries}", tried + 1));
                    continue;
                }
                entry.insert("frozen".into(), json!(false));
                entry.insert("was_frozen".into(), json!(true));
                entry.remove("thaw_why");
            }
            let why = match &moved {
                Some((home, was, onto)) => format!("its home {home} moved off {was}, onto {onto}"),
                None => entry.get("refilled").and_then(Value::as_str).map_or_else(|| "its wall passed".to_owned(), |left| if left == CREDIT_BACK { left.to_owned() } else { format!("its meter reads {left} left again") }),
            };
            let ended = ours.and_then(|standing| match standing {
                Some(was_rest) => rest::end_over(&self.global_dir, seat, &was_rest, BY, ROLE, Some(&why), now)
                    .map_err(|(rest::Unwritten::Replaced(why) | rest::Unwritten::Failed(why))| why),
                None => Ok(()),
            });
            if let Err(why) = ended {
                let_go(entry, &why, now);
                lines.push(format!("{seat}: wall door released: {why}"));
                continue;
            }
            if let Some((_, _, onto)) = &moved {
                entry.insert("moved_to".into(), json!(onto));
            }
            let line = Door::first_line(entry);
            // Each try is its own typed row, so a restart inside one never types it twice and the next try can type.
            let key = if tried == 0 { format!("wall-door/{seat}@{since}") } else { format!("wall-door/{seat}@{since}/try-{}", tried + 1) };
            let resume = || match seams.resume.map(|resume| resume(seat, &line)) {
                Some(Ok(said)) if said.ok => "resumed".to_owned(),
                Some(Ok(said)) => format!("resume refused: {}", said.words),
                Some(Err(why)) => format!("resume failed ({why})"),
                None => "resume refused: no seat domain is bound here".to_owned(),
            };
            // (what it did, whether its line reached the seat, whether no later try can change that)
            let come_back = || { let said = resume(); let ok = said == "resumed"; (said, ok, false) };
            let (did, reached, last) = if unread && entry.get("resume_reached").and_then(Value::as_bool) == Some(true) {
                // Its line is in and nothing says whether it answered: a second one could only run its work twice.
                (entry.get("resume_said").and_then(Value::as_str).unwrap_or("resumed").to_owned(), true, false)
            } else if entry.get("stopped").and_then(Value::as_bool) == Some(true) {
                come_back()
            } else {
                let typed = seams.waker.map(|w| {
                    if let Some(told) = entry.get("pane_told").and_then(Value::as_str) {
                        w.restore_told(seat, told);
                    }
                    if w.typed_rows(seat).contains_key(&key) {
                        return Ok(Some(("already".to_owned(), key.clone())));
                    }
                    w.resume(seat, &line, &key)
                });
                let wall_at = num(entry, "resume_from").unwrap_or_else(|| wall_end(entry).min(now));
                match typed {
                    Some(Ok(Some((status, detail)))) if status == "sent" => (format!("typed its first line ({detail})"), true, false),
                    Some(Ok(Some((status, detail)))) if status == "already" => (format!("found its first line already typed ({detail})"), true, false),
                    Some(Ok(Some((status, detail)))) if pane_writing_after_wall(&status, &detail, wall_at, now).is_some() => {
                        let wrote_at = pane_writing_after_wall(&status, &detail, wall_at, now).unwrap();
                        let did = format!("it works again: its pane writes since {}", crate::health::clock_hm(wrote_at));
                        lines.push(resumed(seams, entry, seat, &did, now));
                        continue;
                    }
                    Some(Ok(Some((status, detail)))) => {
                        let last = FINAL.contains(&status.as_str());
                        let did = format!("did not type: {status} ({detail})");
                        let no_key = detail.contains(crate::cliprompt::NO_KEY_PHRASE);
                        let asked = entry.get("relaunch_asked").and_then(Value::as_bool) == Some(true);
                        let (did, reached, last) = if no_key && !asked && now >= wall_end(entry) {
                            match seams.waker {
                                Some(waker) => {
                                    entry.insert("relaunch_asked".into(), json!(true));
                                    match waker.relaunch(seat) {
                                        Ok(said) if said.ok => (format!("relaunched with no key pressed ({})", crate::pytext::clip(&said.words, 160)), true, false),
                                        Ok(said) => (format!("relaunch refused ({})", crate::pytext::clip(&said.words, 160)), false, last),
                                        Err(why) => (format!("relaunch failed ({why})"), false, last),
                                    }
                                }
                                None => (format!("{did}; no seat domain is bound here, so nothing was restarted"), false, last),
                            }
                        } else {
                            (did, false, last)
                        };
                        (did, reached, last)
                    }
                    Some(Ok(None)) => {
                        let (said, ok, _) = come_back();
                        (format!("found no pane to type into, so it was resumed instead: {said}"), ok, false)
                    }
                    Some(Err(why)) => (format!("resume failed ({why})"), false, false),
                    None => ("did not type: no pane waker is bound here".to_owned(), false, false),
                }
            };
            if reached && self.answered.is_none() {
                lines.push(resumed(seams, entry, seat, &did, now));
                continue;
            }
            if tried == 0 {
                entry.insert("resume_from".into(), json!(wall_end(entry).min(now)));
            }
            // The next try finds out for itself whether the seat runs: a hand may have started it since the door stopped it.
            if entry.insert("stopped".into(), json!(false)) == Some(json!(true)) { entry.insert("was_stopped".into(), json!(true)); }
            entry.insert("resume_tries".into(), json!(tried + 1));
            entry.insert("resume_next_at".into(), json!(now + retry_s));
            entry.insert("resume_reached".into(), json!(reached));
            entry.insert("resume_final".into(), json!(last));
            entry.insert("resume_said".into(), json!(did));
            lines.push(format!("{seat}: wall door {did}; try {} of {max_tries}, its answer not read yet", tried + 1));
        }
        if !due.is_empty() {
            if let Err(why) = self.save(&held) {
                lines.push(format!("wall door: its record did not write ({why})"));
            }
        }
        lines
    }
}

pub fn tickets_of(state_dir: PathBuf) -> impl Fn(&str) -> (Option<Vec<String>>, Option<String>) {
    move |seat: &str| {
        let root = state_dir.join("train");
        let listed = |dir: &Path| -> Result<Option<Vec<String>>, std::io::Error> {
            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    let mut names = Vec::new();
                    for entry in entries { names.push(entry?.file_name().to_string_lossy().into_owned()); }
                    names.sort();
                    Ok(Some(names))
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        };
        let stations = match listed(&root) {
            Ok(names) => names.unwrap_or_default(),
            Err(err) => return (None, Some(format!("the land stations did not list ({err})"))),
        };
        let mut out = Vec::new();
        for name in stations {
            let tickets = root.join(&name).join("tickets");
            let ids: Vec<String> = match listed(&tickets) {
                Ok(names) => names.unwrap_or_default().into_iter().filter_map(|f| f.strip_suffix(".json").map(str::to_owned)).collect(),
                Err(err) => return (None, Some(format!("station {name}'s tickets did not list ({err})"))),
            };
            for id in ids {
                if root.join(&name).join("verdicts").join(format!("{id}.json")).exists() { continue; }
                let doc = match read::read_regular(&tickets.join(format!("{id}.json"))) {
                    Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(doc) => doc,
                        Err(err) => return (None, Some(format!("ticket {id} did not read ({err})"))),
                    },
                    Ok(None) => continue,
                    Err(err) => return (None, Some(format!("ticket {id} did not read ({err})"))),
                };
                if doc.get("seat").and_then(Value::as_str) == Some(seat) { out.push(id); }
            }
        }
        (Some(out), None)
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::health::Reading;

    #[test]
    fn opens_and_tick_fail_closed_on_non_finite_clock() {
        let reading = ApiReading {
            reading: Reading::Unwell("429".into()),
            text: "429".into(),
            remedy: Some("continue".into()),
            remedies: vec!["continue".into()],
            wait_until: Some(1000.0),
            retry_after_s: None,
            provider: None,
            vendor: None,
            cause: None,
            refusal: None,
            since: Some(900.0),
            count: 1,
            bar: 1,
            held: 0,
            gates: Vec::new(),
            trying_last: None,
            last_ok: None,
            last_ok_size: None,
            source_session: None,
            checkpoint: None,
            usage_limited: false,
            accounts: Default::default(),
        };
        assert!(opens(true, 60.0, &reading, f64::NEG_INFINITY).is_none());
        assert!(opens(true, f64::NEG_INFINITY, &reading, 2000.0).is_none());
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-walldoor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let held = json!({
            "s1": {
                "until": 9_999_999_999.0,
                "resume_at": 9_999_999_999.0,
                "resumed": null,
                "released": null,
                "rest_at": 100.0
            }
        });
        std::fs::write(dir.join(".state").join(RECORD), held.to_string()).unwrap();
        let door = Door::new(&dir);
        let lanes = |_: &str| (Vec::new(), None);
        let tickets = |_: &str| (Some(Vec::new()), None);
        let tell = |_: &str, _: &str, _: &str| {};
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell, hands: None };
        let _ = door.tick(&seams, f64::INFINITY);
        let after = door.held().unwrap();
        assert!(after["s1"]["released"].is_null(), "Inf clock must not release or resume held seat");
        assert!(after["s1"]["resumed"].is_null(), "Inf clock must not resume held seat");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    const SEAT: &str = "s1";
    const AT: f64 = 1_000_000.0;
    const LOOK: f64 = 120.0;

    /// A pane that gives each typed line the same word, None for a pane that is gone; it keeps every key it took.
    struct Pane { word: Cell<Option<&'static str>>, keys: RefCell<BTreeMap<String, Value>>, refusal: RefCell<Option<String>>, relaunches: Cell<u32> }
    impl Pane {
        fn refusing(&self, refusal: &str) { *self.refusal.borrow_mut() = Some(refusal.to_owned()); }
    }
    impl Waker for Pane {
        fn resume(&self, _: &str, _: &str, key: &str) -> Result<Option<(String, String)>, String> {
            if let Some(refusal) = self.refusal.borrow().as_ref() {
                return Ok(Some(("held".to_owned(), refusal.clone())));
            }
            if self.word.get() == Some("sent") { self.keys.borrow_mut().insert(key.into(), json!(true)); }
            Ok(self.word.get().map(|w| (w.to_owned(), "the fixture's pane".to_owned())))
        }
        fn typed_rows(&self, _: &str) -> BTreeMap<String, Value> { self.keys.borrow().clone() }
        fn relaunch(&self, _: &str) -> Result<Said, String> {
            self.relaunches.set(self.relaunches.get() + 1);
            Ok(Said { ok: true, words: "the fixture's relaunch".into() })
        }
    }

    struct Rig {
        dir: PathBuf, door: Door, pane: Pane, answer: Arc<Mutex<Answer>>, told: RefCell<Vec<String>>,
        /// What the stop answers, what the resume answers, and how often each was asked.
        stop: RefCell<Result<Said, String>>, stops: Cell<u32>, back: Cell<bool>, resumes: Cell<u32>, tickets: RefCell<Vec<String>>,
    }
    impl Drop for Rig { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("wall-resume-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".state")).unwrap();
            std::fs::write(dir.join("settings.json"), "{}").unwrap();
            let answer = Arc::new(Mutex::new(Answer::Not("nothing ran".into())));
            let read = Arc::clone(&answer);
            let door = Door::new(&dir).with_answered(Arc::new(move |_, _, _| read.lock().unwrap().clone()));
            Rig { dir, door, pane: Pane { word: Cell::new(Some("sent")), keys: RefCell::default(), refusal: RefCell::default(), relaunches: Cell::new(0) }, answer, told: RefCell::default(),
                stop: RefCell::new(Ok(Said { ok: true, words: "stopped".into() })), stops: Cell::new(0), back: Cell::new(true), resumes: Cell::new(0), tickets: RefCell::default() }
        }
        fn with<R>(&self, act: impl FnOnce(&Seams<'_>) -> R) -> R {
            let lanes = |_: &str| (Vec::new(), None);
            let tickets = |_: &str| (Some(self.tickets.borrow().clone()), None);
            let stop = |_: &str, _: &str| { self.stops.set(self.stops.get() + 1); self.stop.borrow().clone() };
            let resume = |_: &str, _: &str| { self.resumes.set(self.resumes.get() + 1); Ok(Said { ok: self.back.get(), words: "the fixture's resume".into() }) };
            let tell = |_: &str, text: &str, _: &str| self.told.borrow_mut().push(text.to_owned());
            act(&Seams { lanes: &lanes, tickets: &tickets, stop: Some(&stop), resume: Some(&resume), waker: Some(&self.pane), quiet: None, tell: &tell, hands: None })
        }
        fn enter(&self, until: f64, now: f64) -> String {
            self.with(|s| self.door.enter(s, SEAT, &Wall { until, reading: "429", since: now, meter: &|| Err("no meter".into()), login: None, refused_at: None }, now))
        }
        /// A watch-only wall (a vendor CLI's pane, never stopped): its seat is typed at, never stopped, exactly as agy's is.
        fn watch(&self, until: f64, now: f64) {
            self.door.enter_watch(SEAT, until, "agy quota", now, now, Some("told"), SENDER).unwrap();
        }
        fn tick(&self, now: f64) -> Vec<String> { self.with(|s| self.door.tick(s, now)) }
        fn entry(&self) -> Value { self.door.held().unwrap()[SEAT].clone() }
        fn acts(&self) -> usize { self.told.borrow().iter().filter(|t| t.starts_with("[ACT]")).count() }
        fn keeps_running(&self) { *self.stop.borrow_mut() = Ok(Said { ok: false, words: "not stopped: a tool call runs".into() }); }
    }

    /// The no-key page's refusal, as the pane host writes it: the page's own words, and the one phrase
    /// [`cliprompt::NO_KEY_PHRASE`] the wall door keys on ([`cliprompt::unsent`] carries it through `HostError`'s Display).
    const NO_KEY_REFUSAL: &str = "refused [cli_prompt]: its pane shows \"Antigravity CLI  quota limit reached\" \
        (whose first line buys credits); no key is ever pressed on this page, so nothing was typed; stop and start the seat \
        (`fleet seat relaunch <seat> --no-drain`) instead";

    /// A seat's rest stands, written by a hand (not the door): the agent rests by a person's word.
    fn rest_by_hand(dir: &Path, seat: &str, until: f64, now: f64) {
        rest::mark(dir, seat, "the owner said rest", "a-teammate", "owner", Some(until), now).unwrap();
    }

    #[test]
    fn a_no_key_page_past_its_hour_is_restarted_once_and_nothing_is_typed() {
        let r = Rig::new("no-key");
        r.pane.refusing(NO_KEY_REFUSAL);
        r.watch(AT + 3_600.0, AT);
        r.tick(AT + 3_600.0 + 60.0);
        let entry = r.entry();
        assert_eq!(entry["relaunch_asked"], json!(true), "the restart was asked once: {entry}");
        assert_eq!(r.pane.relaunches.get(), 1, "one restart: {}", r.pane.relaunches.get());
        assert!(r.pane.keys.borrow().is_empty(), "no key or letter was typed into the page");
        assert!(r.told.borrow().iter().all(|t| !t.starts_with("[ACT]")), "its lead is not told, for it came back");
    }

    #[test]
    fn a_no_key_page_before_its_hour_is_left_alone() {
        let r = Rig::new("no-key-early");
        r.pane.refusing(NO_KEY_REFUSAL);
        r.watch(AT + 3_600.0, AT);
        let lines = r.tick(AT + 60.0);
        let entry = r.entry();
        assert_eq!(r.pane.relaunches.get(), 0, "nothing was restarted before the hour");
        assert!(entry["relaunch_asked"].is_null(), "{entry}");
        assert!(r.pane.keys.borrow().is_empty(), "nothing was typed");
        assert!(open(r.entry().as_object().unwrap()), "the wall still stands: {entry}");
        assert!(lines.iter().all(|l| !l.contains("relaunch")), "{lines:?}");
    }

    #[test]
    fn a_no_key_page_is_restarted_once_even_when_the_page_stands_again() {
        let r = Rig::new("no-key-once");
        r.pane.refusing(NO_KEY_REFUSAL);
        r.watch(AT + 3_600.0, AT);
        r.tick(AT + 3_600.0 + 60.0);
        assert_eq!(r.pane.relaunches.get(), 1, "the first restart: {}", r.pane.relaunches.get());
        let after = r.entry()["relaunch_asked"].clone();
        r.tick(AT + 3_600.0 + 120.0);
        r.tick(AT + 3_600.0 + 180.0);
        assert_eq!(r.pane.relaunches.get(), 1, "the page standing again asked no second restart: {}", r.pane.relaunches.get());
        assert_eq!(r.entry()["relaunch_asked"], after, "the asked flag stands: {}", r.entry());
    }

    // danger: money: a hand's rest is restarted over and a key typed into agy's limit page buys credits; this test is the one that proves a hand's rest is honoured and nothing is typed.
    #[test]
    fn an_agent_at_rest_by_a_hand_is_not_restarted() {
        let r = Rig::new("no-key-rest");
        r.pane.refusing(NO_KEY_REFUSAL);
        r.watch(AT + 3_600.0, AT);
        rest_by_hand(&r.dir, SEAT, AT + 86_400.0, AT);
        let lines = r.tick(AT + 3_600.0 + 60.0);
        assert_eq!(r.pane.relaunches.get(), 0, "a hand's rest was not restarted over");
        let entry = r.entry();
        assert!(entry["relaunch_asked"].is_null(), "the restart was not even asked: {entry}");
        assert!(r.pane.keys.borrow().is_empty(), "nothing was typed into the page");
        assert!(entry["released"].is_number(), "the hand's rest ended the wall, as every other page does: {entry}");
        assert!(lines.iter().any(|l| l.contains("released")), "{lines:?}");
    }

    /// A pane whose screen stands on agy's quota limit page, captured in production: `cliprompt::tests::AGY_LIMIT_PAGE`.
    /// Its first option (`> Add AI credits`) buys credits, so no key, letter or Enter may ever be pressed into it.
    const AGY_PAGE: &str = crate::cliprompt::tests::AGY_LIMIT_PAGE;

    /// A pane host that reads only the limit page, and remembers every byte it was asked to send. `stop` counts the pane's
    /// close, the one act a restart's own door takes; a key press is counted nowhere, because a press is the fault.
    #[derive(Default)]
    struct PageHost { sent: std::sync::Mutex<Vec<String>>, stops: std::sync::atomic::AtomicU32 }
    impl PageHost {
        fn presses(&self) -> Vec<String> { self.sent.lock().unwrap().clone() }
        fn stopped(&self) -> u32 { self.stops.load(std::sync::atomic::Ordering::Relaxed) }
    }
    impl crate::host::PaneHost for PageHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<crate::host::Pane>, crate::host::HostError> { Ok(Vec::new()) }
        fn start(&self, _: &crate::host::Start) -> Result<String, crate::host::HostError> { Err(crate::host::HostError::refused("a restart starts its own pane")) }
        fn tail(&self, _: &str, _: usize) -> Result<String, crate::host::HostError> { Ok(AGY_PAGE.to_owned()) }
        fn send(&self, _: &str, text: &str, _: bool) -> Result<(), crate::host::HostError> {
            self.sent.lock().unwrap().push(text.to_owned());
            Ok(())
        }
        fn stop(&self, _: &str) -> Result<(), crate::host::HostError> {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    /// The turn read of a seat whose pane stands on the limit page: the real production path, over the real cliprompt table
    /// (`gather::LiveReads::turn` -> `blocked_at` -> `cliprompt::asking` -> `cliprompt::blocked`). No `TURN_JAMMED` is
    /// written here by hand; the word comes off the screen the pane host reads.
    struct PageReads<'a> { panes: &'a dyn crate::gather::Panes, settings: &'a dyn crate::host::Settings }
    impl<'a> PageReads<'a> {
        fn turn(&self, rec: &Map<String, Value>, pane: &crate::host::Pane) -> Result<(String, String), String> {
            let cache = crate::gather::LiveCache::default();
            let reads = crate::gather::LiveReads {
                global_dir: std::path::Path::new("/nonexistent"), proc_root: std::path::Path::new("/nonexistent"),
                settings: self.settings, panes: self.panes, now: AT + 3_720.0, cache: &cache, chat: None,
            };
            let (turn, why) = reads.turn(Some(rec), Some(pane), None, Some(true));
            let word = turn.as_word().ok_or_else(|| format!("its turn did not read a word: {turn:?}"))?;
            Ok((word.to_owned(), why.unwrap_or_default()))
        }
    }

    // danger: money: agy's limit page opens with the cursor on "> Add AI credits", so a key, letter or Enter typed into it buys credits; this test is the one that proves the door restarts the seat instead of typing.
    #[test]
    fn a_seat_on_agys_limit_page_is_restarted_once_after_its_hour_and_nothing_is_typed() {
        // A pane of the real host, reading the real page: its last output is 5h12m old, so `turn` reads it quiet, and its
        // screen stands on the limit page, so the quiet pane reads TURN_JAMMED with `cliprompt::blocked`'s words.
        let host = PageHost::default();
        let pane = crate::host::Pane { handle: HANDLE.into(), alive: true, last_output_s: Some(18_720.0), ..crate::host::Pane::default() };
        let panes = PagePanes { host: &host };
        let shipped: BTreeMap<String, Value> = crate::duty::shipped_defaults().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let settings = crate::host::MapSettings(&shipped);
        let rec = json!({
            "seat": SEAT, "harness": crate::recipe::VENDOR_CLI, "family": "agy", "cli": "agy",
            "pane_host": "orca", "handle": HANDLE,
        });
        let (turn, why) = PageReads { panes: &panes, settings: &settings }.turn(rec.as_object().unwrap(), &pane).unwrap();
        assert_eq!(turn, crate::state::TURN_JAMMED, "a quiet pane on the limit page reads jammed, naming it: {why}");
        assert!(why.contains(crate::cliprompt::NO_KEY_PHRASE), "the words say no key is ever pressed on this page: {why}");

        // The door's waker answers the resume through the REAL `unjam`: a jammed turn whose CLI has no measured Escape
        // dismiss key is held, and its held words carry the turn detail — which is what the door's no-key arm matches.
        let mut ledger = crate::wake::panewake::Ledger::default();
        let mut clock = || AT + 3_720.0;
        let mut sleep = |_: f64| {};
        let held = crate::wake::panewake::continue_pane(
            SEAT, rec.as_object().unwrap(), &|| None, "orca", HANDLE, &|_| None,
            &|record| PageReads { panes: &panes, settings: &settings }.turn(record, &pane),
            None, &host, rec.as_object().unwrap(), &mut ledger, "the owed turn", &key(),
            &mut clock, &mut sleep, None,
        );
        assert_eq!(held.status, "held", "the jammed page is held, not typed into: {held:?}");
        assert!(held.why.contains(crate::cliprompt::NO_KEY_PHRASE), "the held words carry the no-key phrase: {}", held.why);
        assert!(host.presses().is_empty(), "unjam typed nothing into the page: {:?}", host.presses());

        // A waker that answers the resume with the words `unjam` produced, and restarts the seat the way its own refusal
        // names it — stopping the pane, the one act a restart takes, and pressing no key on the way.
        let waker = PageWaker { host: &host, refusal: held.why.clone(), relaunches: Default::default() };
        let dir = std::env::temp_dir().join(format!("wall-no-key-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        let door = Door::new(&dir);
        let lanes = |_: &str| (Vec::new(), None);
        let tickets = |_: &str| (Some(Vec::new()), None);
        let tell = |_: &str, _: &str, _: &str| {};
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: Some(&waker), quiet: None, tell: &tell, hands: None };
        door.enter_watch(SEAT, AT + 3_600.0, "agy quota", AT, AT, Some("told"), SENDER).unwrap();
        // Before the hour: nothing happens, no restart, nothing typed.
        let before = door.tick(&seams, AT + 60.0);
        assert_eq!(waker.asked(), 0, "nothing was restarted before the hour");
        assert!(host.presses().is_empty(), "nothing was typed into the page before the hour");
        assert!(before.iter().all(|l| !l.contains("relaunch")), "{before:?}");
        // Past the hour: the door restarts the seat ONCE, and types nothing into the page.
        let after = door.tick(&seams, AT + 3_600.0 + 60.0);
        assert_eq!(waker.asked(), 1, "the restart was asked once after its hour");
        assert!(host.presses().is_empty(), "no key, letter or Enter was typed into the page: {:?}", host.presses());
        assert_eq!(host.stopped(), 1, "the restart stopped the pane once, and only once");
        let entry = door.held().unwrap()[SEAT].clone();
        assert_eq!(entry["relaunch_asked"], json!(true), "the asked flag stands: {entry}");
        assert!(after.iter().any(|l| l.contains("relaunch")), "{after:?}");
        // A later tick asks no second restart while the page stands again.
        door.tick(&seams, AT + 3_600.0 + 120.0);
        assert_eq!(waker.asked(), 1, "the page standing again asked no second restart");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const HANDLE: &str = "h1";

    /// The wall door's own typed key for the first try of a watch-only entry.
    fn key() -> String { format!("wall-door/{SEAT}@{}", AT as i64) }

    /// A pane reader over one pane host: its panes list and its tails both come from the host, as a real host's do.
    struct PagePanes<'a> { host: &'a PageHost }
    impl<'a> crate::gather::Panes for PagePanes<'a> {
        fn panes(&self, _: Option<&str>) -> Result<Vec<crate::host::Pane>, String> { Ok(Vec::new()) }
        fn tail(&self, _: Option<&str>, handle: &str, _: usize, _: bool) -> Result<String, String> {
            crate::host::PaneHost::tail(self.host, handle, 40).map_err(|e| e.to_string())
        }
    }

    /// A waker that answers a resume with the words the real path produced, and restarts by stopping the pane — the one act
    /// a restart takes — pressing no key into it on the way.
    struct PageWaker<'a> { host: &'a PageHost, refusal: String, relaunches: std::sync::atomic::AtomicU32 }
    impl<'a> PageWaker<'a> {
        fn asked(&self) -> u32 { self.relaunches.load(std::sync::atomic::Ordering::Relaxed) }
    }
    impl<'a> crate::walldoor::Waker for PageWaker<'a> {
        fn resume(&self, _: &str, _: &str, _: &str) -> Result<Option<(String, String)>, String> {
            Ok(Some(("held".to_owned(), self.refusal.clone())))
        }
        fn typed_rows(&self, _: &str) -> BTreeMap<String, Value> { BTreeMap::new() }
        fn relaunch(&self, _: &str) -> Result<crate::walldoor::Said, String> {
            self.relaunches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::host::PaneHost::stop(self.host, HANDLE).map_err(|e| e.to_string())?;
            Ok(crate::walldoor::Said { ok: true, words: "relaunched with no key pressed".into() })
        }
    }

    #[test]
    fn a_seat_kept_running_by_its_work_is_stopped_on_a_later_tick_and_a_short_wall_only_rests_it() {
        let r = Rig::new("stop");
        r.keeps_running();
        assert!(r.enter(AT + 86_400.0, AT).contains("a tool call runs"));
        assert!(r.tick(AT + 60.0).is_empty() && r.stops.get() == 2, "the same words are said once");
        *r.tickets.borrow_mut() = vec!["t-1".into()];
        assert!(r.tick(AT + 120.0)[0].contains("t-1") && r.stops.get() == 2, "a queued ticket is named and no stop asked: {}", r.entry());
        r.tickets.borrow_mut().clear();
        *r.stop.borrow_mut() = Ok(Said { ok: true, words: "stopped".into() });
        r.tick(AT + 180.0);
        assert_eq!((r.entry()["stopped"].clone(), r.stops.get()), (json!(true), 3));
        r.tick(AT + 240.0);
        assert_eq!(r.stops.get(), 3, "a stopped seat is not stopped again");
        let short = Rig::new("short");
        let said = short.enter(AT + 5_000.0, AT);
        short.tick(AT + 60.0);
        assert!(said.contains("shorter than wall door stop min") && short.stops.get() == 0 && short.entry()["stopped"] == json!(false), "{said}");
    }

    /// The seat's turn after its wall is refused at a NEW wall (weekly after hourly): the entry is still open, waiting for an
    /// answer, and its rest is over. That wall is watched to its own date, or nothing would bring the seat back at it.
    // danger: stuck: a vendor seat walled again right after its wake never wakes at the new reset.
    #[test]
    fn a_new_wall_met_by_the_resumed_turn_is_watched_to_its_own_date() {
        let r = Rig::new("wall-again");
        r.door.enter_watch(SEAT, AT + 3600.0, "hourly", AT, AT, Some("told"), SENDER).unwrap();
        r.tick(AT + 3700.0);
        assert_eq!((r.entry()["resume_tries"].clone(), r.pane.keys.borrow().len()), (json!(1), 1), "{}", r.entry());
        let next = AT + 86_400.0;
        let (_, changed) = r.door.enter_watch(SEAT, next, "weekly", AT + 3710.0, AT + 3710.0, Some("told again"), SENDER).unwrap();
        assert!(changed && r.entry()["until"] == json!(next) && r.entry()["resume_tries"].is_null(), "{}", r.entry());
        assert!(matches!(wall_state(&Records::global(&r.dir), SEAT, next - 1.0), Ok(WallState::Open { .. })), "it rests until then");
        r.tick(next + 100.0);
        assert_eq!(r.pane.keys.borrow().len(), 2, "it is typed again at the new date: {}", r.entry());
    }

    /// The same standing wall read again with a later reset carries its rest on; the id fleet printed, short too, releases it,
    /// another one does not.
    // danger: stuck: a wall drawn longer on a second look wakes its seat into the wall, or its printed id releases nothing.
    #[test]
    fn a_longer_reset_carries_a_watched_wall_on_and_its_short_id_releases_it() {
        let r = Rig::new("longer");
        let (id, _) = r.door.enter_watch(SEAT, AT + 3600.0, "hourly", AT, AT, Some("told"), SENDER).unwrap();
        let (_, changed) = r.door.enter_watch(SEAT, AT + 9000.0, "hourly", AT + 60.0, AT + 60.0, None, SENDER).unwrap();
        assert!(changed && r.entry()["until"] == json!(AT + 9000.0), "{}", r.entry());
        r.tick(AT + 3700.0);
        assert!(r.pane.keys.borrow().is_empty(), "nothing is typed at the first date: {}", r.entry());
        assert!(r.door.unpark(SEAT, Some("578f0088bce6"), "a-lead", "", AT + 3800.0).is_err() && open(r.entry().as_object().unwrap()));
        let short = crate::lifecycle::short_id(&id);
        assert!(matches!(r.door.unpark(SEAT, Some(&short), "a-lead", "", AT + 3800.0), Ok(Unparked::Released { .. })), "{short} of {id}");
        assert!(matches!(wall_state(&Records::global(&r.dir), SEAT, AT + 3900.0), Ok(WallState::Closed)));
        assert!(matches!(r.door.unpark(SEAT, None, "a-lead", "", AT + 3900.0), Ok(Unparked::Unchanged { .. })), "a repeat changes nothing");
    }

    /// A stated reset is drawn to the minute, cut: the turn goes in `seats.wall_continue_skew_s` after it, never on it.
    #[test]
    fn a_watched_wall_wakes_its_skew_after_the_stated_reset() {
        let r = Rig::new("skew");
        r.door.enter_watch(SEAT, AT + 3600.0, "hourly", AT, AT, Some("told"), SENDER).unwrap();
        r.tick(AT + 3629.0);
        assert!(r.pane.keys.borrow().is_empty(), "{}", r.entry());
        r.tick(AT + 3631.0);
        assert_eq!(r.pane.keys.borrow().len(), 1, "{}", r.entry());
    }

    /// A freeze that failed but may hold the tree stops nothing: a stop would end a pane whose processes stand frozen.
    // danger: lost-data: a half-frozen seat's pane ended under its helpers.
    #[test]
    fn a_refused_freeze_that_kept_its_custody_stops_nothing() {
        for (kept, stops) in [(Ok(true), 0), (Err("its cgroup does not read".to_owned()), 0), (Ok(false), 1)] {
            let mut r = Rig::new(&format!("custody{kept:?}").replace(['"', '(', ')', ' '], ""));
            let held = kept.clone();
            r.door = r.door.clone().with_freezer(FreezerSeam {
                freeze: Arc::new(|_, _, _, _| Err("never read frozen".into())), retained: Arc::new(move |_| held.clone()), thaw: Arc::new(|_, _| Ok(true)),
            });
            r.enter(AT + 86_400.0, AT);
            assert_eq!(r.stops.get(), stops, "{kept:?}: {}", r.entry());
        }
    }

    /// An entry a later release writes for a vendor CLI it only watches (`watch_only`) is never stopped by this one, so going
    /// back to it over a standing wall ends no pane.
    // danger: lost-data: the helpers inside a watched vendor CLI's pane end with it after a release is taken back.
    #[test]
    fn an_entry_that_is_only_watched_is_never_stopped() {
        let r = Rig::new("watch-only");
        r.keeps_running();
        r.enter(AT + 86_400.0, AT);
        r.tick(AT + 60.0);
        assert_eq!(r.stops.get(), 2, "control: the door asks again for a seat it still owes its stop");
        let mut held = r.door.held().unwrap();
        held[SEAT]["watch_only"] = json!(true);
        std::fs::write(r.dir.join(".state").join(RECORD), Value::Object(held).to_string()).unwrap();
        r.tick(AT + 120.0);
        assert_eq!((r.stops.get(), r.entry()["stopped"].clone()), (2, json!(false)), "{}", r.entry());
    }

    /// A busy, refusing or silent pane and a refused resume are each tried a set number of times, then the lead is told once.
    #[test]
    fn a_resume_nothing_answers_is_retried_at_its_pace_then_told_once() {
        for (word, back) in [(Some("running"), true), (Some("held"), true), (Some("sent"), true), (None, false)] {
            let r = Rig::new(&format!("{word:?}{back}").replace(['"', '(', ')'], ""));
            r.keeps_running();
            r.pane.word.set(word);
            r.back.set(back);
            let end = AT + 86_400.0;
            r.enter(end, AT);
            let mut now = end;
            for n in 1..=5 {
                r.tick(now);
                r.tick(now + LOOK - 1.0);
                assert_eq!((r.entry()["resume_tries"].clone(), r.entry()["resumed"].is_null()), (json!(n), true), "{word:?}: {}", r.entry());
                now += LOOK;
            }
            assert_eq!(r.acts(), 0);
            r.tick(now);
            r.tick(now + LOOK);
            assert!(r.acts() == 1 && r.entry()["resumed"].is_null() && r.entry()["release_why"].as_str().unwrap().contains("no answer after 5 tries"), "{word:?}: {}", r.entry());
            if word == Some("sent") { assert_eq!(r.pane.keys.borrow().len(), 5, "each try is its own typed row"); }
            if word.is_none() { assert_eq!(r.resumes.get(), 5); }
        }
    }

    #[test]
    fn a_line_whose_answer_cannot_be_read_is_typed_once() {
        let r = Rig::new("unread");
        r.keeps_running();
        *r.answer.lock().unwrap() = Answer::Unread("no record of it".into());
        let end = AT + 86_400.0;
        r.enter(end, AT);
        for n in 0..8 { r.tick(end + LOOK * f64::from(n)); }
        assert_eq!((r.pane.keys.borrow().len(), r.acts()), (1, 0), "{}", r.entry());
        assert!(r.entry()["resumed"].is_number() && r.entry()["resume_said"] == json!("its line is in; whether it answered cannot be read"), "{}", r.entry());
    }

    /// The door stopped it; its first resume failed, the second took, it answered, and a new wall opens a new entry.
    #[test]
    fn a_stopped_seat_comes_back_when_it_answers_and_walls_anew_as_a_new_entry() {
        let r = Rig::new("again");
        let end = AT + 86_400.0;
        r.enter(end, AT);
        assert_eq!(r.entry()["stopped"], json!(true));
        r.back.set(false);
        r.pane.word.set(None);
        r.tick(end);
        r.back.set(true);
        r.tick(end + LOOK);
        assert!(r.resumes.get() == 2 && r.entry()["resumed"].is_null(), "a started seat has not answered yet: {}", r.entry());
        let Value::Object(entry) = r.entry() else { panic!("an entry") };
        assert!(Door::first_line(&entry).contains("Your process was stopped for the wall"), "each try says what its stop ended: {}", Door::first_line(&entry));
        // It walls again before it answers: a new entry, resting it until the new wall's end.
        let next = end + LOOK + 5.0;
        r.enter(next + 86_400.0, next);
        assert_eq!((r.entry()["until"].clone(), r.entry()["resume_tries"].is_null()), (json!(next + 86_400.0), true), "{}", r.entry());
        r.tick(next + 86_400.0);
        *r.answer.lock().unwrap() = Answer::Answered("a reply".into());
        r.tick(next + 86_400.0 + 1.0);
        assert!(r.entry()["resumed"].is_number() && r.entry()["resume_said"].as_str().unwrap().contains("it answered: a reply"), "{}", r.entry());
        assert_eq!(r.acts(), 0);
    }
}

#[cfg(test)]
mod row_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// These teeth are about WHAT is offered, so the wall offers it as it is entered (when: duty/wall_account_tests.rs).
    fn offered_at_once(global: &Path) -> Door {
        std::fs::create_dir_all(global).unwrap();
        Door::new(global).with_cover_after(0.0)
    }

    #[test]
    fn cover_is_for_unfinished_tasks_not_goals_and_never_pings_the_resting_seat() {
        let dir = std::env::temp_dir().join(format!("wall-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let door = offered_at_once(&dir);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("goal/1", json!({"kind":"goal", "status":"in_progress", "state":"met"})),
                ("task/2", json!({"kind":"task", "status":"open", "state":"done"})),
                ("task/3", json!({"kind":"task", "status":"open", "state":"abandoned"})),
                ("task/4", json!({"status":"open", "landed":{"sha":"123abc456def"}})),
                ("task/5", json!({"kind":"task", "status":"in_progress", "tip":"fedcba987654", "landed":{"sha":"123abc456def"}})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, mut row)| {
                row["owner"] = json!("builder");
                row["project"] = json!("alpha");
                (id.into(), Arc::new(row.as_object().unwrap().clone()))
            }).collect()))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let room: crate::duty::RoomNotice = Arc::new(move |_, text, _| {
            sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        let seams = Seams {
            lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None),
            stop: None, resume: None, waker: None, quiet: None, tell: &|_, _, _| {}, hands: None,
        };
        let wall = Wall { until: 5000.0, since: 100.0, reading: "429", meter: &|| Err("no meter".into()), login: None, refused_at: None };
        door.with_rows(rows, room).enter(&seams, "builder", &wall, 101.0);
        let sent = posts.lock().unwrap();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("task/4") && sent[0].contains("landed 123abc456def") && !sent[0].contains("tip 123abc456def"));
        assert!(sent[1].contains("task/5") && sent[1].contains("last tip fedcba987654"));
        assert!(sent.iter().all(|text| !text.contains("@builder")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_undone_row_is_posted_once_per_wall_even_after_restart() {
        let dir = std::env::temp_dir().join(format!("wall-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base_door = offered_at_once(&dir);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("task/1", json!({"status":"open", "owner":"builder", "project":"alpha", "priority":"P1", "tip":"abcdef123456"})),
                ("task/2", json!({"status":"closed", "state":"done", "owner":"builder", "project":"alpha"})),
                ("task/3", json!({"status":"open", "owner":"builder", "refs":["claimed:next"], "project":"alpha"})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let room: crate::duty::RoomNotice = Arc::new(move |room, text, key| {
            sink.lock().unwrap().push((room.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        let seams = Seams {
            lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None),
            stop: None, resume: None, waker: None, quiet: None, tell: &|_, _, _| {}, hands: None,
        };
        let wall = Wall { until: 5000.0, since: 100.0, reading: "429", meter: &|| Err("no meter".into()), login: None, refused_at: None };
        let door = base_door.with_rows(rows.clone(), room.clone());
        let said = door.enter(&seams, "builder", &wall, 101.0);
        {
            let sent = posts.lock().unwrap();
            assert_eq!(sent.len(), 1, "{said}: {sent:?}");
            assert_eq!(sent[0].0, "alpha");
            assert!(["task/1", "P1", "abcdef123456"].iter().all(|s| sent[0].1.contains(s)), "{sent:?}");
        }
        door.enter(&seams, "builder", &wall, 102.0);
        let restarted = offered_at_once(&dir).with_rows(rows, room.clone());
        restarted.enter(&seams, "builder", &Wall { since: 103.0, ..wall }, 104.0);
        assert_eq!(posts.lock().unwrap().len(), 1);
        restarted.enter(&seams, "builder", &Wall { until: 6000.0, ..wall }, 105.0);
        let sent = posts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0].2, sent[1].2);
        drop(sent);
        let waiting: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("task/1", json!({"status":"open", "owner":"builder", "project":"alpha"})),
                ("task/11", json!({"status":"open", "owner":"builder", "project":"alpha"})),
                ("task/8", json!({"status":"open", "owner":"next", "after":["task/1"]})),
                ("task/9", json!({"status":"open", "owner":"next", "waits_for":"the asked lane, after it lands"})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
        });
        let lanes = |_: &str| (vec![json!({"branch":"lane/asked"}), json!({"branch":"lane/quiet"})], None);
        for (minutes, rows_moved, lanes_moved) in [(20.0, 0, 0), (45.0, 1, 1), (90.0, 2, 2)] {
            let table = dir.join(format!("m{minutes}"));
            let table_door = offered_at_once(&table);
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&sent);
            let room: crate::duty::RoomNotice = Arc::new(move |_, text, _| { sink.lock().unwrap().push(text.to_owned()); Ok(()) });
            let reroutes = Mutex::new(0);
            let tell = |_: &str, text: &str, _: &str| if text.starts_with("[ACT] reroute") { *reroutes.lock().unwrap() += 1 };
            let seams = Seams { lanes: &lanes, tell: &tell, ..seams };
            let wall = Wall { until: 100.0 + minutes * 60.0, ..wall };
            let said = table_door.with_rows(Arc::clone(&waiting), room).enter(&seams, "builder", &wall, 101.0);
            assert_eq!((sent.lock().unwrap().len(), *reroutes.lock().unwrap()), (rows_moved, lanes_moved), "{minutes} min: {said}");
        }
        let unread: crate::healthtick::RowsFn = Arc::new(|| Err("bad ledger".into()));
        let broken = offered_at_once(&dir).with_rows(unread, room);
        let said = broken.enter(&seams, "builder", &Wall { until: 7000.0, ..wall }, 106.0);
        assert!(said.contains("bad ledger"), "{said}");
        assert_eq!(posts.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_row_a_stand_down_holds_is_never_offered_for_cover() {
        let dir = std::env::temp_dir().join(format!("wall-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = offered_at_once(&dir);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("task/1", json!({"status":"open", "owner":"builder", "project":"alpha", "priority":"P1"})),
                ("task/2", json!({"status":"open", "owner":"builder", "project":"alpha", "priority":"P1",
                    "standdown": {"by": "lead", "reason": "a provider's safety refusal", "until": 9000.0}})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let room: crate::duty::RoomNotice = Arc::new(move |_, text, _| {
            sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        let seams = Seams {
            lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None),
            stop: None, resume: None, waker: None, quiet: None, tell: &|_, _, _| {}, hands: None,
        };
        let wall = Wall { until: 5000.0, since: 100.0, reading: "429", meter: &|| Err("no meter".into()), login: None, refused_at: None };
        // The binding reads a hold as the task door does: one whose end lies ahead holds its row.
        let held: crate::healthtick::StoodDownFn = Arc::new(|rows, now| {
            rows.iter()
                .filter(|(_, row)| row.get("standdown").and_then(|s| s.get("until")).and_then(Value::as_f64).is_some_and(|until| until > now))
                .map(|(id, _)| id.clone())
                .collect()
        });
        let said = offered_at_once(&dir).with_rows(Arc::clone(&rows), Arc::clone(&room)).with_stood_down(Arc::clone(&held)).enter(&seams, "builder", &wall, 101.0);
        {
            let sent = posts.lock().unwrap();
            assert_eq!(sent.len(), 1, "{said}: {sent:?}");
            assert!(sent[0].contains("task/1") && !sent[0].contains("task/2"), "{sent:?}");
        }
        assert!(said.contains("1 open task(s) posted for cover; 1 under a stand-down was not"), "{said}");
        // The tooth: a binding that holds the other row leaves task/1 out and offers task/2.
        let other: crate::healthtick::StoodDownFn = Arc::new(|rows, _| rows.keys().filter(|id| id.as_str() == "task/1").cloned().collect());
        offered_at_once(&dir).with_rows(Arc::clone(&rows), Arc::clone(&room)).with_stood_down(other).enter(&seams, "builder", &Wall { until: 6000.0, ..wall }, 105.0);
        {
            let sent = posts.lock().unwrap();
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert!(sent[1].contains("task/2") && !sent[1].contains("task/1"), "{sent:?}");
        }
        // Unbound, a stand-down is not read: the door does what it did before the binding.
        offered_at_once(&dir).with_rows(Arc::clone(&rows), Arc::clone(&room)).enter(&seams, "builder", &Wall { until: 7000.0, ..wall }, 106.0);
        assert_eq!(posts.lock().unwrap().len(), 4, "both rows again, as before the binding");

        // Delayed cover path (`COVER_AFTER_DEFAULT_S` = 300 s): `cover_later` also leaves held rows out.
        let later_dir = std::env::temp_dir().join(format!("wall-held-later-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&later_dir);
        std::fs::create_dir_all(&later_dir).unwrap();
        let later_posts = Arc::new(Mutex::new(Vec::new()));
        let later_sink = Arc::clone(&later_posts);
        let later_room: crate::duty::RoomNotice = Arc::new(move |_, text, _| {
            later_sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        let door = Door::new(&later_dir).with_rows(rows, later_room).with_stood_down(held);
        door.enter(&seams, "builder", &wall, 101.0);
        assert!(later_posts.lock().unwrap().is_empty(), "deferred until cover_at");
        let lines = door.cover_later(&seams, 402.0, None);
        {
            let sent = later_posts.lock().unwrap();
            assert_eq!(sent.len(), 1, "{lines:?}: {sent:?}");
            assert!(sent[0].contains("task/1") && !sent[0].contains("task/2"), "{sent:?}");
        }
        std::fs::remove_dir_all(later_dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod wall_state_tests {
    use super::*;
    use serde_json::json;

    fn state_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("walldoor-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    #[test]
    fn a_rest_is_open_until_its_date_then_due_and_confirmed_only_by_the_door() {
        let global = state_home("rest");
        let at = Records::global(&global);
        assert_eq!(wall_state(&at, "s1", 1000.0).unwrap(), WallState::Closed);
        let rested = rest::mark(&global, "s1", "walled; date a guess", "a-lead", "owner", Some(2000.0), 900.0).unwrap();
        assert!(matches!(wall_state(&at, "s1", 1000.0).unwrap(), WallState::Open { resume_at: Some(r), hold: Hold::Rest(_) } if r == 2000.0));
        assert!(matches!(wall_state(&at, "s1", 2001.0).unwrap(), WallState::Due { confirmed: false, .. }));
        Door::new(&global).adopt("s1", &rested).unwrap();
        assert!(matches!(wall_state(&at, "s1", 2001.0).unwrap(), WallState::Due { confirmed: true, .. }));
        rest::end(&global, "s1", "a-lead", "owner", None, 2002.0).unwrap();
        assert_eq!(wall_state(&at, "s1", 2003.0).unwrap(), WallState::Closed, "an ended rest closes the wall");
        let passes = |_: &rest::RestRecord| true;
        rest::mark(&global, "s1", "maintenance", "drain", "derived", Some(5000.0), 2004.0).unwrap();
        assert_eq!(wall_state(&Records { passes: Some(&passes), ..at }, "s1", 2005.0).unwrap(), WallState::Closed, "a rest the caller passes holds nothing");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_park_or_freeze_holds_even_when_the_only_rest_evidence_is_global_or_lapsed() {
        let global = state_home("parkfreeze");
        let at = Records::global(&global);
        let freeze = crate::lifecycle::freeze_path(&global, crate::lifecycle::FREEZE_RECORD_DIR, "s4");
        std::fs::create_dir_all(freeze.parent().unwrap()).unwrap();
        std::fs::write(&freeze, json!({"seat": "s4", "frozen_at": 900.0, "until": 5000.0, "reason": "wall"}).to_string()).unwrap();
        assert!(matches!(wall_state(&at, "s4", 1000.0).unwrap(), WallState::Open { resume_at: Some(r), hold: Hold::Freeze(_) } if r == 5000.0),
            "a standalone freeze holds over the global records");
        rest::mark(&global, "s4", "walled", "a-lead", "owner", Some(950.0), 900.0).unwrap();
        assert!(matches!(wall_state(&at, "s4", 1000.0).unwrap(), WallState::Open { hold: Hold::Freeze(_), .. }), "a lapsed rest does not hide the freeze");
        assert_eq!(wall_state(&at, "s4", 5001.0).unwrap(), WallState::Due { confirmed: false, rest: crate::wake::read::rest_record(&global, "s4").value().cloned().unwrap() },
            "past the freeze, the lapsed rest is due");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn an_unreadable_rest_or_park_is_err_never_closed() {
        let global = state_home("unread");
        std::fs::create_dir_all(crate::lifecycle::rest_path(&global, "s2").parent().unwrap()).unwrap();
        std::fs::write(crate::lifecycle::rest_path(&global, "s2"), "{").unwrap();
        assert!(wall_state(&Records::global(&global), "s2", 1.0).is_err(), "unreadable rest holds as Err");
        let freeze = crate::lifecycle::freeze_path(&global, crate::lifecycle::FREEZE_RECORD_DIR, "s3");
        std::fs::create_dir_all(freeze.parent().unwrap()).unwrap();
        std::fs::write(&freeze, "{").unwrap();
        assert!(wall_state(&Records::global(&global), "s3", 1.0).is_err(), "unreadable freeze holds as Err");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// danger: stuck: stack-fab tokens and comms read wall-door.json repeatedly; unchanged settled wall-door.json must read ~0 bytes and still invalidate on edit or symlink swap.
    #[cfg(target_os = "linux")]
    #[test]
    fn door_held_caches_unchanged_settled_file_and_invalidates_on_edit() {
        let global = state_home("held-cache");
        let state = global.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let path = state.join("wall-door.json");
        let make_doc = |until: f64| {
            let mut map = serde_json::Map::new();
            map.insert("s1".into(), json!({"since": 100.0, "until": until, "hold": "watch"}));
            let pad = "p".repeat(200);
            for i in 0..400 {
                map.insert(format!("pad-{i:04}"), json!({"since": 100.0, "resumed": 200.0, "note": &pad}));
            }
            serde_json::to_vec(&Value::Object(map)).unwrap()
        };
        let bytes = make_doc(5000.0);
        assert!(bytes.len() > 80 * 1024);
        std::fs::write(&path, &bytes).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let door = Door::new(&global);
        assert_eq!(door.held().unwrap()["s1"]["until"], json!(5000.0));

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            assert_eq!(door.held().unwrap()["s1"]["until"], json!(5000.0));
        }
        let warm_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_bytes < 16 * 1024,
            "20 warm Door::held calls on unchanged settled wall-door.json must read < 16 KiB (read {warm_bytes} B)"
        );

        let stage = state.join("wall-door.json.tmp");
        std::fs::write(&stage, make_doc(9000.0)).unwrap();
        std::fs::rename(&stage, &path).unwrap();
        assert_eq!(door.held().unwrap()["s1"]["until"], json!(9000.0));

        let decoy = state.join("decoy.json");
        std::fs::copy(&path, &decoy).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&decoy, &path).unwrap();
        assert!(door.held().is_none(), "symlinked wall-door.json must fail closed");

        let _ = std::fs::remove_dir_all(&global);
    }

    /// danger: stuck: enrich_roster checks open_wall_at for every seat; cloning the whole wall-door.json Map per seat wastes ~2.7 MiB per /seats build.
    #[test]
    fn open_wall_at_reads_shared_without_cloning_wall_door_map() {
        let global = state_home("open-wall-no-clone");
        let state = global.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let mut map = serde_json::Map::new();
        map.insert("s-open".into(), json!({"since": 100.0, "until": 5000.0, "hold": "watch"}));
        map.insert("s-expired".into(), json!({"since": 100.0, "until": 500.0, "hold": "watch"}));
        map.insert("s-released".into(), json!({"since": 100.0, "until": 5000.0, "released": 200.0, "hold": "watch"}));
        for i in 0..100 {
            map.insert(format!("pad-{i:03}"), json!({"since": 100.0, "resumed": 200.0, "hold": "watch"}));
        }
        std::fs::write(state.join("wall-door.json"), serde_json::to_vec(&Value::Object(map)).unwrap()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let door = Door::new(&global);

        HELD_CLONES.with(|c| c.set(0));
        for _ in 0..20 {
            let hit = door.open_wall_at("s-open", 1000.0).unwrap().unwrap();
            assert_eq!(hit, (5000.0, "watch".to_owned(), "walldoor:s-open@100".to_owned()));
            assert!(door.open_wall_at("s-expired", 1000.0).unwrap().is_none());
            assert!(door.open_wall_at("s-released", 1000.0).unwrap().is_none());
            assert!(door.open_wall_at("s-absent", 1000.0).unwrap().is_none());
        }
        let clones = HELD_CLONES.with(|c| c.get());
        assert_eq!(clones, 0, "open_wall_at must read held_shared without cloning wall-door.json (cloned {clones} times)");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// A home's own settings stand in for a seat's: one key at a time, Absent when the home holds no such key.
    struct MapSettings(Map<String, Value>);
    impl Settings for MapSettings {
        fn setting(&self, key: &str) -> crate::recipe::Lookup {
            self.0.get(key).cloned().map_or(crate::recipe::Lookup::Absent, crate::recipe::Lookup::Value)
        }
    }

    #[test]
    fn wall_continue_line_uses_fixed_default_and_formats_reset() {
        let absent = Knobs::read(&MapSettings(Map::new()));
        assert_eq!(absent.line, LINE_DEFAULT);
        assert!(absent.line_for(0.0).contains("its stated reset"));
    }

    /// A stored `seats.wall_continue_line` counts: the wall types the owner's own words, `{reset}` filled in, and a home
    /// that holds anything other than a string (or nothing) still takes the shipped line.
    #[test]
    fn wall_continue_line_counts_a_stored_value() {
        let mut held = Map::new();
        held.insert(LINE_KEY.to_owned(), json!("wall is back at {reset}; carry on and re-arm your beacon"));
        let stored = Knobs::read(&MapSettings(held.clone()));
        assert_eq!(stored.line, "wall is back at {reset}; carry on and re-arm your beacon");
        assert_eq!(stored.line_for(0.0), "wall is back at its stated reset; carry on and re-arm your beacon");

        held.insert(LINE_KEY.to_owned(), json!(42));
        assert_eq!(Knobs::read(&MapSettings(held.clone())).line, LINE_DEFAULT, "a stored line that is not a string takes the default");

        held.insert(LINE_KEY.to_owned(), json!(""));
        let off = Knobs::read(&MapSettings(held.clone()));
        assert!(off.line.is_empty(), "an empty stored line is the rollback: {off:?}");
        assert_eq!(type_continue(None, "s", &off.line, "k", 0.0, 0).0, "unbound");
    }
}

#[cfg(test)]
thread_local! {
    static HELD_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
