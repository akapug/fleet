//! What a fleet program may ask a seat to take: the one answer the idle-lane offer (resident/lanecap) and the lane-fill sample
//! (fleetd-front) both read.
//!
//! THE CLASS: an offer named rows nobody could take, one of them waiting on a customer for five more days. A seat that
//! cannot take what it is offered learns to ignore the offer.
//!
//! A ROW is held out ([`held_out_why`]) while the door, a stand-down, its own moved clock, a blocker, an unanswered close
//! proposal, a named person or the owner holds it: it is work for no seat.
//! A ROW whose next act or criterion waits for a date still ahead is neither offered nor started. A row that says no done
//! criterion is offered like any other, and only fleet starts no work on it ([`Rules::not_ready_why`]: lane-fill, the mover).
//! A SEAT is refused a row ([`Rules::refusal`]) it reviews, one that needs a strong family, and, while an order keeps its
//! family advisory (`ADVISORY_DEFAULT`, `codex=SIP`), any row but a read-only one.

use fleetd_infra::regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const ADVISORY_DEFAULT: [&str; 1] = ["codex=SIP"];
/// The mode word of a pool whose mode did not read.
pub const UNREAD: &str = "UNKNOWN";
/// Shipped default for `owner_asks.ask_pattern` (matches `shipped_fleet.json` and `fleetd-planner/src/settings.rs`).
pub const ASK_PATTERN_DEFAULT: &str = r"(?i)\b(?:owner (?:decides|to decide|will decide|must decide|has to decide)|open owner decisions?|pending (?:the )?owner|awaiting (?:the )?owner|needs? (?:an |the )?owner(?:'s)? (?:decision|ruling|call))\b";

pub type RowMap = BTreeMap<String, Arc<Map<String, Value>>>;

/// How a seat stands to its budget now, as duty 10 reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stance {
    /// Its record's family word, and the pool name that word maps to (`capacity.provider_families`).
    pub family: Option<String>,
    pub pool: Option<String>,
    /// The capacity mode of the pool it draws; None: no mode row reads its family. [`UNREAD`] when it did not read.
    pub mode: Option<String>,
}

/// `owner_asks.ask_pattern` as the settings catalog resolves it.
pub type AskPattern = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The rules an offer is judged by, read once a pass.
pub struct Rules {
    strong: Vec<String>,
    advisory: Vec<(String, Vec<String>)>,
    lift_s: f64,
    owner: String,
    owner_phrases: Vec<String>,
    ask: Option<Regex>,
    global: Option<PathBuf>,
    records_dir: Option<PathBuf>,
    /// Per-pass cached custody index and standing-lane cache so checking thousands of rows reads `.claims.json`,
    /// headless helper panes, git tips, and the land record at most once per pass instead of once per row.
    grants: OnceLock<Result<super::lanefill::GrantTaskIndex, String>>,
    lane_cache: Mutex<super::lanefill::StandingLaneCache>,
    tier_words: Vec<String>,
    brief_cache: Mutex<crate::brief::PassCache>,
}

impl Rules {
    pub fn of(v: &Map<String, Value>, ask_pattern: Option<&str>) -> Result<Rules, String> {
        let advisory = ADVISORY_DEFAULT.iter().filter_map(|w| {
            let (family, modes) = w.split_once('=')?;
            Some((family.trim().to_owned(), modes.split('+').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect()))
        }).collect();
        Ok(Rules {
            strong: crate::settings::STRONG_FAMILIES.iter().map(|s| (*s).to_owned()).collect(),
            advisory,
            lift_s: super::idleassigned::STANDDOWN_LIFT_S,
            owner: fleetd_infra::owner_wait::owner_name(v),
            owner_phrases: fleetd_infra::owner_wait::DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect(),
            ask: ask_pattern.and_then(|p| fleetd_infra::regex::python(p).ok()),
            global: None,
            records_dir: None,
            grants: OnceLock::new(),
            lane_cache: Mutex::new(super::lanefill::StandingLaneCache::default()),
            tier_words: crate::brief::tier_brief_words(v),
            brief_cache: Mutex::new(crate::brief::PassCache::default()),
        })
    }

    /// Build [`Rules`] from a settings map without failing on unrelated malformed settings, using `ask_pattern`
    /// (falling back to [`ASK_PATTERN_DEFAULT`]).
    pub fn of_values(v: &Map<String, Value>, ask_pattern: Option<&str>) -> Rules {
        let pat = ask_pattern.unwrap_or(ASK_PATTERN_DEFAULT);
        let ask = (!pat.is_empty()).then(|| fleetd_infra::regex::python(pat).ok()).flatten();
        Self::of_values_with_ask(v, ask)
    }

    /// Build [`Rules`] from a settings map with an already-compiled `owner_asks.ask_pattern` regex (for `lanefill_read_seat`).
    pub fn of_values_with_ask(v: &Map<String, Value>, ask: Option<Regex>) -> Rules {
        let advisory = ADVISORY_DEFAULT.iter().filter_map(|w| {
            let (family, modes) = w.split_once('=')?;
            Some((family.trim().to_owned(), modes.split('+').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect()))
        }).collect();
        let strong = crate::settings::STRONG_FAMILIES.iter().map(|s| (*s).to_owned()).collect();
        let owner_phrases = fleetd_infra::owner_wait::DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect();
        Rules {
            strong,
            advisory,
            lift_s: super::idleassigned::STANDDOWN_LIFT_S,
            owner: fleetd_infra::owner_wait::owner_name(v),
            owner_phrases,
            ask,
            global: None,
            records_dir: None,
            grants: OnceLock::new(),
            lane_cache: Mutex::new(super::lanefill::StandingLaneCache::default()),
            tier_words: crate::brief::tier_brief_words(v),
            brief_cache: Mutex::new(crate::brief::PassCache::default()),
        }
    }

    /// Build [`Rules`] from the stat-cached live settings at `root`.
    pub fn of_root(root: &std::path::Path) -> Rules {
        let v = super::values_arc(root);
        Self::of_values(&v, None).with_global(root)
    }

    /// Bind the fleet global dir whose custody book holds live lane leases and `fleetd-front/seats` holds queued relaunch records.
    pub fn with_global(mut self, root: &Path) -> Self {
        self.global = Some(root.to_path_buf());
        self.records_dir = Some(root.join("fleetd-front/seats"));
        self
    }

    pub(crate) fn global_root(&self) -> Option<&Path> {
        self.global.as_deref()
    }

    /// Bind a custom seat records dir (for callers that already resolved `planner.front_seats_dir`).
    pub fn with_records_dir(mut self, dir: PathBuf) -> Self {
        self.records_dir = Some(dir);
        self
    }

    /// Override the stand-down principal-lift bound (for callers carrying a `Timing` override).
    pub fn with_lift_s(mut self, lift_s: f64) -> Self {
        self.lift_s = lift_s;
        self
    }

    pub fn seat_held_why(&self, seat: &str, now: f64) -> Option<String> {
        let dir = self.records_dir.as_deref()?;
        seat_held_out_why(dir, seat, now, fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H)
    }

    pub fn seat_hold(&self, seat: &str, now: f64) -> Option<(SeatHold, String)> {
        let dir = self.records_dir.as_deref()?;
        seat_hold_out(dir, seat, now, fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H)
    }

    /// Live standing lane leases (and living helpers when `only_holder` is `Some`) that still hold `id` at `at`,
    /// reading `.claims.json` once and sharing the pre-indexed grants and [`super::lanefill::StandingLaneCache`]
    /// across every row evaluated by this [`Rules`] instance.
    pub fn blocking_lanes_at(&self, id: &str, only_holder: Option<&str>, at: f64) -> Result<Vec<(String, String)>, String> {
        let Some(global) = self.global.as_deref() else {
            return Ok(Vec::new());
        };
        let indexed = self.grants.get_or_init(|| {
            crate::custody::read_grants_raw(global).map(|rows| super::lanefill::GrantTaskIndex::from_grants(&rows))
        });
        match indexed {
            Ok(index) => {
                let mut cache = self.lane_cache.lock().unwrap_or_else(|e| e.into_inner());
                Ok(super::lanefill::blocking_lanes_for_row_indexed(global, index, at, id, only_holder, &mut cache))
            }
            Err(why) => Err(why.clone()),
        }
    }

