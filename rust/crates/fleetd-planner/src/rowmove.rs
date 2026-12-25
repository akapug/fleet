//! THE CLASS: a list nobody fills. Lane-fill starts helpers only on the rows a seat holds, so a free seat whose rows were
//! all blocked or used up stood idle beside a seat of its project that held more ready rows than it could run.

use crate::planlead::{offer_key, owner, row_id, work_status, SeatRoom};
use crate::settings::Settings;
use fleetd_tasks::resident::{lanefill, offer, rowclock};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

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
}

impl Clear {
    pub fn of(root: &Path, s: &Settings) -> Result<Clear, String> {
        let ask = s.text("owner_asks.ask_pattern");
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
            rules: offer::Rules::of(&values, Some(ask.as_str()).filter(|p| !p.is_empty()))?
                .with_global(root)
                .with_records_dir(s.path(root, "planner.front_seats_dir")),
            never: s.words("runnext.move_never_words").iter().map(|w| said(w)).filter(|w| !w.is_empty()).collect(),
            owner_label: s.text("console.owner_ask_label").trim().to_lowercase(),
            owner_names,
            seat_aliases,
            suffixes: s.words("runnext.stale_target_suffixes"),
            tried: lanefill::Ledger::under(root),
            values,
            settle_s: s.number("runnext.move_settle_s").unwrap_or(SETTLE_DEFAULT_S).max(0.0),
            keep_free_s: s.number("runnext.keep_free_h").unwrap_or(KEEP_FREE_DEFAULT_H).max(0.0) * 3600.0,
            aging: false,
        })
    }

    /// The judge of the move itself, where a "began" mark older than `runnext.began_stale_h` no longer holds a row.
    pub fn aging(mut self) -> Clear {
        self.aging = true;
        self
    }

    /// Why `seat` is held out from new helper work at `now` (queued fresh start inside its hours bound).
    pub fn seat_held_why(&self, seat: &str, now: f64) -> Option<String> {
        self.rules.seat_held_why(seat, now)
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
        let mut words = String::new();
        for field in ["title", "next", "criteria", "check", "criteria_goal", "note", "labels"] {
            let mut texts = Vec::new();
            crate::planlead::strings_of(&row[field], &mut texts, 0);
            for text in texts {
                words.push_str(&said(text));
                words.push(' ');
            }
        }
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
        || fleetd_tasks::commitproof::path_ref(path) || names_dir(r)
}

