//! THE CLASS: a list nobody fills. Lane-fill starts helpers only on the rows a seat holds, so a free seat whose rows were
//! all blocked or used up stood idle beside a seat of its project that held more ready rows than it could run.

use crate::planlead::{offer_key, owner, row_id, work_status, SeatRoom};
use crate::settings::Settings;
use fleetd_tasks::resident::{lanefill, offer, rowclock};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The handoff door: (the row as read, the seat that takes it, why).
pub type Hand = Arc<dyn Fn(&Value, &str, &str) -> Result<(), String> + Send + Sync>;

/// How long a row stays where a hand-off put it.
const REST_S: f64 = 86_400.0;
/// Default hours a holder's free lane keeps a row (`runnext.keep_free_h`).
const KEEP_FREE_DEFAULT_H: f64 = 2.0;
/// Default seconds after filing or taking before the mover may move a row (`runnext.move_settle_s`, 15 min).
const SETTLE_DEFAULT_S: f64 = 900.0;
/// How many rows one look asks the door about beyond those it may move: each ask is a git read.
const REFUSALS_MAX: usize = 5;
/// How many times this tick may auto-move a single row while it stays open.
const MAX_MOVES_PER_ROW: usize = 2;

/// The word of `runnext.move_seats` that names every worker seat with room by the measured value.
pub const MEASURED_WORD: &str = "measured";

/// The free places Door B's MEASURED decider reads for a seat of the published row `fact` (seat-facts.json: the input that
/// decider reads at a launch too); None where its pool is walled, sipping or unread, or no plan was measured.
pub fn measured_free(fact: &Value, s: &Settings, now: f64) -> Option<u64> {
    let source = fact["ceiling_source"].as_str().unwrap_or_default();
    let mode = source.strip_prefix("mode ").and_then(|rest| rest.split_whitespace().nth(1)).unwrap_or_default().trim_end_matches(':');
    if fact["pool_unread"] == true || fact["family"] == "offboarded" || fact["lanes_ceiling"].as_u64().is_none()
        || ["WALLED", "EMPTY", "RESERVED", "SIP", "UNKNOWN"].contains(&mode)
    {
        return None;
    }
    let taken = fact["lanes_used"].as_i64()?;
    let input = crate::doorb::DoorInput {
        mode: crate::doorb::Mode::Shadow, seat: "", family: "", model: None, hand_word: None,
        measured_plan: fact["lanes_ceiling"].as_u64(),
        last_published_plan: None,
        measured_without_word: fact["planner_would_give"].as_u64(),
        measured_why: None,
        parked_on_admitting_pool: fact["ceiling_parked"] == true,
        family_word: None, taken, prior_size: None, wall_hits: 0, unsure: None, card_room: None, walls: None, now,
    };
    match crate::doorb::evaluate_measured(&input, s) {
        crate::doorb::DoorVerdict::Admit { effective: Some(lanes), .. } => lanes.checked_sub(taken.max(0) as u64).filter(|n| *n > 0),
        _ => None,
    }
}

/// What one taking seat never takes, read off its record.
struct Walls {
    /// The one project its account is homed to.
    homed: Option<String>,
    /// Its chats go to model training.
    trains: bool,
    /// The area of its record; None: it names none.
    area: Option<fleetd_seats::realms::Claim>,
    /// Its role is expert: it takes its area's rows alone.
    expert: bool,
    /// The projects the owner named private (`capacity.private_projects`), for
    /// [`crate::doorb::row_is_private`] — the one privacy decision the door shares.
    private_projects: Vec<String>,
}

impl Walls {
    /// Err: the account of a homed family did not read, so the seat takes nothing.
    fn of(name: &str, family: Option<&str>, record: Option<&Value>, s: &Settings) -> Result<Walls, String> {
        let private_projects = s.words("capacity.private_projects");
        let Some(rec) = record else {
            return Ok(Walls { homed: None, trains: false, area: None, expert: false, private_projects })
        };
        let homed = match family {
            Some(family) => crate::doorb::homed_project_for_seat(family, rec, s)?,
            None => None,
        };
        Ok(Walls {
            homed,
            trains: fleetd_seats::record::chats_to_training_why(rec).is_some(),
            area: rec.as_object().and_then(fleetd_seats::keycheck::area_word).map(|area| fleetd_seats::realms::Claim::of(name, area)),
            expert: rec["role"] == "expert",
            private_projects,
        })
    }

    fn keep_out(&self, row: &Value) -> bool {
        (self.trains && crate::doorb::row_is_private(row, &self.private_projects))
            || (self.expert && !self.own(row))
    }

    /// Whether the row's paths all lie in its area.
    fn own(&self, row: &Value) -> bool {
        self.area.as_ref().is_some_and(|area| fleetd_tasks::handoff::lies_in(row, area))
    }
}

/// The row's own words, as `runnext.move_never_words` reads them.
fn row_words(row: &Value) -> String {
    let mut words = String::new();
    for field in ["title", "next", "criteria", "check", "criteria_goal", "note", "labels"] {
        let mut texts = Vec::new();
        crate::planlead::strings_of(&row[field], &mut texts, 0);
        for text in texts {
            words.push_str(&said(text));
            words.push(' ');
        }
    }
    words
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waited {
    pub id: String,
    pub from: String,
    pub why: String,
}

/// What one mover look did: the row ids moved and the donor rows that waited on settle time or a live lane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub moved: Vec<String>,
    pub waited: Vec<Waited>,
    /// Rows a seat with a spare place was judged for and not given, each with the class of reason. A row its holder
    /// will start itself is not one.
    pub refused: BTreeMap<String, String>,
}

/// A refusal's reason without what differs from row to row, so that equal reasons count as one.
fn class_of(why: &str) -> String {
    if why.starts_with("live lane") {
        return "a live lane of its number".to_owned();
    }
    why.split([':', '(']).next().unwrap_or(why).trim().to_owned()
}

pub(crate) fn read_waited(doc: &Value) -> Vec<Waited> {
    doc["move_waited"].as_array().into_iter().flatten().filter_map(|w| {
        Some(Waited {
            id: w["id"].as_str()?.to_owned(),
            from: w["from"].as_str()?.to_owned(),
            why: w["why"].as_str()?.to_owned(),
        })
    }).collect()
}

pub(crate) fn waited_doc(waited: &[Waited]) -> Value {
    Value::Array(waited.iter().map(|w| json!({"id": w.id, "from": w.from, "why": w.why})).collect())
}