    // Keep the unread sentinel for Standing::Unread. Only the public setting and a numeric
    // limit may cross the offer boundary, never the diagnostic's session path or transcript.
    fn helper_limit(&self, owner: &str) -> Option<String> {
        let cache = self.lane_cache.lock().unwrap_or_else(|e| e.into_inner());
        let why = cache.living.get(&owner.to_ascii_lowercase())?.as_ref().err()?;
        let (_, reason) = why.rsplit_once("(passed ")?;
        let (key, rest) = reason.split_once(" (")?;
        if !matches!(key, "subagent_cap.count_budget_s" | "hourly count budget") { return None; }
        let (limit, _) = rest.split_once(" s) after ")?;
        let seconds = limit.parse::<f64>().ok()?;
        (seconds.is_finite() && seconds >= 0.0).then(|| format!("{key} ({seconds} s)"))
    }

    pub fn standing_lane_why(&self, row: &Map<String, Value>, now: f64) -> Option<String> {
        self.global.as_deref()?;
        let id = row.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
        let owner = row.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
        let at = if now > 1_000_000_000.0 { now } else { crate::clock::now() };
        match self.blocking_lanes_at(id, Some(owner), at) {
            Ok(blocking) => {
                if blocking.is_empty() {
                    return None;
                }
                if blocking.iter().any(|(lane, _)| lane == super::lanefill::HELPERS_UNREAD) {
                    if let Some(limit) = self.helper_limit(owner) {
                        return Some(format!("living helpers did not read: passed {limit}"));
                    }
                }
                let lanes: Vec<String> = blocking.into_iter().map(|(lane, _)| lane).collect();
                let noun = if lanes.len() == 1 { "lane" } else { "lanes" };
                Some(format!("standing {noun} {} held by {owner}", lanes.join(", ")))
            }
            Err(why) => Some(format!("standing lanes did not read ({why})")),
        }
    }

    /// The ONE judge for whether an open row may be offered or started now, shared by `rowmove::Clear::why_not_offer`,
    /// `idleassigned`, and `lanecap`: returns `Some(why)` when the row is held, blocked, claimed/dispatched, stands on
    /// a live lane of its owner, or waits on the owner; `None` when a seat may take/start it.
    pub fn why_not_offer(&self, row: &Value, now: f64) -> Option<String> {
        let map = row.as_object()?;
        crate::actuator::offer_hold_in_at(row, self.global.as_deref(), now)
            .or_else(|| self.standing_lane_why(map, now))
            .or_else(|| self.held_why(map, now))
            .or_else(|| date_why(map, now))
    }

    pub fn standing(&self, row: &Map<String, Value>, now: f64) -> Standing {
        use crate::actuator as holds;
        if is_upkeep(row) {
            return Standing::Upkeep;
        }
        let global = self.global.as_deref();
        let id = row.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let at = if now > 1_000_000_000.0 { now } else { crate::clock::now() };
        let blocked = match (self.blocking_lanes_at(id, None, at), holds::row_block_map_at_now(row, global, at)) {
            (Err(_), _) | (_, Err(()) | Ok(Some((_, true)))) => return Standing::Unread,
            (Ok(lanes), _) if !lanes.is_empty() => return Standing::InWork,
            (Ok(_), Ok(block)) => block.is_some(),
        };
        let goal = row.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task");
        match holds::row_hold_map_in_at(row, None, global, at) {
            Err(_) => return Standing::Unread,
            Ok(Some(_)) if !blocked => return Standing::InWork,
            Ok(_) => {}
        }
        // Its criterion met or its close proposed: an agent still owes the answer.
        if !goal && (crate::record::work_status(row) != Some("open") || crate::close_proposal::proposal_stands(row, now, global)) {
            return Standing::InWork;
        }
        let read = judged(row);
        let refs = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        if needs_person(refs.clone()) || refs.into_iter().any(fleetd_infra::owner_wait::is_wait_marker)
            || fleetd_infra::owner_wait::waits_on_owner(&read, &self.owner, &self.owner_phrases) || asks_owner(&read, self.ask.as_ref()).is_some() {
            return Standing::Person;
        }
        // A goal is no work of its own: its next round is, and that is a row.
        let event = goal || blocked || is_waiting(row, now).is_some() || date_why(row, now).is_some() || waits_on_event(&read, now).is_some()
            || read.pointer("/placed/state").and_then(Value::as_str) == Some("held")
            || holds::standdown_hold(&read, now, self.lift_s).is_some() || holds::row_hold_or_drop(row, now, self.lift_s).is_some();
        if event {
            return Standing::Event;
        }
        let owner = row.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let helpers_unread = || self.blocking_lanes_at(id, owner, at).is_ok_and(|held| held.iter().any(|(lane, _)| lane == super::lanefill::HELPERS_UNREAD));
        match self.why_not_offer(&Value::Object(row.clone()), now) {
            Some(_) if owner.is_some() && helpers_unread() => Standing::Unread,
            Some(_) => Standing::InWork,
            None => Standing::Ready,
        }
    }

    /// Why fleet may start no work of its own on the open row, though nothing holds it: it says no done criterion, or waits
    /// for a date. Lane-fill asks it beside [`Rules::held_why`], the mover beside [`Rules::why_not_offer`].
    pub fn not_ready_why(&self, row: &Map<String, Value>, now: f64) -> Option<String> {
        if !has_done_criterion(row) {
            return Some("it does not say what done is".to_owned());
        }
        date_why(row, now)
    }

    /// The open rows of `rows` no seat can take at `now`.
    pub fn held_out(&self, rows: &RowMap, now: f64) -> BTreeSet<String> {
        rows.iter()
            .filter(|(_, row)| matches!(row.get("status").and_then(Value::as_str), Some("open" | "in_progress")))
            .filter(|(_, row)| self.held_why(row, now).is_some() || date_why(row, now).is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Why no seat can take the open row at `now`, None when one can.
    pub fn held_why(&self, row: &Map<String, Value>, now: f64) -> Option<String> {
        self.held_as_read(row, judged(row), now)
    }

    /// [`Rules::held_why`] and the date, but for the row's placement and stand-down: the lists of rows a seat may begin answer
    /// those two by their own settings and the rest of a seat a hold waits for (fleetd-planner `width::Holds`). No process.
    pub(crate) fn held_apart_why(&self, row: &Map<String, Value>, now: f64) -> Option<String> {
        let mut read = judged(row);
        if let Some(fields) = read.as_object_mut() {
            fields.remove("placed");
            fields.remove("standdown");
        }
        self.held_as_read(row, read, now).or_else(|| date_why(row, now))
    }

    fn held_as_read(&self, row: &Map<String, Value>, read: Value, now: f64) -> Option<String> {
        let refs = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        if let Some(why) = crate::fromoutside::held_why(row) { return Some(why); }
        if needs_person(refs.clone()) {
            return Some("it needs a person".to_owned());
        }
        if refs.clone().any(fleetd_infra::owner_wait::is_wait_marker) {
            return Some("it waits on the owner".to_owned());
        }
        if refs.into_iter().any(|r| {
            r.trim()
                .to_ascii_lowercase()
                .strip_prefix("waits-on:")
                .is_some_and(|v| !v.trim().is_empty())
        }) {
            return Some("it waits on another item".to_owned());
        }
        if let Some(hold) = crate::brief::no_cure_hold(self.global.as_deref(), row) {
            return Some(hold.why());
        }
        if is_upkeep(row) && self.global.as_deref().is_some_and(|g| crate::health::quiet(g, crate::verbs::tagged_project(row).unwrap_or(""), now)) {
            return Some("it is upkeep, and nothing else is left of its project".to_owned());
        }
        held_out_why(&read, now, self.lift_s, self.ask.as_ref(), self.global.as_deref())
            .or_else(|| is_waiting(row, now))
            .or_else(|| fleetd_infra::owner_wait::waits_on_owner(&read, &self.owner, &self.owner_phrases).then(|| "it waits on the owner".to_owned()))
    }

    /// Whether an order keeps a seat of this stance advisory now. A mode that did not read keeps the order in force.
    fn advisory(&self, stance: &Stance) -> bool {
        let mode = stance.mode.as_deref().unwrap_or("");
        self.advisory.iter().any(|(family, modes)| {
            [&stance.pool, &stance.family].iter().any(|f| f.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(family)))
                && (mode == UNREAD || modes.iter().any(|m| m.eq_ignore_ascii_case(mode)))
        })
    }

    /// Why `seat` may not take `row`, None when it may.
    pub fn refusal(&self, seat: &str, stance: Option<&Stance>, id: &str, row: &Map<String, Value>) -> Option<String> {
        let strong = stance.is_some_and(|s| [&s.pool, &s.family].iter().any(|f| {
            f.as_deref().is_some_and(|f| self.strong.iter().any(|w| w.trim().eq_ignore_ascii_case(f)))
        }));
        let refs: Vec<String> = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
            .filter(|r| !(strong && *r == crate::places::NEEDS_STRONG)).map(str::to_owned).collect();
        if let Some(why) = shape_refusal_of(seat, id, &refs, &self.strong) {
            return Some(why);
        }
        if let (Some(family), Some(global)) = (stance.and_then(|s| s.family.as_deref()), self.global.as_deref()) {
            let mut cache = self.brief_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hold) = crate::brief::takes_away_hold_cached(global, row, Some(family), &self.tier_words, &mut cache) {
                return Some(format!("{id} is not offered to {seat}: {hold}"));
            }
        }
        (stance.is_some_and(|s| self.advisory(s)) && !fleetd_bones::seat_passes::lifecycle::read_only_row(row))
            .then(|| format!("{seat} is advisory only now (codex=SIP), and {id} is not read-only work"))
    }
}