/// A directory inside a checkout: three plain segments or more, which no branch name of a lane has.
fn names_dir(r: &str) -> bool {
    let segs: Vec<&str> = r.trim_end_matches('/').split('/').collect();
    segs.len() >= 3 && !matches!(segs[0], "lane" | "helper" | "origin" | "refs")
        && segs.iter().all(|s| !matches!(*s, "" | "." | "..") && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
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

/// Every open row of `project` held by one of `donors` (seat, free lanes) or by nobody, by rank, a rank's ownerless rows
/// first (oldest first), then the holders' in the order lane-fill would take them, each with why it stays. Each donor keeps
/// as many startable rows as it has free lanes, none past `runnext.keep_free_h`. `same` says whether a row's project is this one.
pub fn judge<'a>(rows: &'a [Value], donors: &BTreeMap<String, i64>, same: &dyn Fn(&str) -> bool, clear: &Clear, ran: &dyn Fn(&str) -> Option<f64>,
                 priorities: &[String], now: f64) -> Vec<Judged<'a>> {
    let mut mine: Vec<&Value> = rows.iter()
        // A row with no tag is its owner's project's: every donor stands in this one. With no owner either, it is nobody's.
        .filter(|r| owner(r).is_none_or(|o| donors.contains_key(o)) && row_project(r).map_or_else(|| owner(r).is_some(), same)).collect();
    mine.sort_by_cached_key(|r| {
        let (rank, due) = offer_key(r, priorities);
        match owner(r) {
            Some(_) => (rank, true, due),
            None => (rank, false, filed_or_taken_at(r).map_or(u64::MAX, |at| at as u64)),
        }
    });
    let mut keep = donors.clone();
    mine.into_iter().map(|row| {
        let from = owner(row).unwrap_or_default().to_owned();
        let free = keep.entry(from.clone()).or_default();
        let startable = *free > 0 && clear.held(row, now).is_none();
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

/// What the move reads and the door it uses.
pub struct Doors<'a> {
    pub root: &'a Path,
    pub fill: &'a lanefill::Read,
    pub hand: &'a Hand,
}

/// One look: at most `runnext.move_rows` rows to the first named seat that needs one. Returns the ids moved.
pub fn look(d: &Doors<'_>, s: &Settings, seats: &[SeatRoom], rows: &[Value], moves: &mut Moves, now: f64) -> Vec<String> {
    look_report(d, s, seats, rows, moves, now).moved
}

/// One look: at most `runnext.move_rows` rows to the first named seat that needs one, returning both the moved ids and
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
    let most = s.number("runnext.move_rows").unwrap_or_default().max(0.0) as usize;
    let open: BTreeSet<&str> = rows.iter().map(row_id).collect();
    moves.retain(|id, m| now - m.at < REST_S || open.contains(id.as_str()));
    let key = |p: &str| fleetd_tasks::custodyserve::project_key(d.root, Some(p)).unwrap_or_else(|| p.trim().to_owned());
    let free_of = |name: &str| (d.fill)(name, now)["free"].as_i64();
    let records_dir = s.path(d.root, "planner.front_seats_dir");
    let drain_h = s.number(fleetd_seats::relaunchqueue::FRESH_START_DRAIN_H)
        .unwrap_or(fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H);
    let lend_rules = crate::lend::parse_rules(d.root, s);
    let mut waited = Vec::new();
    let mut waited_ids = BTreeSet::new();
    // Phase 1: own-project moves go first. When `runnext.lend_projects` is active, any lending seat
    // (`custody.any_project_seats`) also takes its own project's ready rows ahead of borrowing another project's.
    let mut phase1_seats = s.words("runnext.move_seats");
    if !lend_rules.is_empty() {
        for lender in s.words(crate::lend::LENDERS_KEY) {
            if !phase1_seats.iter().any(|x| x.eq_ignore_ascii_case(&lender)) {
                phase1_seats.push(lender);
            }
        }
    }
    for name in phase1_seats {
        let Some(to) = seats.iter().find(|x| x.name == name && x.live == Some(true) && !x.no_offers) else { continue };
        if offer::seat_held_out_why(&records_dir, &name, now, drain_h).is_some() {
            continue;
        }
        let Some(project) = to.project.as_deref().map(key) else { continue };
        let sample = (d.fill)(&name, now);
        if sample["startable_unread"] == true || sample["unread"].is_string() {
            let why = sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read");
            eprintln!("planlead: no row moves to {name}: {why}");
            continue;
        }
        let free = sample["free"].as_i64().unwrap_or_default().min(to.room.unwrap_or_default());
        if sample["under"] != true || free <= 0 || lanefill::startable_now(d.root, &sample).is_ok() {
            continue;
        }
        let Ok(clear) = Clear::of(d.root, s).map(Clear::aging) else { return Look { moved: Vec::new(), waited } };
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
                && j.row.as_object().is_some_and(|row| clear.rules.refusal(&name, Some(&stance), id, row).is_none())
        };
        let judged = judge(rows, &donors, &same, &clear, &ran, &s.words("tasks.priorities"), now);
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
        let picked: Vec<Judged<'_>> = judged.into_iter().filter(fits).collect();
        let most_own = most.min(usize::try_from(free).unwrap_or(0));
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
                    eprintln!("planlead: {id} stays with {}: {why}", holder(&j.from));
                }
            }
        }
        if !done.is_empty() {
            return Look { moved: done, waited };
        }
    }
    if lend_rules.is_empty() || most == 0 {
        return Look { moved: Vec::new(), waited };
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
    for name in s.words(crate::lend::LENDERS_KEY) {
        let Some(to) = seats.iter().find(|x| x.name.eq_ignore_ascii_case(&name) && x.live == Some(true) && !x.no_offers) else { continue };
        let seat_name = to.name.clone();
        if offer::seat_held_out_why(&records_dir, &seat_name, now, drain_h).is_some() {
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
        let sample = (d.fill)(&seat_name, now);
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
        let held_startable = lanefill::startable_now(d.root, &sample).map_or(0, |v| v.len());
        let mut avail = usize::try_from(free).unwrap_or(0).saturating_sub(held_startable);
        if avail == 0 {
            continue;
        }
        let Ok(clear) = Clear::of(d.root, s).map(Clear::aging) else { return Look { moved: Vec::new(), waited } };
        let ran = |id: &str| clear.ran(seats, id);
        let stance = offer::Stance { family: to.family.clone(), pool: None, mode: Some(offer::UNREAD.to_owned()) };
        let mut done = Vec::new();
        let mut refused = 0usize;
        for rule in &lend_rules {
            if done.len() >= most || avail == 0 || refused >= REFUSALS_MAX {
                break;
            }
            if rule.project == home_project {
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
                    && j.row.as_object().is_some_and(|row| clear.rules.refusal(&seat_name, Some(&stance), id, row).is_none())
            };
            let judged = judge(rows, &donors, &same_target, &clear, &ran, &s.words("tasks.priorities"), now);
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
            let picked: Vec<Judged<'_>> = judged.into_iter().filter(fits).collect();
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
            return Look { moved: done, waited };
        }
    }
    Look { moved: Vec::new(), waited }
}