/// One row this tick moved, kept in its state file while the row is open.
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    pub at: f64,
    /// Every seat that has held it (donors and recipients), oldest first.
    pub from: Vec<String>,
    /// How many times this tick has auto-moved the row.
    pub count: usize,
    /// Its project, whose lead hears the count.
    pub project: String,
    /// Whether that lead's row counted it.
    pub told: bool,
}

pub type Moves = BTreeMap<String, Moved>;

pub(crate) fn read_moves(doc: &Value) -> Moves {
    doc["moved"].as_object().into_iter().flatten().filter_map(|(id, m)| {
        let mut from: Vec<String> = m["from"].as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        for seat in m["seen"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !from.iter().any(|x| x.eq_ignore_ascii_case(seat)) {
                from.push(seat.to_owned());
            }
        }
        let count = m["count"].as_u64().map(|n| n as usize).unwrap_or_else(|| from.len().max(1));
        Some((id.clone(), Moved { at: m["at"].as_f64()?, from, count, project: m["project"].as_str()?.to_owned(), told: m["told"] == true }))
    }).collect()
}

pub(crate) fn moves_doc(moves: &Moves) -> Value {
    Value::Object(moves.iter().map(|(id, m)| (id.clone(), json!({"at": m.at, "from": m.from, "count": m.count, "project": m.project, "told": m.told}))).collect())
}

/// What a row must be before it is offered or changes hands, read once a look.
pub struct Clear {
    rules: offer::Rules,
    never: Vec<String>,
    owner_label: String,
    owner_names: Vec<String>,
    seat_aliases: BTreeMap<String, String>,
    suffixes: Vec<String>,
    tried: lanefill::Ledger,
    /// The fleet's settings values, read by [`rowclock::began_cutoff`].
    values: serde_json::Map<String, Value>,
    /// Seconds after a row is filed or taken before it may move (`runnext.move_settle_s`, default 900 s).
    settle_s: f64,
    /// Seconds a startable row is kept for its holder's free lane (`runnext.keep_free_h`; 0: for ever).
    keep_free_s: f64,
    /// Whether an old "began" mark ages out: only for the move, never for what the lead's row proposes.
    aging: bool,
    root: std::path::PathBuf,
    tier_briefs: Vec<String>,
    brief_grace_h: f64,
    brief_cache: std::sync::Mutex<fleetd_tasks::brief::PassCache>,
}