/// Why `seat` may not take a row of these `refs`, on its shape: it is the row's reader, or the row needs a strong seat.
pub(crate) fn shape_refusal_of(seat: &str, id: &str, refs: &[String], strong_families: &[String]) -> Option<String> {
    use crate::places::{NEEDS_STRONG, READER};
    if refs.iter().any(|r| r.strip_prefix(READER) == Some(seat)) {
        return Some(format!("{seat} is {id}'s reader, so not its builder"));
    }
    if !refs.iter().any(|r| r == NEEDS_STRONG) {
        return None;
    }
    let mut strong: Vec<&str> = strong_families.iter().map(|w| w.trim()).filter(|w| !w.is_empty()).collect();
    strong.sort_unstable();
    strong.dedup();
    let named = if strong.is_empty() { "none".to_owned() } else { strong.join(", ") };
    Some(format!("{id} needs a strong seat (strong families: {named}); {seat}'s family is UNKNOWN"))
}

/// The label of upkeep: work that comes back for ever, so an open row of it is no work left to do.
pub const UPKEEP: &str = "upkeep";

pub(crate) fn is_upkeep(row: &Map<String, Value>) -> bool {
    row.get("labels").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).any(|l| l.trim().eq_ignore_ascii_case(UPKEEP))
}

/// What an open row waits for ([`Rules::standing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// A seat could begin it now.
    Ready,
    /// A seat is at it, or owes its close an answer.
    InWork,
    /// A person's word or hand.
    Person,
    /// A date, an event, another row, or the end of a hold.
    Event,
    Upkeep,
    /// Its lanes or its blocker did not read.
    Unread,
}

/// Whether a row's refs keep it for a person: no seat is offered it.
pub(crate) fn needs_person<'r>(mut refs: impl Iterator<Item = &'r str>) -> bool {
    refs.any(|r| matches!(r.trim(), "needs-person" | "owner-only"))
}

/// Whether a row says what done is: a criterion, a check, or an owner-criteria goal.
pub(crate) fn has_done_criterion(rec: &Map<String, Value>) -> bool {
    use fleetd_infra::json::truthy;
    let said = |v: &Value| v.as_str().map_or_else(|| truthy(v), |t| !t.trim().is_empty());
    rec.get("criteria").and_then(Value::as_array).is_some_and(|c| c.iter().any(said))
        || ["check", "criteria_goal"].iter().any(|k| rec.get(*k).is_some_and(said))
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

pub(crate) fn date_why(row: &Map<String, Value>, now: f64) -> Option<String> {
    date_ahead(row, now).map(|day| format!("its next act or criterion waits for {day}"))
}

fn date_ahead(row: &Map<String, Value>, now: f64) -> Option<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        let month = r"(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)(?:uary|ruary|ch|il|e|y|ust|t|tember|ober|ember)?\b\.?";
        let weekday = WEEKDAYS.join("|");
        fleetd_infra::regex::python(&format!(
            r"(?i)(?:\bnot before|(?:^|[.;:(\n—])\s*after|\b(?:start|begin|run|read|land|merge|check|close|wait|hold|held|resume|retry|confirmed|seen|only)(?:s|ed)?\s+(?:it\s+)?after)\s+(?:the\s+)?(?:(?P<wd>{weekday})\b,?\s*)?(?:(?:(?P<iso>\d{{4}}-\d\d-\d\d)(?P<iso_time>[Tt]\d\d:\d\d(?::\d\d)?(?:[Zz]|[+-]\d\d:?\d\d)?)?|(?P<md>\d\d-\d\d)|(?P<m1>{month})\s*(?P<d1>\d{{1,2}})(?:st|nd|rd|th)?|(?P<d2>\d{{1,2}})(?:st|nd|rd|th)?\s+(?P<m2>{month}))(?P<tail>[\w-]|:\d)?)?"
        ))
        .expect("static date regex")
    });
    let stamp = |v: Option<&Value>| v.and_then(fleetd_bones::seat_passes::parse_ts_epoch);
    let written = stamp(row.get("clock_move").and_then(|m| m.get("at")))
        .into_iter()
        .chain(stamp(row.get("created")).or_else(|| stamp(row.get("ts"))))
        .reduce(f64::max)
        .unwrap_or(now);
    let written_day = (written / 86_400.0).floor() as i64;
    let today = (now / 86_400.0).floor() as i64;
    let mut texts: Vec<&str> = ["next", "check", "criteria_goal"].iter().filter_map(|k| row.get(*k).and_then(Value::as_str)).collect();
    texts.extend(row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str));
    texts.iter().flat_map(|t| re.captures_iter(t).map(move |c| (t, c))).find_map(|(t, c)| {
        if let (Some(iso), Some(iso_time), None) = (c.name("iso"), c.name("iso_time"), c.name("tail")) {
            let ts = crate::clock::parse_stamp(&format!("{}{}", iso.as_str(), iso_time.as_str()))?;
            if ts > now {
                let day = (ts / 86_400.0).floor() as i64;
                if day > today {
                    let (y, m, d) = fleetd_infra::time::civil_from_days(day);
                    return Some(format!("{y:04}-{m:02}-{d:02}"));
                }
                return Some(crate::clock::iso(ts));
            }
            return None;
        }
        let day = day_of(&c, &t[c.get(0)?.end()..], written_day)?;
        (day > today).then(|| {
            let (y, m, d) = fleetd_infra::time::civil_from_days(day);
            format!("{y:04}-{m:02}-{d:02}")
        })
    })
}

/// Quantity/duration units after `NN-NN` that mark a numeric range, not a month-day.
const RANGE_UNITS: &str = "second seconds sec secs minute minutes min mins hour hours hr hrs day days week weeks row rows run runs retry retries turn turns";