impl Clear {
    pub fn of(root: &Path, s: &Settings) -> Result<Clear, String> {
        let mut owner_names: Vec<String> = s.words("chat.owner_names")
            .iter()
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect();
        if owner_names.is_empty() {
            owner_names = fleetd_seats::wake::rest::owner_names(root);
        }
        let seat_aliases = (*fleetd_seats::record::current_names(root)).clone();
        let values = fleetd_tasks::resident::values(root);
        Ok(Clear {
            rules: offer::Rules::of(&values, Some(offer::ASK_PATTERN_DEFAULT))?
                .with_global(root)
                .with_records_dir(s.path(root, "planner.front_seats_dir")),
            never: s.words("runnext.move_never_words").iter().map(|w| said(w)).filter(|w| !w.is_empty()).collect(),
            owner_label: fleetd_infra::owner_wait::OWNER_ASK_LABEL.to_owned(),
            owner_names,
            seat_aliases,
            suffixes: fleetd_tasks::commitproof::STALE_TARGET_SUFFIXES.iter().map(|w| (*w).to_owned()).collect(),
            tried: lanefill::Ledger::under(root),
            values,
            settle_s: s.number("runnext.move_settle_s").unwrap_or(SETTLE_DEFAULT_S).max(0.0),
            keep_free_s: s.number("runnext.keep_free_h").unwrap_or(KEEP_FREE_DEFAULT_H).max(0.0) * 3600.0,
            aging: false,
            root: root.to_path_buf(),
            tier_briefs: s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY),
            brief_grace_h: fleetd_tasks::brief::DEFAULT_GRACE_H,
            brief_cache: std::sync::Mutex::new(fleetd_tasks::brief::PassCache::default()),
        })
    }

    pub(crate) fn tier_brief_stop_move(&self, row: &Value, family: Option<&str>) -> Option<String> {
        if fleetd_tasks::brief::policy_for_family(family, &self.tier_briefs) != fleetd_tasks::brief::Policy::Brief {
            return None;
        }
        let map = row.as_object()?;
        if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
            return None;
        }
        let mut cache = self.brief_cache.lock().unwrap_or_else(|e| e.into_inner());
        let check = fleetd_tasks::brief::inspect_cached(&self.root, map, family, &self.tier_briefs, &mut cache);
        let missing = check.missing();
        (!missing.is_empty()).then(|| format!("needs a brief ({}){}", missing.join(", "), check.self_brief_note()))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn owner_names(&self) -> &[String] {
        &self.owner_names
    }

    /// Why a tier 2/3 seat's own row cannot start now (enforced brief gate; respects 48h grace for older rows).
    pub(crate) fn tier_brief_stop_own(
        &self,
        row: &Value,
        family: Option<&str>,
        now: f64,
        finished: &fleetd_tasks::finished::Finished,
    ) -> Option<String> {
        if fleetd_tasks::brief::policy_for_family(family, &self.tier_briefs) != fleetd_tasks::brief::Policy::Brief {
            return None;
        }
        let map = row.as_object()?;
        if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
            return None;
        }
        let mut cache = self.brief_cache.lock().unwrap_or_else(|e| e.into_inner());
        let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
            &self.root,
            map,
            family,
            &self.tier_briefs,
            self.brief_grace_h,
            now,
            finished,
            &mut cache,
        );
        match verdict {
            fleetd_tasks::brief::GateVerdict::Stop { missing, .. } => {
                Some(format!("needs a brief ({}){}", missing.join(", "), check.self_brief_note()))
            }
            _ => None,
        }
    }

    /// The judge of the move itself, where a "began" mark older than `runnext.began_stale_h` no longer holds a row.
    pub fn aging(mut self) -> Clear {
        self.aging = true;
        self
    }

    /// Keep the kind: a pending restart only pauses delivery, unlike a permanent exclusion.
    pub(crate) fn seat_hold(&self, seat: &str, now: f64) -> Option<(offer::SeatHold, String)> {
        self.rules.seat_hold(seat, now)
    }

    pub fn seat_held_why(&self, seat: &str, now: f64) -> Option<String> {
        self.seat_hold(seat, now).map(|(_, why)| why)
    }

    /// When the lane-fill of any of `seats` last had a helper on the row ([`lanefill::Ledger::ran_on`]).
    pub fn ran(&self, seats: &[SeatRoom], id: &str) -> Option<f64> {
        seats.iter().filter_map(|x| self.tried.ran_on(&x.name, id)).reduce(f64::max)
    }

    fn live_lane_why(&self, row: &Value, now: f64) -> Option<String> {
        let id = row_id(row);
        if id.is_empty() {
            return None;
        }
        match self.rules.blocking_lanes_at(id, None, now) {
            Err(why) => Some(format!("standing lanes did not read ({why})")),
            Ok(live) => {
                if live.is_empty() {
                    return None;
                }
                let noun = if live.len() == 1 { "lane" } else { "lanes" };
                let named: Vec<String> = live.into_iter().map(|(lane, holder)| {
                    if holder.is_empty() { lane } else { format!("{lane} held by {holder}") }
                }).collect();
                Some(format!("live {noun} {}", named.join(", ")))
            }
        }
    }

    /// Whether the holder's free lane has had `row` for `runnext.keep_free_h`, counted from when it was filed or taken.
    fn kept_too_long(&self, row: &Value, now: f64) -> bool {
        self.keep_free_s > 0.0 && filed_or_taken_at(row).is_some_and(|at| now - at >= self.keep_free_s)
    }

    fn recent_why(&self, row: &Value, now: f64) -> Option<String> {
        if self.settle_s <= 0.0 {
            return None;
        }
        let at = filed_or_taken_at(row)?;
        if now - at < self.settle_s {
            let age = fmt_dur((now - at).max(0.0));
            let wait = fmt_dur(self.settle_s);
            return Some(format!("filed or taken {age} ago, waits {wait} (runnext.move_settle_s)"));
        }
        None
    }

    /// Why nobody can start the row now, whatever its close waits on.
    fn stopped(&self, row: &Value, now: f64) -> Option<String> {
        if row["kind"].as_str().is_some_and(|k| !k.is_empty() && k != "task") {
            return Some("it is not a task".into());
        }
        if work_status(row) != Some("open") {
            return Some("it is not open".into());
        }
        self.live_lane_why(row, now).or_else(|| self.rules.why_not_offer(row, now))
    }

    /// Why nobody can start the row now, None when its owner could.
    fn held(&self, row: &Value, now: f64) -> Option<String> {
        row["close_proposal"].is_object().then(|| "its close is proposed".into()).or_else(|| self.stopped(row, now))
    }

    /// Why the row is offered to no seat, None when it may be: open task, not held, stood down, blocked, or waiting on the
    /// owner's answer. A close proposal is not judged here (it holds a row only until answered or its bound passes, which
    /// the lead's row reads itself); change-of-hands guards (`runnext.move_never_words`, owner-ask labels, owner began)
    /// belong only in [`Clear::why_not`], never keeping a seat's own row off its offer.
    pub fn why_not_offer(&self, row: &Value, now: f64) -> Option<String> {
        self.stopped(row, now)
    }

    /// The newest dated act that marks the row as begun by `who`, its filing where no mark is dated.
    fn last_act(&self, row: &Value, who: &str, ran: Option<f64>) -> Option<f64> {
        let at = |v: &Value, key: &str| v.get(key).and_then(fleetd_bones::seat_passes::parse_ts_epoch);
        let when = |v: &Value| at(v, "at").or_else(|| at(v, "ts"));
        let theirs = |v: &Value| {
            v.get("by").and_then(Value::as_str).is_some_and(|by| fleetd_bones::seat_passes::lifecycle::same_seat(by.trim(), who, &self.seat_aliases))
        };
        let filed = at(row, "created").or_else(|| at(row, "ts"));
        let stamp = (row["ev"] != "standdown" && theirs(row)).then(|| at(row, "at")).flatten().filter(|t| filed.is_none_or(|f| *t > f));
        row["comments"].as_array().into_iter().flatten().filter(|c| theirs(c)).filter_map(when)
            .chain(stamp)
            .chain(Some(&row["touched"]).filter(|t| theirs(t)).and_then(when))
            .chain(when(&row["observed"]))
            .chain(ran)
            .reduce(f64::max)
            .or(filed)
    }

    /// Why an open row may not change hands, None when it may. `ran`: [`Clear::ran`].
    pub fn why_not(&self, row: &Value, now: f64, ran: Option<f64>) -> Option<String> {
        self.judge_row(row, now, ran).0
    }

    /// Same as [`Clear::why_not`], paired with whether the reason is a mover wait (live lane of its number or filed/taken
    /// inside `runnext.move_settle_s`) that the pass reports.
    fn judge_row(&self, row: &Value, now: f64, ran: Option<f64>) -> (Option<String>, bool) {
        let Some(map) = row.as_object() else { return (Some("it did not read".into()), false) };
        if row["close_proposal"].is_object() {
            return (Some("its close is proposed".into()), false);
        }
        if row["kind"].as_str().is_some_and(|k| !k.is_empty() && k != "task") {
            return (Some("it is not a task".into()), false);
        }
        if work_status(row) != Some("open") {
            return (Some("it is not open".into()), false);
        }
        if let Some(why) = self.live_lane_why(row, now) {
            return (Some(why), true);
        }
        if let Some(why) = self.rules.why_not_offer(row, now) {
            return (Some(why), false);
        }
        if row["origin"].as_str().is_some_and(|o| o.trim().eq_ignore_ascii_case("owner"))
            || row["by"].as_str().is_some_and(|by| {
                let by = by.trim();
                !by.is_empty() && fleetd_seats::wake::rest::is_owner_name(by, &self.owner_names)
            })
        {
            return (Some("the owner asked for it".into()), false);
        }
        let ask_label = |l: &str| {
            let l = l.trim().to_lowercase();
            (!self.owner_label.is_empty() && l == self.owner_label)
                || self.owner_names.iter().any(|name| l == format!("{name}-ask"))
        };
        let labels = row["labels"].as_array().into_iter().flatten().filter_map(Value::as_str);
        if labels.into_iter().any(ask_label) {
            return (Some("the owner asked for it".into()), false);
        }
        if let Some(why) = self.rules.not_ready_why(map, now) {
            return (Some(why), false);
        }
        if !refs(row).any(names_work) && crate::planlead::cited_paths(row, &self.suffixes, 1).is_empty() {
            return (Some("it names no path and no ref".into()), false);
        }
        let words = row_words(row);
        if let Some(w) = self.never.iter().find(|w| contains_word(&words, w)) {
            return (Some(format!("it says {w:?} (runnext.move_never_words)")), false);
        }
        if let Some(why) = self.recent_why(row, now) {
            return (Some(why), true);
        }
        if handed_within_rest(row, now) {
            return (Some("it was handed over within a day".into()), false);
        }
        let who = owner(row).unwrap_or_default();
        if who.is_empty() && refs(row).any(|r| r.starts_with("claimed:")) {
            return (Some("a seat claimed it".into()), false);
        }
        let wrote = |c: &Value| {
            !who.is_empty() && c["by"].as_str().is_some_and(|by| {
                let by = by.trim();
                !by.is_empty() && fleetd_bones::seat_passes::lifecycle::same_seat(by, who, &self.seat_aliases)
            })
        };
        let owner_acted = !who.is_empty()
            && fleetd_tasks::resident::idleassigned::answered(row, &who.to_lowercase(), &self.seat_aliases);
        let began = if row["observed"].is_object() {
            Some("it already has an observation")
        } else if ran.is_some() {
            Some("a helper tried it")
        } else if owner_acted || row["comments"].as_array().into_iter().flatten().any(wrote) || refs(row).any(|r| r.starts_with("meld:")) {
            Some("its owner began on it")
        } else {
            None
        };
        if let Some(why) = began {
            let cutoff = self.aging.then(|| rowclock::began_cutoff(&self.values, row["priority"].as_str(), now)).flatten();
            if !cutoff.is_some_and(|c| self.last_act(row, who, ran).is_some_and(|t| t < c)) {
                return (Some(why.into()), false);
            }
        }
        (None, false)
    }
}