/// The day (since 1970-01-01) one match of [`date_ahead`]'s pattern names, None when it names none.
fn day_of(c: &fleetd_infra::regex::Captures<'_>, after: &str, written_day: i64) -> Option<i64> {
    use fleetd_infra::time::{civil_from_days, days_from_civil};
    let text = |k: &str| c.name(k).map(|m| m.as_str());
    let number = |s: &str| s.parse::<i64>().ok();
    let valid = |y, m, d| Some(days_from_civil(y, m, d)).filter(|day| civil_from_days(*day) == (y, m, d));
    // A time, a range or a longer number: no date.
    if text("tail").is_some() {
        return None;
    }
    let (month, day) = if let Some(iso) = text("iso") {
        let mut parts = iso.split('-').filter_map(number);
        return valid(parts.next()?, parts.next()?, parts.next()?);
    } else if let Some(md) = text("md") {
        let rest = after.trim_start();
        let word_end = rest.find(|ch: char| !ch.is_ascii_alphabetic()).unwrap_or(rest.len());
        if RANGE_UNITS.split(' ').any(|u| rest[..word_end].eq_ignore_ascii_case(u)) {
            return None;
        }
        let (m, d) = md.split_once('-')?;
        (number(m)?, number(d)?)
    } else if let Some(name) = text("m1").or_else(|| text("m2")) {
        let prefix = name.get(..3)?.to_ascii_lowercase();
        let month = MONTHS.iter().position(|m| *m == prefix)? as i64 + 1;
        (month, number(text("d1").or_else(|| text("d2"))?)?)
    } else {
        let want = WEEKDAYS.iter().position(|w| text("wd").is_some_and(|wd| wd.eq_ignore_ascii_case(w)))? as i64;
        // 1970-01-01 was a Thursday, 3 days after a Monday.
        return Some(written_day + 1 + (want - (written_day + 4)).rem_euclid(7));
    };
    let year = civil_from_days(written_day).0;
    (year - 1..=year + 1).filter_map(|y| valid(y, month, day)).min_by_key(|d| (d - written_day).abs())
}

pub(crate) fn days_named(text: &str, written: f64) -> Vec<i64> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        let month = r"(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)(?:uary|ruary|ch|il|e|y|ust|t|tember|ober|ember)?\b\.?";
        fleetd_infra::regex::python(&format!(
            r"(?i)(?:(?P<iso>\d{{4}}-\d{{2}}-\d{{2}})|(?P<md>\d{{2}}-\d{{2}})|(?P<m1>{month})\s*(?P<d1>\d{{1,2}})(?:st|nd|rd|th)?|(?P<d2>\d{{1,2}})(?:st|nd|rd|th)?\s+(?P<m2>{month}))(?P<tail>[\w-]|:\d)?"
        ))
        .expect("static date regex")
    });
    let written_day = (written / 86_400.0).floor() as i64;
    re.captures_iter(text)
        .filter_map(|c| day_of(&c, &text[c.get(0)?.end()..], written_day))
        .collect()
}

/// The fields [`held_out_why`] and the owner's wait read, beside the comments.
pub(super) const READ: [&str; 31] = [
    "id", "legacy_id", "owner", "lead", "project", "about", "ev", "by", "at", "ts",
    "custody_updated", "custody", "handoff_at", "takeover", "comment_archives",
    "standdown", "clock_move", "due", "recheck_s", "touched", "placed", "operation_blockers", "next", "note", "observed", "labels", "waits", "waits_for",
    "close_proposal", "after", "after_freed",
];

fn judged(row: &Map<String, Value>) -> Value {
    let mut out: Map<String, Value> = READ.iter().filter_map(|k| Some(((*k).to_owned(), row.get(*k)?.clone()))).collect();
    if let Some(refs) = row.get("refs") {
        out.insert("refs".to_owned(), refs.clone());
    }
    let marked = |c: &Value| c.get("text").and_then(Value::as_str).is_some_and(|t| {
        let up = t.to_ascii_uppercase();
        up.contains("BLOCKED") || up.contains("HOLD") || up.contains("DROP") || fleetd_bones::row_block::is_handoff_comment(t)
    });
    let proposed = row.get("close_proposal").is_some_and(|p| !p.is_null());
    if let Some(comments) = row.get("comments").filter(|c| c.as_array().is_some_and(|a| a.iter().any(marked) || proposed)) {
        out.insert("comments".to_owned(), comments.clone());
    }
    Value::Object(out)
}

/// The event `row` waits on, by its owner's own moved clock: a date still ahead, or an outside wait its words name. Such a row is
/// no work to start, whatever its status says.
pub fn waits_on_event(row: &Value, now: f64) -> Option<String> {
    static WAIT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let because = row.pointer("/clock_move/because").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let cut = |s: &str| -> String { s.chars().take(120).collect() };
    if fleetd_bones::lane_passes::waits_on_own_clock(row, now) {
        return Some(format!("its owner moved its clock: {}", cut(because)));
    }
    let rx = WAIT_RE.get_or_init(|| fleetd_infra::regex::python(crate::update::WAIT_PATTERN).expect("static wait regex"));
    rx.find(because).map(|m| format!("its moved clock names an external wait: {}", cut(m.as_str().trim())))
}

pub fn waits_until_ahead(row: &Map<String, Value>, now: f64) -> Option<String> {
    let waits = row.get("waits_for").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let at = wait_date_ahead(row, now)?;
    let cut: String = waits.chars().take(120).collect();
    Some(format!("waits for {cut} until {}", fleetd_infra::time::epoch_ts_f64(at)))
}

/// The date a row's `waits_for` text holds until, still ahead at `now`: its due, or the stale its recheck runs to where it states no due.
fn wait_date_ahead(row: &Map<String, Value>, now: f64) -> Option<f64> {
    let _ = row.get("waits_for").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let due = row.get("due").and_then(Value::as_f64).filter(|d| d.is_finite());
    let recheck = row
        .get("recheck_s")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
        .zip(row.get("touched").and_then(Value::as_f64).filter(|t| t.is_finite()))
        .map(|(r, t)| t + r);
    due.filter(|d| *d > now).or_else(|| recheck.filter(|d| *d > now))
}

pub fn is_waiting(row: &Map<String, Value>, now: f64) -> Option<String> {
    if let Some(wait) = fleetd_bones::row_block::after_wait_at(row, now) {
        return Some(wait);
    }
    waits_until_ahead(row, now)
}

pub fn wait_end(row: &Map<String, Value>, now: f64) -> Option<f64> {
    if crate::resident::after::waiting(row) {
        let end = crate::resident::after::items_of(row).into_iter().filter_map(crate::resident::after::at_instant).max_by(|a, b| a.total_cmp(b));
        // A wait whose date has passed is no wait: its end is only the backstop still ahead, which sorts as today.
        return end.filter(|at| *at > now);
    }
    wait_date_ahead(row, now)
}

pub fn wait_over(row: &Map<String, Value>, now: f64) -> bool {
    let items = crate::resident::after::items_of(row);
    !items.is_empty() && items.iter().all(|item| crate::resident::after::at_instant(item).is_some_and(|at| at <= now))
}

/// Which hold keeps a seat out of new helper offers at `now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatHold {
    Test,
    /// An expert seat: never offered, never counted under budget.
    Expert,
    Drain,
    Restart,
}

/// The kind-aware [`seat_held_out_why`]: the hold keeping `seat` out of new helper offers at `now`,
/// as its [`SeatHold`] and reason.
pub fn seat_hold_out(records_dir: &Path, seat: &str, now: f64, bound_h: f64) -> Option<(SeatHold, String)> {
    if let Ok(Some(rec)) = fleetd_seats::record::record_read_in_dir(records_dir, seat) {
        if fleetd_seats::record::is_test_seat(&rec) {
            return Some((SeatHold::Test, "TEST seat takes no offers".to_owned()));
        }
        if rec.get("expert").is_some_and(|v| !v.is_null()) {
            return Some((SeatHold::Expert, "expert seat takes no offers".to_owned()));
        }
    }
    match fleetd_seats::relaunchqueue::fresh_start_drain(records_dir, seat, now, bound_h) {
        Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, .. }) => Some((SeatHold::Drain, why)),
        Some(fleetd_seats::relaunchqueue::FreshStartDrain::Expired { .. }) => None,
        None if fleetd_seats::helperdoor::pauses(records_dir, seat) => {
            Some((SeatHold::Restart, "its restart is queued to its turn end".to_owned()))
        }
        None => None,
    }
}

pub fn seat_held_out_why(records_dir: &Path, seat: &str, now: f64, bound_h: f64) -> Option<String> {
    seat_hold_out(records_dir, seat, now, bound_h).map(|(_, why)| why)
}

pub fn held_out_why(row: &Value, now: f64, lift_s: f64, owner_ask_re: Option<&Regex>, global: Option<&Path>) -> Option<String> {
    let cut = |s: &str, max: usize| -> String { s.chars().take(max).collect() };
    let text = |p: &str| row.pointer(p).and_then(Value::as_str);
    if text("/placed/state") == Some("held") {
        let why = text("/placed/why").filter(|s| !s.is_empty()).unwrap_or("no reason recorded");
        return Some(format!("the door holds it: {}", cut(why, 120)));
    }
    if let Some((why, _)) = crate::actuator::standdown_hold(row, now, lift_s) {
        return Some(cut(&why, 120));
    }
    if let Some(hold) = row.as_object().and_then(|m| crate::actuator::row_hold_or_drop(m, now, lift_s)) {
        return Some(format!("marked {} by {}: {}", hold.kind, hold.by, cut(&hold.why, 120)));
    }
    if let Some((why, false)) = crate::actuator::row_blocker_in(row, global, Some(now)) {
        return Some(cut(&why, 120));
    }
    if row.as_object().is_some_and(|m| crate::close_proposal::proposal_stands(m, now, global)) {
        return Some("its close is already proposed and nobody has answered it".to_owned());
    }
    if let Some(why) = waits_on_event(row, now) {
        return Some(why);
    }
    asks_owner(row, owner_ask_re)
}