/// Newest timestamp when `row` was filed or taken by its holder: filing (`created`/`ts`, or `at` on `ev == "add"`),
/// custody/handoff/takeover (`custody_updated`, `custody.updated`, `handoff_at`, `takeover.ts`), placement (`placed.at`/`ts`),
/// or a take/claim/place/handoff event stamp (`at`).
fn filed_or_taken_at(row: &Value) -> Option<f64> {
    let parse = fleetd_bones::seat_passes::parse_ts_epoch;
    let filed = row.get("created").and_then(parse).or_else(|| row.get("ts").and_then(parse));
    let ev_at = row["ev"].as_str()
        .filter(|ev| matches!(*ev, "add" | "handoff" | "claim" | "take" | "place"))
        .and_then(|_| row.get("at").and_then(parse));
    let placed_at = row.get("placed").and_then(|p| p.get("at").or_else(|| p.get("ts"))).and_then(parse);
    let stamps = [
        filed,
        ev_at,
        placed_at,
        row.get("custody_updated").and_then(parse),
        row.get("custody").and_then(|c| c.get("updated")).and_then(parse),
        row.get("handoff_at").and_then(parse),
        row.get("takeover").and_then(|t| t.get("ts")).and_then(parse),
    ];
    stamps.into_iter().flatten().filter(|t| t.is_finite()).reduce(f64::max)
}

fn fmt_dur(secs: f64) -> String {
    if secs < 60.0 {
        format!("{} s", secs.round() as i64)
    } else {
        format!("{} min", (secs / 60.0).round() as i64)
    }
}

/// Whether `row` was handed over inside `REST_S`: checks the latest `ev: "handoff"` stamp AND persistent custody
/// timestamps (`custody_updated`, `custody.updated`, `handoff_at`, `takeover.ts`) so a later comment or label update
/// never wipes the 24h cooldown.
fn handed_within_rest(row: &Value, now: f64) -> bool {
    if row["ev"] == "handoff" && row["at"].as_f64().is_none_or(|at| now - at < REST_S) {
        return true;
    }
    let stamps = [
        row.get("custody_updated"),
        row.get("custody").and_then(|c| c.get("updated")),
        row.get("handoff_at"),
        row.get("takeover").and_then(|t| t.get("ts")),
    ];
    stamps
        .into_iter()
        .flatten()
        .filter_map(fleetd_bones::seat_passes::parse_ts_epoch)
        .any(|at| at.is_finite() && now - at < REST_S)
}

/// Lower case, one space between words: how a row's words and the setting's are compared.
fn said(text: &str) -> String {
    text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `haystack` contains `needle` with an ASCII alphanumeric word boundary on both sides.
fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    !needle.is_empty() && haystack.match_indices(needle).any(|(start, _)| {
        let end = start + needle.len();
        (start == 0 || !bytes[start - 1].is_ascii_alphanumeric())
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
    })
}

fn refs(row: &Value) -> impl Iterator<Item = &str> {
    row["refs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim)
}

/// Whether a ref says where the work is: a repo path or source directory, another row, or a commit.
fn names_work(r: &str) -> bool {
    let sha = (7..=40).contains(&r.len()) && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let path = r.rsplit_once(':').filter(|(_, at)| at.bytes().all(|b| b.is_ascii_digit() || b == b'-')).map_or(r, |(p, _)| p);
    sha || r.strip_prefix("task/").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        || fleetd_tasks::commitproof::path_ref(path) || fleetd_tasks::handoff::names_dir(r)
}

/// One row judged for a move: its id, the seat that holds it (empty: nobody), and why it stays there (None: it may go).
pub struct Judged<'a> {
    pub row: &'a Value,
    pub from: String,
    pub why: Option<String>,
    /// True when its holder had a free lane for it past `runnext.keep_free_h`.
    pub left: bool,
    /// True when `why` is a mover wait (`runnext.move_settle_s` or a live lane of its number) that the pass reports.
    pub waits: bool,
}

/// Every open row of `project` held by one of `donors` (seat, free lanes) or by nobody, by rank, a rank's ownerless rows first (oldest first), then the holders' in the order lane-fill would take them, each with why it stays.
#[allow(clippy::too_many_arguments)]
pub fn judge<'a>(rows: &'a [Value], donors: &BTreeMap<String, i64>, same: &dyn Fn(&str) -> bool, clear: &Clear, ran: &dyn Fn(&str) -> Option<f64>,
                 now: f64, finished: &fleetd_tasks::finished::Finished) -> Vec<Judged<'a>> {
    let mut mine: Vec<&Value> = rows.iter()
        // A row with no tag is its owner's project's: every donor stands in this one. With no owner either, it is nobody's.
        .filter(|r| owner(r).is_none_or(|o| donors.contains_key(o)) && row_project(r).map_or_else(|| owner(r).is_some(), same)).collect();
    mine.sort_by_cached_key(|r| {
        let (rank, due) = offer_key(r);
        match owner(r) {
            Some(_) => (rank, true, due),
            None => (rank, false, filed_or_taken_at(r).map_or(u64::MAX, |at| at as u64)),
        }
    });
    let mut keep = donors.clone();
    mine.into_iter().map(|row| {
        let from = owner(row).unwrap_or_default().to_owned();
        let free = keep.entry(from.clone()).or_default();
        let startable = *free > 0 && clear.held(row, now).is_none()
            && !row.as_object().is_some_and(|m| finished.row(m));
        let left = startable && clear.kept_too_long(row, now);
        let (why, waits) = if startable && !left {
            *free -= 1;
            (Some(format!("{from} has a free lane for it")), false)
        } else {
            clear.judge_row(row, now, ran(row_id(row)))
        };
        Judged { row, from, why, left, waits }
    }).collect()
}