/// The words of its own in which the row asks the owner.
fn asks_owner(row: &Value, rx: Option<&Regex>) -> Option<String> {
    let rx = rx?;
    ["/note", "/next", "/observed/evidence"].into_iter().filter_map(|p| row.pointer(p).and_then(Value::as_str)).find(|t| rx.is_match(t)).map(|t| {
        let line = t.lines().find(|l| rx.is_match(l)).unwrap_or(t).trim();
        format!("its own words ask the owner: {}", line.chars().take(140).collect::<String>())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(v: Value) -> Rules {
        Rules::of(v.as_object().unwrap(), Some("(?i)owner decides")).unwrap()
    }

    #[test]
    fn a_row_that_waits_for_another_is_held_until_it_is_freed() {
        let r = rules(json!({}));
        let held = |row: Value| r.held_why(row.as_object().unwrap(), 100.0);
        let waiting = json!({"id": "task/2", "after": ["task/1"], "comments": [{"by": "seat-a", "text": "UNBLOCKED: task/1 is done", "at": 1}]});
        assert_eq!(held(waiting).as_deref(), Some("blocked: waits for task/1"));
        assert_eq!(held(json!({"id": "task/2", "after": ["task/1"], "after_freed": 50.0})), None);
    }

    fn map(rows: Vec<(&str, Value)>) -> RowMap {
        rows.into_iter().map(|(id, row)| (id.to_owned(), Arc::new(row.as_object().unwrap().clone()))).collect()
    }

    fn of(pool: &str, mode: &str) -> Stance {
        Stance { family: Some(pool.into()), pool: Some(pool.into()), mode: Some(mode.into()) }
    }

    #[test]
    fn a_dated_a_persons_a_blocked_and_an_owners_row_are_held_out_and_a_free_one_is_not() {
        let rows = map(vec![
            ("dated", json!({"status": "open", "due": 900.0, "clock_move": {"because": "the customer answers then"}})),
            ("past", json!({"status": "open", "due": 90.0, "clock_move": {"because": "the build ends then"}})),
            ("person", json!({"status": "open", "refs": ["needs-person"]})),
            ("blocked", json!({"status": "open", "comments": [{"text": "BLOCKED: no key"}]})),
            ("owner", json!({"status": "open", "next": "the owner decides the name"})),
            ("stood", json!({"status": "open", "standdown": {"reason": "a refusal", "until": 900.0}})),
            ("free", json!({"status": "open", "refs": [], "due": 900.0, "comments": [{"text": "started"}]})),
        ]);
        let held: Vec<String> = rules(json!({})).held_out(&rows, 100.0).into_iter().collect();
        assert_eq!(held, ["blocked", "dated", "owner", "person", "stood"]);
    }

    #[test]
    fn a_row_with_no_criterion_or_a_date_ahead_is_not_started() {
        let r = rules(json!({}));
        let (now, filed) = (1_798_113_600.0, 1_798_113_600.0);
        let why = |next: &str| r.why_not_offer(&json!({"status": "open", "created": filed, "criteria": ["it works"], "next": next}), now);
        let bare = json!({"status": "open", "criteria": [" "]});
        assert!(r.not_ready_why(bare.as_object().unwrap(), now).unwrap().contains("what done is"));
        assert_eq!(r.why_not_offer(&bare, now), None, "no criterion keeps no row from an offer");
        for (next, day) in [
            ("NOT before 12-28: merge", "2026-12-28"),
            ("not before 2026-12-28: merge", "2026-12-28"),
            ("After 12-26 1 PM, read it", "2026-12-26"),
            ("hold after Dec 31st", "2026-12-31"),
            ("read it only after 2 January", "2027-01-02"),
            ("merged. After Monday, look", "2026-12-28"),
            ("not before Friday, 12-25", "2026-12-25"),
            ("n9 shows a seat lease horizon later than 2027-01-31 with a transfer confirmed after 2027-01-04.", "2027-01-04"),
            ("NOT before 12-28: our fork line of cli-proxy-api merged", "2026-12-28"),
            ("not before 2027-01-04T12:00Z", "2027-01-04"),
            ("confirmed after 2027-01-04T00:00:00Z", "2027-01-04"),
        ] {
            assert_eq!(why(next), Some(format!("its next act or criterion waits for {day}")), "{next}");
        }
        for next in [
            "after 12-20 nothing changed",
            "not before 2026-12-24",
            "waits for the owner's word on 12-30",
            "Live with x2 (up to 2x usage until 2027-01-03 4 PM PT).",
            "usage is doubled after 2027-01-03",
            "from 12-30 the meter reads twice",
            "not before 10-200 rows",
            "After 12-30 minutes, retry",
            "check after 01-02 retries",
            "not before 12-30 rows",
            "after task/24000 lands",
            "due 12-30",
        ] {
            assert_eq!(why(next), None, "{next}");
        }
        assert!(r.why_not_offer(&json!({"status": "open", "criteria": ["seen live, not before 12-28"]}), now).is_some());
    }

    #[test]
    fn a_seat_is_refused_what_its_family_or_an_order_keeps_from_it() {
        let r = rules(json!({}));
        let row = |refs: Value| json!({"refs": refs}).as_object().unwrap().clone();
        let (plain, strong) = (row(json!([])), row(json!(["needs:strong"])));
        assert_eq!(r.refusal("s", Some(&of("codex", "MIDDLE")), "task/1", &plain), None);
        assert!(r.refusal("s", Some(&of("codex", "SIP")), "task/1", &plain).unwrap().contains("advisory"));
        assert!(r.refusal("s", Some(&of("codex", UNREAD)), "task/1", &plain).is_some(), "an unread mode keeps the order in force");
        assert_eq!(r.refusal("s", Some(&of("codex", "SIP")), "task/1", &row(json!(["needs:read-only"]))), None);
        assert_eq!(r.refusal("s", Some(&of("qwen", "SIP")), "task/1", &plain), None, "the order names codex alone");
        assert_eq!(r.refusal("s", Some(&of("claude", "BURN")), "task/1", &strong), None);
        assert!(r.refusal("s", Some(&of("qwen", "BURN")), "task/1", &strong).is_some());
        assert!(r.refusal("s", None, "task/1", &strong).is_some(), "an unread family is no strong one");
        assert!(r.refusal("s", None, "task/1", &row(json!(["reader:s"]))).is_some());
    }

    #[test]
    fn a_tier_2_or_3_seat_is_refused_a_row_whose_act_takes_away_until_a_lead_says_may() {
        let dir = std::env::temp_dir().join(format!("g5-offer-takes-away-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = Rules::of_values(&Map::new(), None).with_global(&dir);
        let row = |comments: Value| {
            let mut m = json!({"id": "task/25482", "title": "Superseded branches and work folders go", "next": "count them again", "refs": [], "criteria": ["gone"]});
            m["comments"] = comments;
            m.as_object().unwrap().clone()
        };
        let why = r.refusal("worker-q", Some(&of("qwen4", "BURN")), "task/25482", &row(json!([]))).unwrap();
        assert!(why.contains("task/25482") && why.contains("takes away folders, branches, files or data"), "{why}");
        assert_eq!(r.refusal("lead-c", Some(&of("claude", "BURN")), "task/25482", &row(json!([]))), None, "a tier 1 seat may take it");
        assert_eq!(r.refusal("worker-q", None, "task/25482", &row(json!([]))), None, "a stance that did not read refuses nothing here");
        let may = json!([{"by": "owner", "at": 1.0, "text": "may-delete: yes"}]);
        assert_eq!(r.refusal("worker-q", Some(&of("qwen4", "BURN")), "task/25482", &row(may)), None, "the owner's word lets it through");
        let plain = json!({"id": "task/9", "title": "Fix the gate", "next": "fab test -p fleetd-tasks", "refs": [], "criteria": ["done"]}).as_object().unwrap().clone();
        assert_eq!(r.refusal("worker-q", Some(&of("qwen4", "BURN")), "task/9", &plain), None, "an ordinary row is refused nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn why_not_offer_holds_row_with_standing_live_lane_of_owner() {
        let dir = std::env::temp_dir().join(format!("g5-offer-standing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let exp = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() + 3600.0;
        std::fs::write(dir.join("chat/.claims.json"), json!({
            "_fence": 1,
            "worktree:fleet:neon-14583-fix-1224": {
                "holder": "fleet-demonc", "session": null, "lease": "aa11", "fence": 1,
                "exp_wall": exp, "exp_mono": 999999999.0, "ts": "2026-12-24T12:12:00Z"
            }
        }).to_string()).unwrap();
        let r = Rules::of_root(&dir);
        let held = json!({"id": "task/24583", "owner": "fleet-demonc", "status": "open", "refs": [], "criteria": ["done"]});
        let free = json!({"id": "task/24584", "owner": "fleet-demonc", "status": "open", "refs": [], "criteria": ["done"]});
        assert!(r.why_not_offer(&held, 100.0).is_some_and(|w| w.contains("neon-14583-fix-1224")));
        assert_eq!(r.why_not_offer(&free, 100.0), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: offer::Rules::standing_lane_why re-reads .claims.json and rebuilds StandingLaneCache on every row (12.4 GB spike in plan-lead-tick)
    #[test]
    fn why_not_offer_reuses_grants_and_lane_cache_across_rows() {
        let dir = std::env::temp_dir().join(format!("g5-offer-reuse-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::create_dir_all(dir.join("fleetd-front/panes")).unwrap();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let exp = now + 3600.0;
        let mut claims = Map::new();
        claims.insert("_fence".into(), json!(1));
        for n in 0..160 {
            claims.insert(format!("worktree:fleet:other-{n:03}-{}", "x".repeat(400)), json!({
                "holder": "seat-other", "session": null, "lease": format!("l{n:03}"), "fence": 1,
                "exp_wall": exp, "exp_mono": 999999999.0, "ts": "2026-12-24T12:12:00Z"
            }));
        }
        claims.insert("worktree:fleet:neon-14583-fix-1224".into(), json!({
            "holder": "fleet-demonc", "repo": dir.join("no-repo").to_string_lossy(), "session": null, "lease": "aa11", "fence": 1,
            "exp_wall": exp, "exp_mono": 999999999.0, "ts": "2026-12-24T12:12:00Z"
        }));
        std::fs::write(dir.join("chat/.claims.json"), Value::Object(claims).to_string()).unwrap();
        for p in 0..40 {
            std::fs::write(dir.join(format!("fleetd-front/panes/p{p:02}.json")), json!({
                "handle": format!("p{p:02}"), "title": format!("helper-other-{}", "y".repeat(1500)), "pid": 0, "start": 0
            }).to_string()).unwrap();
        }
        let r = Rules::of_root(&dir);
        let held = json!({"id": "task/24583", "owner": "fleet-demonc", "status": "open", "refs": [], "criteria": ["done"]});
        let free = json!({"id": "task/24584", "owner": "fleet-demonc", "status": "open", "refs": [], "criteria": ["done"]});
        // First call populates the per-pass cache.
        assert!(r.why_not_offer(&held, now).is_some_and(|w| w.contains("neon-14583-fix-1224")));
        assert_eq!(r.why_not_offer(&free, now), None);

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..50 {
            assert!(r.why_not_offer(&held, now).is_some());
            assert_eq!(r.why_not_offer(&free, now), None);
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(delta < 64 * 1024, "100 repeat why_not_offer calls on one Rules must reuse cached grants and StandingLaneCache (< 64 KiB, got {delta} B)");
    }

    // danger: stuck: Rules::standing_lane_why re-read .claims.json and rebuilt StandingLaneCache (calling
    // seat_living_helper_rows + reading transcripts) on EVERY row in plan-lead-tick, causing 115s / 12.4 GB reads.
    #[cfg(target_os = "linux")]
    #[test]
    fn standing_lane_why_reads_claims_and_living_helpers_once_per_pass() {
        let dir = std::env::temp_dir().join(format!("g5-offer-scale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let now = 1_798_100_000.0f64;
        // Build a ~48 KiB .claims.json matching live hub scale (~120 live worktree grants).
        let mut grants = Map::new();
        grants.insert("_fence".into(), json!(1));
        for i in 0..120usize {
            grants.insert(
                format!("worktree:fleet:other-seat-task-{}-1224", 90_000 + i),
                json!({
                    "holder": format!("other-seat-{}", i % 10),
                    "session": null,
                    "lease": format!("aa{i:04}"),
                    "fence": 1,
                    "exp_wall": now + 3600.0,
                    "exp_mono": 999_999_999.0,
                    "ts": "2026-12-24T20:00:00Z",
                    "repo": "/tmp/nonexistent-repo/.git",
                    "note": "x".repeat(180),
                }),
            );
        }
        std::fs::write(dir.join("chat/.claims.json"), Value::Object(grants).to_string()).unwrap();
        // 5 seats with fresh slots memos pointing to Claude subagent transcripts so living_in_app_helper_rows reads disk.
        let mut rows = Vec::new();
        for s in 0..5usize {
            let seat = format!("seat-{s}");
            let sess = dir.join(format!("sessions/{seat}"));
            let sub = sess.join("subagents");
            std::fs::create_dir_all(&sub).unwrap();
            let transcript = sess.join("parent.jsonl");
            std::fs::write(&transcript, "{}\n").unwrap();
            for c in 0..2usize {
                let meta = sub.join(format!("agent-{c}.meta.json"));
                let log = sub.join(format!("agent-{c}.jsonl"));
                std::fs::write(&meta, json!({"finished": true}).to_string()).unwrap();
                let line = format!("{}\n", json!({"type": "user", "content": "y".repeat(8192)}));
                std::fs::write(&log, line).unwrap();
            }
            std::fs::write(
                dir.join(format!(".state/stopguard-slots-{seat}.json")),
                json!({
                    "v": 1,
                    "seat": seat,
                    "at": now - 5.0,
                    "free": 2,
                    "running": 0,
                    "effective": 2,
                    "subagents": {"transcript_path": transcript.to_string_lossy()}
                }).to_string(),
            ).unwrap();
            for k in 0..40usize {
                rows.push(json!({
                    "id": format!("task/{}", 1000 + s * 40 + k),
                    "owner": seat,
                    "status": "open",
                    "refs": [],
                    "criteria": ["done"],
                }));
            }
        }
        // Warm process-wide shipped defaults (`shipped_fleet.json` ~1.9 MiB OnceLock) with a separate Rules instance,
        // then measure a brand-new `Rules::of_root(&dir)` pass over all 200 rows x 5 seats.
        let _ = Rules::of_root(&dir).why_not_offer(&rows[0], now);
        let r = Rules::of_root(&dir);
        let t0 = std::time::Instant::now();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar");
        for row in &rows {
            assert_eq!(r.why_not_offer(row, now), None);
        }
        let rchar = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar").saturating_sub(r0);
        let wall_ms = t0.elapsed().as_millis();
        eprintln!("[METRIC offer_standing_lane_200rows_5seats] rchar={rchar} wall_ms={wall_ms}");
        assert!(
            rchar < 512 * 1024,
            "200x Rules::why_not_offer over 5 seats and ~48 KiB .claims.json must read < 512 KiB (once per pass), read {rchar} B in {wall_ms} ms"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: StandingLaneCache::living passes claude_census=None so Rules::why_not_offer in plan-lead-tick
    /// cold-reads every ended Claude subagent transcript without finished:true (~705 MiB/pass on live hub).
    #[cfg(target_os = "linux")]
    #[test]
    fn standing_lane_why_reuses_warm_claude_census_for_ended_subagents() {
        use fleetd_seats::atrest::HelperVerdict;
        use fleetd_seats::helperdoor::SubagentCensus;

        let nanos = fleetd_infra::time::unix_now_ns().unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("g5-offer-bound-census-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::create_dir_all(dir.join("fleetd-front/panes")).unwrap();
        let now = 1_798_100_000.0f64;
        std::fs::write(dir.join("chat/.claims.json"), json!({"_fence": 1}).to_string()).unwrap();

        let sess = dir.join("sessions/seat-0");
        let transcript = sess.join("parent.jsonl");
        let sub = sess.join("parent/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let parent_line = json!({"type": "assistant", "timestamp": "2026-12-26T12:00:00Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "p".repeat(16 * 1024)}]}}).to_string();
        std::fs::write(&transcript, format!("{parent_line}\n").repeat(64)).unwrap();
        let mut verdicts = Vec::new();
        let pad = "z".repeat(130 * 1024);
        for c in 0..20usize {
            let id = format!("ended{c:02}");
            let meta = sub.join(format!("agent-{id}.meta.json"));
            let log = sub.join(format!("agent-{id}.jsonl"));
            // Real Claude Code metas omit `"finished": true`.
            std::fs::write(&meta, json!({"agentType": "general-purpose", "description": "done helper"}).to_string()).unwrap();
            let line1 = json!({"type": "user", "message": {"role": "user", "content": pad}}).to_string();
            let line2 = json!({"type": "assistant", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}).to_string();
            std::fs::write(&log, format!("{line1}\n{line2}\n")).unwrap();
            verdicts.push((id, log, HelperVerdict::Ended));
        }
        std::fs::write(
            dir.join(".state/stopguard-slots-seat-0.json"),
            json!({
                "v": 1,
                "seat": "seat-0",
                "at": now - 5.0,
                "free": 2,
                "running": 0,
                "effective": 2,
                "subagents": {"transcript_path": transcript.to_string_lossy()}
            }).to_string(),
        ).unwrap();
        let row = json!({
            "id": "task/55555",
            "owner": "seat-0",
            "status": "open",
            "refs": [],
            "criteria": ["done"],
        });

        let verdicts_arc = Arc::new(verdicts);
        let census_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let census_calls_c = Arc::clone(&census_calls);
        let census: SubagentCensus = Arc::new(move |_dir: &Path| {
            census_calls_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok((*verdicts_arc).clone())
        });

        // Warm process-wide shipped defaults before measuring.
        let _ = Rules::of_root(&dir);

        // Inside plan-lead-tick's with_pass_scope, carried_map calls seat_living_helper_rows with the shared census,
        // and Clear::why_not_offer / Finished::of calls Rules::why_not_offer -> StandingLaneCache::living.
        let rchar = crate::resident::lanefill::with_pass_scope(|| {
            let carried = crate::resident::lanefill::seat_living_helper_rows(
                &dir,
                &dir.join("fleetd-front"),
                "seat-0",
                now,
                Some(&census),
            ).expect("carried read");
            assert!(carried.is_empty());
            let r = Rules::of_root(&dir);
            let r0 = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar");
            assert_eq!(r.why_not_offer(&row, now), None);
            fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar").saturating_sub(r0)
        });
        assert!(
            rchar < 256 * 1024,
            "Rules::why_not_offer inside pass scope must not cold-read 20x130KiB ended subagents when census is available, read {rchar} B"
        );

        // Outside pass scope, binding the resident Claude census lets standalone Rules::of_root reuse it too.
        let calls_before = census_calls.load(std::sync::atomic::Ordering::Relaxed);
        crate::lane_census::bind_claude_census(&dir, Arc::clone(&census));
        let r_bound = Rules::of_root(&dir);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar");
        assert_eq!(r_bound.why_not_offer(&row, now), None);
        let bound_rchar = fleetd_infra::proc::thread_read_bytes().expect("linux thread rchar").saturating_sub(r0);
        assert!(
            census_calls.load(std::sync::atomic::Ordering::Relaxed) > calls_before,
            "standalone Rules::why_not_offer must consult bound resident Claude census"
        );
        assert!(
            bound_rchar < 256 * 1024,
            "standalone Rules::why_not_offer with bound census must read < 256 KiB, read {bound_rchar} B"
        );

        let timed_out: SubagentCensus = Arc::new(|_| Err("passed subagent_cap.count_budget_s (0.125 s) after 126 ms, private detail".into()));
        crate::lane_census::bind_claude_census(&dir, timed_out);
        let timed = Rules::of_root(&dir);
        assert_eq!(timed.why_not_offer(&row, now).as_deref(), Some("living helpers did not read: passed subagent_cap.count_budget_s (0.125 s)"));
        assert!(matches!(timed.standing(row.as_object().unwrap(), now), Standing::Unread));

        // Control: when the bound census reports a living helper working task/55555, why_not_offer still holds it out.
        let active_id = "active01".to_owned();
        let active_meta = sub.join(format!("agent-{active_id}.meta.json"));
        let active_log = sub.join(format!("agent-{active_id}.jsonl"));
        std::fs::write(&active_meta, json!({"agentType": "general-purpose", "description": "Work task/55555"}).to_string()).unwrap();
        std::fs::write(&active_log, format!("{}\n", json!({"type": "user", "message": {"role": "user", "content": "Work task/55555"}}))).unwrap();
        let active_census: SubagentCensus = Arc::new(move |_dir: &Path| {
            Ok(vec![(active_id.clone(), active_log.clone(), HelperVerdict::Runs(fleetd_seats::helperdoor::Runs::Working))])
        });
        crate::lane_census::bind_claude_census(&dir, active_census);
        let r_active = Rules::of_root(&dir);
        assert!(
            r_active.why_not_offer(&row, now).is_some(),
            "control: bound census reporting a working helper on task/55555 must still hold the row out"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hold_or_drop_posted_on_row_holds_it_out_of_start() {
        let r = rules(json!({}));
        let held_comment = json!({
            "id": "task/24784", "status": "open", "criteria": ["done"],
            "comments": [{"by": "lead-a", "text": "HOLD: every program would need one more file"}]
        });
        let dropped_comment = json!({
            "id": "task/24785", "status": "open", "criteria": ["done"],
            "comments": [{"by": "seat-a", "text": "DROP: below 20/78 bar"}]
        });
        let unheld = json!({
            "id": "task/24786", "status": "open", "criteria": ["done"],
            "comments": [
                {"by": "lead-a", "text": "HOLD: wait for measurement"},
                {"by": "lead-a", "text": "UNHOLD: measurement passed"}
            ]
        });
        let prose_only = json!({
            "id": "task/24787", "status": "open", "criteria": ["done"],
            "comments": [{"by": "seat-a", "text": "Hold the mutex before reading; dropped 3 stale entries."}]
        });
        assert!(r.held_why(held_comment.as_object().unwrap(), 100.0).is_some_and(|w| w.to_ascii_lowercase().contains("hold")));
        assert!(r.held_why(dropped_comment.as_object().unwrap(), 100.0).is_some_and(|w| w.to_ascii_lowercase().contains("drop")));
        assert_eq!(r.held_why(unheld.as_object().unwrap(), 100.0), None);
        assert_eq!(r.held_why(prose_only.as_object().unwrap(), 100.0), None);
    }

    #[test]
    fn test_seat_is_held_out_from_offers() {
        let dir = std::env::temp_dir().join(format!("offer-test-seat-14838-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sdir = dir.join("fleetd-front/seats");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(sdir.join("standin-a.json"), json!({"seat": "standin-a", "test": {"for": "verify", "until": 2000.0}}).to_string()).unwrap();
        std::fs::write(sdir.join("standin-b.json"), json!({"seat": "standin-b", "title": "standin (TEST seat)"}).to_string()).unwrap();
        std::fs::write(sdir.join("real-seat.json"), json!({"seat": "real-seat", "title": "worker"}).to_string()).unwrap();
        assert!(seat_held_out_why(&sdir, "standin-a", 100.0, 2.0).is_some(), "test-marked seat must get no offers");
        assert!(seat_held_out_why(&sdir, "standin-b", 100.0, 2.0).is_some(), "TEST-titled seat must get no offers");
        assert_eq!(seat_held_out_why(&sdir, "real-seat", 100.0, 2.0), None, "control: real seat is not held out");
        let rules = Rules::of_root(&dir);
        assert!(rules.seat_held_why("standin-a", 100.0).is_some(), "Rules::of_root must hold out TEST seat");
        assert!(rules.seat_held_why("standin-b", 100.0).is_some(), "Rules::of_root must hold out TEST-titled seat");
        assert_eq!(rules.seat_held_why("real-seat", 100.0), None, "Rules::of_root control: real seat is not held out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: an expert seat opened by `fleet expert open` (carrying `"expert"` without `"role"`) or a bounded close proposal under simulated `now` would otherwise wake a large agent with a wrong offer.
    #[test]
    fn expert_open_seat_without_role_and_simulated_now_bounded_proposal() {
        let dir = std::env::temp_dir().join(format!("offer-expert-14995-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sdir = dir.join("fleetd-front/seats");
        std::fs::create_dir_all(&sdir).unwrap();
        // Exact shape written by expertwake.rs:381-389 (no "role" field).
        std::fs::write(
            sdir.join("expert-land.json"),
            json!({"seat": "expert-land", "harness": "claude-native", "expert": {"topic": "land", "sid": "s1", "until": 2000.0}}).to_string(),
        ).unwrap();
        std::fs::write(
            sdir.join("worker-a.json"),
            json!({"seat": "worker-a", "harness": "claude-native"}).to_string(),
        ).unwrap();
        assert!(
            seat_held_out_why(&sdir, "expert-land", 100.0, 2.0).is_some(),
            "seat opened by fleet expert open (with `expert` marker and no `role`) must get no offers"
        );
        assert_eq!(
            seat_held_out_why(&sdir, "worker-a", 100.0, 2.0),
            None,
            "control: ordinary worker seat still takes offers"
        );
        // Bounded close_proposal checked against the caller's simulated `now` clock (200.0 < 500.0 < 600.0).
        let bounded = json!({
            "id": "task/99999",
            "status": "open",
            "close_proposal": {"project": "alpha", "by": "seat-a", "at": 100.0, "hold_until": 500.0},
        });
        assert!(
            held_out_why(&bounded, 200.0, 1800.0, None, None).is_some(),
            "unexpired bounded close_proposal at simulated now=200 must hold out the row"
        );
        assert_eq!(
            held_out_why(&bounded, 600.0, 1800.0, None, None),
            None,
            "expired bounded close_proposal at simulated now=600 must release the row"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_hour_live_and_task_waits_held_before_and_admitted_after() {
        let r = rules(json!({}));
        let ts = |s: &str| crate::clock::parse_stamp(s).unwrap();
        let before = ts("2026-12-30T13:30:00Z");
        let after_14 = ts("2026-12-30T14:01:00Z");
        let after_19 = ts("2026-12-30T19:01:00Z");
        let mk = |extra: Value| {
            let mut row = json!({
                "id": "task/27505", "status": "open", "created": ts("2026-12-30T12:00:00Z"),
                "criteria": ["done"], "next": "act",
            });
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { row[k] = v; }
            row
        };

        // 1. Same-day future ISO hour in next/criteria (UTC and timezone offset): held before its hour, admitted after.
        let iso_utc = mk(json!({"next": "not before 2026-12-30T19:00Z: upgrade 0001"}));
        let iso_pt = mk(json!({"criteria": ["run only after 2026-12-30T11:00-08:00"]}));
        assert!(r.why_not_offer(&iso_utc, before).is_some(), "same-day future UTC hour must be held before 19:00Z");
        assert!(r.why_not_offer(&iso_pt, before).is_some(), "same-day future PT hour must be held before 19:00Z");
        assert_eq!(r.why_not_offer(&iso_utc, after_19), None, "same-day UTC hour must be admitted after 19:00Z");
        assert_eq!(r.why_not_offer(&iso_pt, after_19), None, "same-day PT hour must be admitted after 19:00Z");

        // 2. --after at:STAMP without after_freed: held before its hour, admitted immediately after its hour.
        let at_wait = mk(json!({"after": ["at:2026-12-30T14:00:00Z"]}));
        assert!(r.why_not_offer(&at_wait, before).is_some(), "--after at:FUTURE must be held");
        assert!(is_waiting(at_wait.as_object().unwrap(), before).is_some(), "is_waiting must hold --after at:FUTURE");
        assert_eq!(r.why_not_offer(&at_wait, after_14), None, "--after at:PAST must be admitted after its hour");
        assert_eq!(is_waiting(at_wait.as_object().unwrap(), after_14), None, "is_waiting must release --after at:PAST");

        // 3. Mixed past at:STAMP + open task/N: still held until task/N ends.
        let mixed = mk(json!({"after": ["at:2026-12-30T12:00:00Z", "task/99"]}));
        assert!(r.why_not_offer(&mixed, after_14).is_some(), "past at: beside task/N must stay held");
        assert!(is_waiting(mixed.as_object().unwrap(), after_14).is_some());

        // 4. --after live:SHA and --after task/N: held until after_freed is stamped.
        let sha = "a".repeat(40);
        let live_wait = mk(json!({"after": [format!("live:{sha}")]}));
        let task_wait = mk(json!({"after": ["task/99"]}));
        assert!(r.why_not_offer(&live_wait, after_19).is_some(), "--after live:SHA must stay held unfreed");
        assert!(r.why_not_offer(&task_wait, after_19).is_some(), "--after task/N must stay held unfreed");
        let live_freed = mk(json!({"after": [format!("live:{sha}")], "after_freed": after_14}));
        let task_freed = mk(json!({"after": ["task/99"], "after_freed": after_14}));
        assert_eq!(r.why_not_offer(&live_freed, after_19), None, "freed live:SHA must be admitted");
        assert_eq!(r.why_not_offer(&task_freed, after_19), None, "freed task/N must be admitted");

        // 5. waits_for + future due and READ preserves waits_for for lanecap.
        assert!(READ.contains(&"waits_for"), "offer::READ must preserve waits_for for lanecap follow.jsonl filter");
        let waits_for_row = mk(json!({"waits_for": "task/25014 disk cut", "due": ts("2026-12-30T14:00:00Z")}));
        assert!(r.why_not_offer(&waits_for_row, before).is_some(), "waits_for + future due must be held before due");
        assert_eq!(r.why_not_offer(&waits_for_row, after_14), None, "waits_for + expired due must be admitted after due");
    }
}