pub(crate) fn row_project(row: &Value) -> Option<&str> {
    row.as_object().and_then(fleetd_tasks::verbs::tagged_project)
}

/// A row's holder as a line names it.
fn holder(from: &str) -> &str {
    if from.is_empty() { "nobody" } else { from }
}

/// A taker given no row is said, so that a rule that never acts does not look like one with nothing to do: in the
/// journal, or in the dry list's lines when `every`.
fn pass_over(every: bool, waited: &mut Vec<Waited>, name: &str, why: String) {
    if every {
        waited.push(Waited { id: String::new(), from: name.to_owned(), why });
    } else {
        eprintln!("planlead: no row moves to {name}: {why}");
    }
}

/// Default maximum rows moved at one look.
pub const MOVE_ROWS_DEFAULT: usize = 2;

/// What the move reads and the door it uses.
pub struct Doors<'a> {
    pub root: &'a Path,
    pub fill: &'a lanefill::Read,
    pub hand: &'a Hand,
    pub move_rows: usize,
}

/// One look: at most `d.move_rows` rows to the first named seat that needs one. Returns the ids moved.
pub fn look(d: &Doors<'_>, s: &Settings, seats: &[SeatRoom], rows: &[Value], moves: &mut Moves, now: f64) -> Vec<String> {
    look_report(d, s, seats, rows, moves, now).moved
}

/// One look: at most `d.move_rows` rows to the first named seat that needs one, returning both the moved ids and
/// every donor row that waited on `runnext.move_settle_s` or a live lane of its number (each also logged by the pass).
pub fn look_report(d: &Doors<'_>, s: &Settings, seats: &[SeatRoom], rows: &[Value], moves: &mut Moves, now: f64) -> Look {
    look_report_with(d, s, seats, rows, moves, now, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn look_report_with(
    d: &Doors<'_>,
    s: &Settings,
    seats: &[SeatRoom],
    rows: &[Value],
    moves: &mut Moves,
    now: f64,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    lead_of: Option<&crate::planlead::LeadOf>,
) -> Look {
    look_at(d, s, seats, rows, moves, now, register, lead_of, false)
}

/// [`look_report_with`]; `every`: every taking seat is served in this one look and `measured` stands whatever the setting
/// says, for the dry list ([`crate::planlead::dry_moves`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_at(
    d: &Doors<'_>,
    s: &Settings,
    seats: &[SeatRoom],
    rows: &[Value],
    moves: &mut Moves,
    now: f64,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    lead_of: Option<&crate::planlead::LeadOf>,
    every: bool,
) -> Look {
    lanefill::with_pass_scope(|| {
    let mut every_moved: Vec<String> = Vec::new();
    let mut refused_rows: BTreeMap<String, String> = BTreeMap::new();
    let record_of = |name: &str| register.and_then(|r| r.get(name)).and_then(|x| x.record.as_ref());
    let most = d.move_rows;
    let open: BTreeSet<&str> = rows.iter().map(row_id).collect();
    moves.retain(|id, m| now - m.at < REST_S || open.contains(id.as_str()));
    let key = |p: &str| fleetd_tasks::custodyserve::project_key(d.root, Some(p)).unwrap_or_else(|| p.trim().to_owned());
    let fill_cache = std::cell::RefCell::new(std::collections::HashMap::<String, Value>::new());
    let sample_of = |name: &str| -> Value {
        if let Some(cached) = fill_cache.borrow().get(name) {
            return cached.clone();
        }
        let fresh = (d.fill)(name, now);
        fill_cache.borrow_mut().insert(name.to_owned(), fresh.clone());
        fresh
    };
    let free_of = |name: &str| sample_of(name)["free"].as_i64();
    let mut shared_clear: Option<Clear> = None;
    let records_dir = s.path(d.root, "planner.front_seats_dir");
    let drain_h = fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H;
    let lend_rules = crate::lend::parse_rules(d.root, s);
    let mut waited = Vec::new();
    let mut waited_ids = BTreeSet::new();
    let finished = fleetd_tasks::finished::Finished::of(d.root, rows.iter().filter_map(Value::as_object), now, Duration::from_secs(30), None);
    // Phase 1: own-project moves go first.
    let mut phase1_seats = s.words("runnext.move_seats");
    // The places the measured value leaves each seat the word names; a seat named by name keeps the door's count alone.
    let mut measured: BTreeMap<String, u64> = BTreeMap::new();
    if every || phase1_seats.iter().any(|w| w == MEASURED_WORD) {
        phase1_seats.retain(|w| w != MEASURED_WORD);
        let facts = crate::usagefold::fresh_seat_facts(d.root, now);
        let mut takers: Vec<(u64, String)> = seats.iter()
            .filter(|x| x.live == Some(true) && !x.no_offers && !phase1_seats.contains(&x.name))
            .filter(|x| record_of(&x.name).is_some_and(|r| r["role"] == "worker"))
            .filter_map(|x| Some((measured_free(facts.get(&x.name)?, s, now)?, x.name.clone())))
            .collect();
        takers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (free, name) in takers {
            measured.insert(name.clone(), free);
            phase1_seats.push(name);
        }
    }
    for name in phase1_seats {
        let Some(to) = seats.iter().find(|x| x.name == name && x.live == Some(true) && !x.no_offers) else {
            pass_over(every, &mut waited, &name, "it is not live, takes no offers, or no seat has that name".to_owned());
            continue;
        };
        if let Some(why) = offer::seat_held_out_why(&records_dir, &name, now, drain_h) {
            pass_over(every, &mut waited, &name, why);
            continue;
        }
        let Some(project) = to.project.as_deref().map(key) else {
            pass_over(every, &mut waited, &name, "it is in no project".to_owned());
            continue;
        };
        let sample = sample_of(&name);
        if sample["startable_unread"] == true || sample["unread"].is_string() {
            let why = sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read");
            pass_over(every, &mut waited, &name, why.to_owned());
            continue;
        }
        let mut free = sample["free"].as_i64().unwrap_or_default().min(to.room.unwrap_or_default());
        if let Some(places) = measured.get(&name) {
            free = free.min(i64::try_from(*places).unwrap_or(i64::MAX));
        }
        if sample["under"] != true || free <= 0 {
            pass_over(every, &mut waited, &name, format!("no free helper place (free {})", free.max(0)));
            continue;
        }
        let own = match lanefill::own_starts(d.root, &sample) {
            Ok(own) => own,
            Err(why) => {
                pass_over(every, &mut waited, &name, why);
                continue;
            }
        };
        let spare = usize::try_from(free).unwrap_or(0).saturating_sub(own);
        let numbers = format!("free {free}, own startable {own}, spare {spare}");
        if spare == 0 {
            pass_over(every, &mut waited, &name, format!("its own rows take its free places ({numbers})"));
            continue;
        }
        let walls = match Walls::of(&name, to.family.as_deref(), record_of(&name), s) {
            Ok(walls) if walls.homed.as_deref().is_none_or(|p| key(p) == project) => walls,
            Ok(_) => {
                pass_over(every, &mut waited, &name, format!("its account is homed to another project ({numbers})"));
                continue;
            }
            Err(why) => {
                pass_over(every, &mut waited, &name, format!("{why} ({numbers})"));
                continue;
            }
        };
        if shared_clear.is_none() {
            match Clear::of(d.root, s).map(Clear::aging) {
                Ok(c) => shared_clear = Some(c),
                Err(_) => return Look { moved: every_moved, waited, refused: refused_rows },
            }
        }
        let clear = shared_clear.as_ref().expect("initialized above");
        let same = |p: &str| key(p) == project;
        let donors: BTreeMap<String, i64> = seats.iter()
            .filter(|x| x.name != name && x.live == Some(true) && x.project.as_deref().is_some_and(same))
            .filter_map(|x| Some((x.name.clone(), free_of(&x.name)?.max(0)))).collect();
        let ran = |id: &str| clear.ran(seats, id);
        let stance = offer::Stance { family: to.family.clone(), pool: None, mode: Some(offer::UNREAD.to_owned()) };
        let fits = |j: &Judged<'_>| {
            let id = row_id(j.row);
            j.why.is_none()
                && !moves.get(id).is_some_and(|m| {
                    now - m.at < REST_S
                        || m.count >= MAX_MOVES_PER_ROW
                        || m.from.iter().any(|seat| seat.eq_ignore_ascii_case(&name))
                })
                && !walls.keep_out(j.row)
                && clear.tier_brief_stop_move(j.row, to.family.as_deref()).is_none()
                && j.row.as_object().is_some_and(|row| clear.rules.refusal(&name, Some(&stance), id, row).is_none())
        };
        let judged = judge(rows, &donors, &same, clear, &ran, now, &finished);
        for j in &judged {
            if j.waits {
                if let Some(why) = &j.why {
                    let id = row_id(j.row).to_owned();
                    if waited_ids.insert(id.clone()) {
                        let from = holder(&j.from).to_owned();
                        eprintln!("planlead: {id} stays with {from}: {why}");
                        waited.push(Waited { id, from, why: why.clone() });
                    }
                }
            }
        }
        let clear_rows = judged.iter().filter(|j| j.why.is_none()).count();
        for j in &judged {
            let why = match &j.why {
                Some(why) if why.ends_with("has a free lane for it") => continue,
                Some(why) => class_of(why),
                None if fits(j) => continue,
                None => clear
                    .tier_brief_stop_move(j.row, to.family.as_deref())
                    .map(|w| class_of(&w))
                    .unwrap_or_else(|| "outside the taker's walls, or moved before".to_owned()),
            };
            refused_rows.insert(row_id(j.row).to_owned(), why);
        }
        let mut picked: Vec<Judged<'_>> = judged.into_iter().filter(fits).collect();
        // Rows of its own area first; within each half the rank stands.
        picked.sort_by_key(|j| !walls.own(j.row));
        let found = format!("{clear_rows} rows of its project may change hands, {} inside its walls ({numbers})", picked.len());
        if every {
            waited.push(Waited { id: String::new(), from: name.clone(), why: found.clone() });
        }
        let most_own = most.min(spare);
        let (mut done, mut refused) = (Vec::new(), 0);
        for j in picked {
            if done.len() == most_own || refused == REFUSALS_MAX {
                break;
            }
            let id = row_id(j.row).to_owned();
            let from_now = &j.from;
            let why = if from_now.is_empty() {
                format!("it had no owner, {name} has {free} free helper places and no row of its own to start; runnext.move_seats")
            } else if j.left {
                format!("{from_now} had a free helper place for it past runnext.keep_free_h and did not start it: {name} builds it, {from_now} reads it where it is in its own area")
            } else {
                format!("{from_now} has no free helper place for it, {name} has {free} and no row of its own to start; runnext.move_seats")
            };
            let because = format!("the lead's tick asked: {why}");
            match (d.hand)(j.row, &name, &because) {
                Ok(()) => {
                    let (mut from, mut count) = moves.get(&id).map(|m| (m.from.clone(), m.count)).unwrap_or_default();
                    for seat in [j.from.as_str(), name.as_str()].into_iter().filter(|x| !x.is_empty()) {
                        if !from.iter().any(|x| x.eq_ignore_ascii_case(seat)) {
                            from.push(seat.to_owned());
                        }
                    }
                    count += 1;
                    moves.insert(id.clone(), Moved { at: now, from, count, project: project.clone(), told: false });
                    done.push(id);
                }
                Err(why) => {
                    refused += 1;
                    refused_rows.insert(id.clone(), class_of(&why));
                    eprintln!("planlead: {id} stays with {}: {why}", holder(&j.from));
                }
            }
        }
        if every {
            every_moved.append(&mut done);
        } else if !done.is_empty() {
            return Look { moved: done, waited, refused: refused_rows };
        } else {
            pass_over(every, &mut waited, &name, found);
        }
    }
    if every || lend_rules.is_empty() || most == 0 {
        return Look { moved: every_moved, waited, refused: refused_rows };
    }
    let training_why = |seat_name: &str| -> Option<String> {
        if let Some(rec) = register.and_then(|r| r.get(seat_name)).and_then(|s| s.record.as_ref()) {
            return fleetd_seats::record::chats_to_training_why(rec);
        }
        fleetd_seats::keycheck::recorded_lending_facts(d.root, records_dir.parent().unwrap_or(d.root), seat_name)
            .ok()
            .flatten()
            .and_then(|(_, why)| why)
    };
    let mut borrowed_now: BTreeMap<(String, String), usize> = BTreeMap::new();
    for rule in &lend_rules {
        let count = crate::lend::borrowed_count_for(d.root, rows, seats, &rule.project, &rule.family, s);
        borrowed_now.insert((rule.project.clone(), rule.family.clone()), count);
    }
    // Per project, the rows only the missing label keeps at home: said once a look, as a count.
    let mut unlabelled: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut lent = Vec::new();
    for name in s.words(crate::lend::LENDERS_KEY) {
        let Some(to) = seats.iter().find(|x| x.name.eq_ignore_ascii_case(&name) && x.live == Some(true) && !x.no_offers) else { continue };
        let seat_name = to.name.clone();
        if offer::seat_held_out_why(&records_dir, &seat_name, now, drain_h).is_some() {
            continue;
        }
        // A seat of a family no word names lends nothing, so nothing is said of it.
        if !to.family.as_deref().is_some_and(|f| lend_rules.iter().any(|r| crate::lend::family_matches(&r.family, f, s))) {
            continue;
        }
        if let Some(why) = training_why(&seat_name) {
            let reason = format!("{why} (record marks chats_to_training): never takes another project's row");
            eprintln!("planlead: {seat_name} refused cross-project lend: {reason}");
            let w_id = format!("lend:{seat_name}");
            if waited_ids.insert(w_id.clone()) {
                waited.push(Waited { id: w_id, from: seat_name, why: reason });
            }
            continue;
        }
        let Some(seat_family) = to.family.as_deref() else { continue };
        let Some(home_project) = to.project.as_deref().map(key) else { continue };
        let walls = match Walls::of(&seat_name, Some(seat_family), record_of(&seat_name), s) {
            Ok(walls) => walls,
            Err(why) => {
                eprintln!("planlead: no cross-project row moves to {seat_name}: {why}");
                continue;
            }
        };
        let sample = sample_of(&seat_name);
        if sample["startable_unread"] == true || sample["unread"].is_string() {
            let why = sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read");
            eprintln!("planlead: no cross-project row moves to {seat_name}: {why}");
            continue;
        }
        let free = sample["free"].as_i64().unwrap_or_default().min(to.room.unwrap_or_default());
        if sample["under"] != true || free <= 0 {
            continue;
        }
        // Own ready rows always go first: reserve every free lane already spoken for by rows the seat holds.
        let held_startable = match lanefill::own_starts(d.root, &sample) {
            Ok(own) => own,
            Err(why) => {
                eprintln!("planlead: no cross-project row moves to {seat_name}: {why}");
                continue;
            }
        };
        let mut avail = usize::try_from(free).unwrap_or(0).saturating_sub(held_startable);
        if avail == 0 {
            continue;
        }
        if shared_clear.is_none() {
            match Clear::of(d.root, s).map(Clear::aging) {
                Ok(c) => shared_clear = Some(c),
                Err(_) => return Look { moved: Vec::new(), waited, refused: refused_rows },
            }
        }
        let clear = shared_clear.as_ref().expect("initialized above");
        let ran = |id: &str| clear.ran(seats, id);
        let stance = offer::Stance { family: to.family.clone(), pool: None, mode: Some(offer::UNREAD.to_owned()) };
        let mut done = Vec::new();
        let mut refused = 0usize;
        for rule in &lend_rules {
            if done.len() >= most || avail == 0 || refused >= REFUSALS_MAX {
                break;
            }
            if rule.project == home_project || walls.homed.as_deref().is_some_and(|p| key(p) != rule.project) {
                continue;
            }
            if !crate::lend::project_in_scope(d.root, &rule.project, s) {
                continue;
            }
            if !crate::lend::family_matches(&rule.family, seat_family, s) {
                continue;
            }
            let b_key = (rule.project.clone(), rule.family.clone());
            let used = borrowed_now.get(&b_key).copied().unwrap_or(0);
            let cap_left = rule.limit.saturating_sub(used);
            if cap_left == 0 {
                continue;
            }
            let b_lead = match lead_of {
                Some(resolve) => match resolve(&rule.project) {
                    Ok(lead) if !lead.trim().is_empty() => lead,
                    Ok(_) => {
                        eprintln!("planlead: no row of {} lends to {seat_name}: project lead is empty", rule.project);
                        continue;
                    }
                    Err(why) => {
                        eprintln!("planlead: no row of {} lends to {seat_name}: {why}", rule.project);
                        continue;
                    }
                },
                None => {
                    eprintln!("planlead: no row of {} lends to {seat_name}: no project lead reader is bound", rule.project);
                    continue;
                }
            };
            let target_proj = rule.project.as_str();
            let same_target = |p: &str| key(p) == target_proj;
            let donors: BTreeMap<String, i64> = seats.iter()
                .filter(|x| x.name != seat_name && x.live == Some(true) && x.project.as_deref().is_some_and(same_target))
                .filter_map(|x| Some((x.name.clone(), free_of(&x.name)?.max(0)))).collect();
            let fits = |j: &Judged<'_>| {
                let id = row_id(j.row);
                j.why.is_none()
                    && !moves.get(id).is_some_and(|m| {
                        now - m.at < REST_S
                            || m.count >= MAX_MOVES_PER_ROW
                            || m.from.iter().any(|seat| seat.eq_ignore_ascii_case(&seat_name))
                    })
                    && !walls.keep_out(j.row)
                    && clear.tier_brief_stop_move(j.row, to.family.as_deref()).is_none()
                    && j.row.as_object().is_some_and(|row| clear.rules.refusal(&seat_name, Some(&stance), id, row).is_none())
            };
            let judged = judge(rows, &donors, &same_target, clear, &ran, now, &finished);
            for j in &judged {
                if j.waits {
                    if let Some(why) = &j.why {
                        let id = row_id(j.row).to_owned();
                        if waited_ids.insert(id.clone()) {
                            let from = holder(&j.from).to_owned();
                            eprintln!("planlead: {id} stays with {from}: {why}");
                            waited.push(Waited { id, from, why: why.clone() });
                        }
                    }
                }
            }
            let (picked, kept): (Vec<Judged<'_>>, Vec<_>) = judged.into_iter().filter(fits)
                .filter(|j| !crate::lend::row_is_private(d.root, j.row, s))
                .partition(|j| crate::lend::row_allows(j.row));
            unlabelled.entry(target_proj.to_owned()).or_default().extend(kept.iter().map(|j| row_id(j.row).to_owned()));
            let mut left_for_rule = cap_left.min(avail).min(most.saturating_sub(done.len()));
            for j in picked {
                if left_for_rule == 0 || refused >= REFUSALS_MAX {
                    break;
                }
                let id = row_id(j.row).to_owned();
                let next_used = borrowed_now.get(&b_key).copied().unwrap_or(0) + 1;
                let why = format!(
                    "borrowed by {target_proj} ({} {next_used}/{}, runnext.lend_projects): {b_lead} (lead of {target_proj}) lands it; {seat_name} has {free} free helper places",
                    rule.family, rule.limit
                );
                let because = format!("the lead's tick asked: {why}");
                match (d.hand)(j.row, &seat_name, &because) {
                    Ok(()) => {
                        let (mut from, mut count) = moves.get(&id).map(|m| (m.from.clone(), m.count)).unwrap_or_default();
                        for seat in [j.from.as_str(), seat_name.as_str()].into_iter().filter(|x| !x.is_empty()) {
                            if !from.iter().any(|x| x.eq_ignore_ascii_case(seat)) {
                                from.push(seat.to_owned());
                            }
                        }
                        count += 1;
                        moves.insert(id.clone(), Moved { at: now, from, count, project: target_proj.to_owned(), told: false });
                        *borrowed_now.entry(b_key.clone()).or_default() += 1;
                        done.push(id);
                        avail = avail.saturating_sub(1);
                        left_for_rule = left_for_rule.saturating_sub(1);
                    }
                    Err(why) => {
                        refused += 1;
                        eprintln!("planlead: {id} stays with {}: {why}", holder(&j.from));
                    }
                }
            }
        }
        if !done.is_empty() {
            lent = done;
            break;
        }
    }
    for (project, ids) in unlabelled.iter().filter(|(_, ids)| !ids.is_empty()) {
        eprintln!("planlead: {} ready rows of {project} stay home: no label {}", ids.len(), crate::lend::LEND_LABEL);
    }
    Look { moved: lent, waited, refused: refused_rows }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// danger: stuck: rowmove::look_at called Doors::fill O(takers * donors) times and rebuilt Clear::of
    /// on every taker without lanefill::with_pass_scope, causing ~1.0 GB plan-lead-tick read spikes.
    #[test]
    fn look_report_samples_each_seat_once_and_reuses_clear_across_takers() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-rowmove-quad-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::create_dir_all(dir.join("fleetd-front/panes")).unwrap();

        let now = 1_800_000_000.0;
        let mut claims = serde_json::Map::new();
        claims.insert("_fence".into(), json!(1));
        for i in 0..100usize {
            claims.insert(
                format!("worktree:alpha:donor-task-{}-1226", 80_000 + i),
                json!({
                    "holder": format!("donor-{}", i % 6),
                    "repo": dir.join("missing-repo").to_string_lossy(),
                    "session": null,
                    "lease": format!("l{i:04}"),
                    "fence": 1,
                    "exp_wall": now + 3600.0,
                    "exp_mono": 999_999_999.0,
                    "ts": "2026-12-26T10:00:00Z",
                    "note": "x".repeat(300),
                }),
            );
        }
        std::fs::write(dir.join("chat/.claims.json"), Value::Object(claims).to_string()).unwrap();
        for p in 0..24usize {
            std::fs::write(
                dir.join(format!("fleetd-front/panes/p{p:02}.json")),
                json!({"handle": format!("p{p:02}"), "title": format!("helper-other-{}", "y".repeat(2000)), "pid": 0, "start": 0}).to_string(),
            ).unwrap();
        }

        let takers: Vec<String> = (0..6).map(|i| format!("taker-{i}")).collect();
        std::fs::write(
            dir.join(crate::settings::OVERRIDES),
            json!({
                "runnext.move_seats": takers,
                "runnext.move_settle_s": 0,
                "runnext.keep_free_h": 0,
            }).to_string(),
        ).unwrap();
        let s = Settings::load(&dir).unwrap();

        let mut seats = Vec::new();
        for t in &takers {
            seats.push(SeatRoom {
                name: t.clone(), project: Some("alpha".into()), room: Some(2), running: Some(0),
                parked: Some(0), cap: Some(2), live: Some(true), family: Some("claude".into()),
                no_offers: false, posture: crate::board::LoadPosture::open(),
            });
        }
        for d in 0..6usize {
            seats.push(SeatRoom {
                name: format!("donor-{d}"), project: Some("alpha".into()), room: Some(0), running: Some(2),
                parked: Some(0), cap: Some(2), live: Some(true), family: Some("claude".into()),
                no_offers: false, posture: crate::board::LoadPosture::open(),
            });
        }
        let rows: Vec<Value> = (0..60usize).map(|i| json!({
            "id": format!("task/{}", 80_000 + i),
            "kind": "task",
            "status": "open",
            "owner": format!("donor-{}", i % 6),
            "project": "alpha",
            "title": format!("work {i}"),
            "criteria": ["done"],
            "refs": ["rust/crates/foo/src/a.rs"],
            "created": now - 7200.0,
        })).collect();

        let fill_calls = Arc::new(AtomicUsize::new(0));
        let fill_counter = Arc::clone(&fill_calls);
        let fill: lanefill::Read = Arc::new(move |seat: &str, _at: f64| {
            fill_counter.fetch_add(1, Ordering::Relaxed);
            if seat.starts_with("taker-") {
                json!({"seat": seat, "free": 2, "under": true, "rows": []})
            } else {
                json!({"seat": seat, "free": 0, "under": false, "rows": []})
            }
        });
        let hand: Hand = Arc::new(|_, _, _| Ok(()));
        let doors = Doors { root: &dir, fill: &fill, hand: &hand, move_rows: MOVE_ROWS_DEFAULT };
        let mut moves = Moves::new();

        // Warm process-wide shipped defaults once so rchar measures only this look_report pass.
        let _ = Clear::of(&dir, &s);
        let mark = fleetd_infra::proc::thread_read_mark();
        let look = look_report(&doors, &s, &seats, &rows, &mut moves, now);
        let rchar = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let calls = fill_calls.load(Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(look.moved.is_empty(), "every row is held by a live standing lane: {:?}", look.moved);
        assert!(
            calls <= seats.len(),
            "look_report must sample each seat via Doors::fill at most once (<= {}), called {calls} times",
            seats.len(),
        );
        assert!(
            rchar < 256 * 1024,
            "look_report across 6 takers must reuse Clear and pass-scoped reads (< 256 KiB, read {rchar} B)",
        );
    }
}
