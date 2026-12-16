//! The seat-reachability census: `fleet beacons` (gen3 `fleetd/seats/beacons.py` `Beacons`, at origin/main of 12-05).
//!
//! One process census, one roster snapshot and one registry snapshot for the fleet. For each seat in alarm scope (`roll`)
//! it judges every registered or census-found waiter (LIVE, GHOST, UNKNOWN, a terminal end), reads the seat's owed backlog
//! through duty 2's consumption census ([`fleetd_seats::backlog::Backlog`] over this duty's [`ChatRooms`]), and names its
//! verdict on the beacon ladder (covered, WAKING, BUSY, DEAF, DEAF-IN-EFFECT, RESTING, VACANT, UNPROVEN, MISROUTED). A
//! bare read signals nothing and writes nothing.
//!
//! WHERE IT LIVES. gen3 keeps it under `fleetd/seats`, but its rows, registry, roster and backlog reads are the chat duty's
//! and its CLI row (`fleet beacons`) names duty 9 (`ledger/rows.jsonl`). fleetd-chat depends on fleetd-seats, so the
//! census sits here and asks duty 2 for the seat-side facts through [`SeatSide`], which the front binds
//! ([`SeatsReads`] over [`fleetd_seats::SeatsDuty`]). The verdict ladder itself is duty 2's (`fleetd_seats::wake::beacon`).
//!
//! THE ATTENDED PASS (`--post`, and fleetd's clock over it with its re-arm nag) is [`crate::beaconpass`]'s, and the roster
//! attendance it writes is [`crate::attendance`]'s; this module is the read.
//!
//! WHAT IS NOT PORTED HERE, NAMED. Readings gen5 does not make yet arrive UNKNOWN, never as a verdict: a seat's
//! last proven turn and its hook turn record (`state.last_turn`, `state._hook_edges`), and a pane seat's process start. The
//! owed index's waiter epoch IS read: the resident wait plane stamps each arm's wall clock ([`crate::wait::WakePlane::waiter_epoch`]),
//! and a live native wait joins the registry rows' `armed` stamps as a `fresh_evidence` candidate (gen3 `beacons.py:669-679`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use fleetd_infra::duty::CliAnswer;
use fleetd_seats::backlog::{Backlog, Evidence};
use fleetd_seats::census::Sink;
use fleetd_seats::wake::beacon;
use serde_json::{json, Map, Value};

use crate::attendance::{bucket, observe, unreachable, BUCKETS};
use crate::backlog_rooms::ChatRooms;
use crate::beacons as registry;
use crate::settings::Settings;
use crate::store::{slug, ChatStore};
use crate::wait::WakePlane;
use fleetd_infra::json::truthy_opt as truthy;

/// The label the edge row is posted under (gen3 `SENDER`); the backlog never counts its own rows as owed.
pub const SENDER: &str = "beacons";

/// gen3 `USAGE`.
pub const USAGE: &str = "usage: fleet beacons [--seat S] [--json] [--post]\n  The seat-reachability census: each rostered seat's wake path (covered, WAKING, BUSY, DEAF, DEAF-IN-EFFECT,\n  RESTING, VACANT, MISROUTED, UNPROVEN). The bare read signals nothing and writes nothing; --json is a rendering\n  (fleet-wide it counts each seat's census evidence; with --seat S it prints that seat's whole).\n  --post writes each verdict onto its roster row and posts each seat's reachability edge to #seats once; by hand\n  it never types into a pane. fleetd's own pass runs it every beacons.pass_every_s and also types each live seat\n  with no beacon its re-arm, at a turn end and at most once per beacons.rearm_verify_s (rearm_pass).\n  The summary also reads CARDINALITY: a seat over beacons.surplus_factor x the fleet median beacon count is named\n  with its count and the baseline; an unreadable census reads UNKNOWN, never an all-clear.\n  Exit under --post: 0 clean, 1 the census ran and found faults, 2 the pass itself failed.";

/// Rooms of a seat's bounded census each row of a fleet-wide `--json` names; the rest are counted by reason.
pub const EVIDENCE_ROOMS_SHOWN: usize = 5;

/// A wake's answer is the turn its typed line opens; a turn opened this many seconds before the stamp is still its own.
pub const PANE_SKEW_S: f64 = 15.0;

// ---------------------------------------------------------------------------------------------------------------------
// the seat side: what duty 2 answers
// ---------------------------------------------------------------------------------------------------------------------

/// One main harness process of a seat (gen3 census `by_seat` row).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Main {
    pub pid: u64,
    pub starttime: u64,
    pub session: Option<String>,
    pub child: bool,
    pub headless: bool,
}

/// A waiter's ancestry as the census pass read it (gen3 `procs.waiter_lineage`): its start time and the main above it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lineage {
    pub starttime: u64,
    pub main: u64,
    pub main_starttime: u64,
}

/// One process census, as the beacon census reads it.
#[derive(Debug, Clone, Default)]
pub struct Procs {
    pub by_seat: BTreeMap<String, Vec<Main>>,
    /// Each seat's waiter pids the census proved by their own argv (`Census._waiter`).
    pub waiters: BTreeMap<String, Vec<u64>>,
    /// Each seat's waiters the census found but could not prove wake it or not (`Census.waiters_unproven`), with the
    /// first one's why: such a seat reads UNPROVEN, never DEAF, while no proven waiter covers it.
    pub unproven: BTreeMap<String, String>,
    pub lineage: BTreeMap<u64, Lineage>,
    pub complete: bool,
}

/// What the state rule measured of a seat (gen3 `seats.verdict(seat).facts`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeatFacts {
    /// `Some(true)` running, `Some(false)` measured gone, `None` unread.
    pub agent: Option<bool>,
    /// Its current turn is open (`facts.turn == TURN_MID`).
    pub busy: bool,
    /// Its last turn stopped on a provider failure, with the reason (`TURN_ERRORED` in `PROVIDER_FAILURE_REASONS`).
    pub turn_failure: Option<String>,
}

/// A live pid's proof (gen3 `waiters.prove` plus `waiters.wakes`): the seat it waits for, its start time, and what its
/// output reaches: a reader, proven no reader, or UNKNOWN with the reason a sink read would not answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Proof {
    pub seat: String,
    pub starttime: u64,
    pub sink: fleetd_seats::census::Sink,
}

/// The seat-side reads the census stands on. Each answers UNKNOWN where gen5 does not read it yet, never a guess.
pub trait SeatSide: Send + Sync {
    /// The same resident owns the register snapshot and the `seats.list` review door.
    fn review_duty(&self) -> Option<&fleetd_seats::SeatsDuty> { None }
    /// One process census for the whole pass; [`SeatSide::facts`] reads the same one.
    fn procs(&self) -> Procs;
    /// The seat's record (`register.get`), empty when it has none.
    fn record(&self, seat: &str) -> Map<String, Value>;
    fn facts(&self, seat: &str) -> SeatFacts;
    /// A pass-scoped facts reader that shares per-pass scratch state (settings, pane lists, held `/proc` census) across
    /// every seat of one [`Beacons::census_parted`] pass; defaults to [`Self::facts`].
    fn facts_pass(&self) -> Box<dyn FnMut(&str) -> SeatFacts + '_> {
        Box::new(|seat| self.facts(seat))
    }
    /// The fresh held `/proc` census from this pass's `census.walk`, without triggering a new walk (`None` when absent
    /// or stale): lets `rearm_pass` check `mid_turn` right after `census.walk` without re-walking `/proc`.
    fn cached_census_for(&self, _seat: &str) -> Option<Arc<fleetd_seats::census::Census>> {
        None
    }
    fn prove(&self, pid: u64) -> Option<Proof>;
    /// `prove` with the seat's live/recorded process PIDs so a waiter on the seat's own pty
    /// (`/dev/pts/*` owned by the seat's session; task/13593) reads covered while a foreign pty reads DEAF.
    fn prove_for_seat(&self, pid: u64, _seat_pids: &[i32]) -> Option<Proof> {
        self.prove(pid)
    }
    /// gen3 `registry.alive`: the row's own process runs, in the incarnation it names.
    fn alive(&self, row: &Value) -> bool;
    /// The rest word on the ladder (`wake::policy::census_rest_word`): ("", "") none, RESTING or UNPROVEN.
    fn rest(&self, seat: &str, now: f64) -> (&'static str, String);
    /// Only its pane wakes it (`harnesses.hookless`).
    fn hookless(&self, record: &Map<String, Value>) -> bool;
    /// The seat's last proven turn (`state.last_turn`), `None` unread.
    fn last_turn(&self, session: Option<&str>, now: f64) -> Option<f64>;
    /// When the live run's newest turn opened (`state._hook_edges(...)[1]`), `Err` when its hook record is unread.
    fn turn_opened(&self, session: &str, now: f64) -> Result<Option<f64>, String>;
    /// When the seat's live process started (`hookless._process_start`), `Err` with why when unread.
    fn process_start(&self, seat: &str, record: &Map<String, Value>) -> Result<f64, String>;
    /// The live run's session as a Devin-shaped seat's own store names it (gen3 beacons `live_session`'s Devin branch:
    /// `devinsessions.running` scoped to the seat's worktree and to sessions active since `since`, its process start).
    /// None for a seat with no such store: its live session is the one the process census binds to its main.
    fn store_session(&self, _record: &Map<String, Value>, _since: f64) -> Option<Result<String, String>> { None }
    /// Recorded seat whose program is gone (`Crashed`/`Gone`) -> `(state, saved, record)` for `chat.post`.
    fn down_verdict(&self, _seat: &str) -> Option<(String, Option<bool>, Map<String, Value>)> { None }
    /// Live seat verdict `(state, reason)` for `fleet chat seats` (gen3 `cli_chat_read.rs` / `listed_verdict`).
    fn seat_verdict(&self, _seat: &str) -> Result<(String, String), String> {
        Ok(("Unknown".into(), "seat verdict unbound".into()))
    }
    /// Claim holder liveness (`"live"`, `"stale"`, `"unknown"`) for `fleet chat claims` (gen3 `5c9aeff10c`:
    /// read from seat census + verdict, never an argv name walk).
    fn holder_liveness(&self, _holder: &str, _session: Option<&str>) -> String {
        "unknown".into()
    }
    /// A project's authored lead (gen3 `ops.project_lead`): Ok(None) when it names none, Err when the authority is unread.
    fn project_lead(&self, _project: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// pure pieces (gen3 module functions)
// ---------------------------------------------------------------------------------------------------------------------

fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|f| f.is_finite()) }
fn str_of<'a>(row: &'a Value, key: &str) -> Option<&'a str> { row.get(key).and_then(Value::as_str) }
fn text(v: Option<&Value>) -> Option<&str> { v.and_then(Value::as_str).filter(|s| !s.is_empty()) }
fn u64_of(row: &Value, key: &str) -> u64 { row.get(key).and_then(Value::as_u64).unwrap_or(0) }
fn arr_of<'a>(row: &'a Value, key: &str) -> &'a [Value] { row.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
fn len_of(row: &Value, key: &str) -> usize { arr_of(row, key).len() }
fn s(n: usize) -> &'static str { if n == 1 { "" } else { "s" } }

/// gen3 `_age`.
pub fn age(seconds: f64) -> String {
    let secs = seconds.max(0.0) as i64;
    if secs < 120 { format!("{secs}s") } else if secs < 7200 { format!("{}m", secs / 60) } else { format!("{:.1}h", seconds.max(0.0) / 3600.0) }
}

/// gen3 `remedy`: the DEAF remedy, in the words the stop guard and `fleet chat wait --help` use.
pub fn remedy(seat: &str) -> String { remedy_with(seat, &[], &[]) }

fn remedy_with(seat: &str, names: &[&str], recipes: &[String]) -> String {
    let cmd = fleetd_seats::wake::waiters::arm_recipe_of(names, seat, recipes);
    fleetd_seats::wake::waiters::arm_said(&cmd)
}

/// The seat's own beacon arm, the one every text that teaches it uses (fleetd-seats `beacon_arm` over `arm_names`: its
/// family's `beacons.arm_recipes` recipe, then its harness's, `--follow` added under `seats_advice.beacon_mode` burst for a
/// seat whose shipped recipe follows: fleetd-seats `burst_follows`).
/// None when the record names neither a family nor a harness: the `*` fallback is no reading of this seat's own beacon.
pub fn seat_arm(settings: &Settings, record: &Map<String, Value>, seat: &str) -> Option<fleetd_seats::wake::waiters::Arm> {
    (!fleetd_seats::recipe::arm_names(record).is_empty()).then(|| own_arm(settings, record, seat))
}

/// The arm a text that speaks to `seat` teaches it: [`seat_arm`] when its record names a family or harness, else the `*`
/// recipe (the one-shot every harness can hold), never a Claude Code Monitor for a seat no record shows streams one.
pub fn own_arm(settings: &Settings, record: &Map<String, Value>, seat: &str) -> fleetd_seats::wake::waiters::Arm {
    let names = fleetd_seats::recipe::arm_names(record);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    // The recipes as every other duty-9 reader takes them (the override, else the shipped fleet catalog's default).
    let recipes = json!(arm_recipes(settings));
    fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|key| match key {
        "beacons.arm_recipes" => Some(recipes.clone()),
        _ => settings.lookup(key),
    })
}

/// Why a live `--follow` wait does not wake a seat whose own beacon is a one-shot: the words the census, the wait door's
/// refusal and the remedy share.
pub fn follow_not_this_seats_beacon(seat: &str, arm: &str) -> String {
    format!("this seat's beacon is `{arm}`, one-shot, re-armed each wake; --follow never ends a turn on this harness, so a row for {seat} waits unread")
}

pub(crate) fn remedy_for_seat(seat: &str, fallback_harness: Option<&str>, recipes: &[String], seats: Option<&dyn SeatSide>) -> String {
    let owned = seats.map(|s| fleetd_seats::recipe::arm_names(&s.record(seat))).unwrap_or_default();
    let names: Vec<&str> = if owned.is_empty() {
        fallback_harness.into_iter().collect()
    } else {
        owned.iter().map(String::as_str).collect()
    };
    remedy_with(seat, &names, recipes)
}

/// Effective `beacons.arm_recipes`: admissible host override from `settings.json`, else the shipped fleet catalog default
/// (`shipped_fleet.json`, the same source `fleetd_seats::wake::waiters::beacon_arm` defaults from).
pub(crate) fn arm_recipes(settings: &Settings) -> Vec<String> {
    match settings
        .foreign("beacons.arm_recipes")
        .filter(|v| v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
    {
        Some(v) => v.as_array().cloned().unwrap_or_default().into_iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        None => fleetd_seats::wake::waiters::shipped_arm_recipes(),
    }
}

/// gen3 `named_row`: the row an undrained age is measured on, as a reader finds it.
pub fn named_row(row: Option<&Value>) -> String {
    let Some(row) = row.filter(|r| truthy(r.get("id"))) else { return "a row addressed to it".to_owned() };
    let shown = |k: &str| match row.get(k) {
        Some(Value::String(t)) if !t.is_empty() => t.clone(),
        Some(v) if truthy(Some(v)) => v.to_string(),
        _ => "?".to_owned(),
    };
    format!("row {} in #{} from {} at {}, addressed to it,", shown("id"), shown("room"), shown("from"), shown("ts"))
}

/// gen3 `fresh_evidence`: is any unconsumed addressed row evidence of deafness NOW, or is the backlog ledger hygiene?
pub fn fresh_evidence(owed_at: &[f64], grace: Option<f64>, last_turn: Option<f64>, armed: Option<f64>) -> (bool, Option<&'static str>) {
    if owed_at.is_empty() || grace.is_none() { return (false, None); }
    for at in owed_at {
        if last_turn.is_some_and(|t| *at > t) { return (true, Some("a row arrived after the seat's last proven turn")); }
        if armed.is_some_and(|a| *at >= a) { return (true, Some("a row was delivered since the seat's current beacon was armed")); }
    }
    (false, None)
}

fn empty_cardinality(verdict: &str, why: &str) -> Value {
    json!({"verdict": verdict, "baseline": null, "limit": null, "over": [], "why": why})
}

/// gen3 `cardinality`: the fleet-median beacon reading over `{seat: live count}`. An empty census is UNKNOWN.
pub fn cardinality(counts: &BTreeMap<String, i64>, factor: f64) -> Value {
    if counts.is_empty() { return empty_cardinality("UNKNOWN", "the beacon census did not read"); }
    let mut values: Vec<i64> = counts.values().copied().collect();
    values.sort_unstable();
    let baseline = values[(values.len() - 1) / 2].max(1);
    let limit = baseline as f64 * factor;
    let mut over: Vec<(&String, i64)> = counts.iter().filter(|(_, c)| (**c as f64) > limit).map(|(k, c)| (k, *c)).collect();
    over.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    json!({"verdict": if over.is_empty() { "ok" } else { "over" }, "baseline": baseline, "limit": limit,
           "over": over.iter().map(|(k, c)| json!([k, c])).collect::<Vec<_>>(), "why": null})
}

/// gen3 `reading`: the census's cardinality verdict over its own rows. A one-seat read is n/a; an incomplete walk UNKNOWN.
pub fn reading(rows: &[Value], complete: bool, selected: bool, factor: f64) -> Value {
    if selected { return empty_cardinality("n/a", "a one-seat read has no fleet baseline"); }
    if !complete { return empty_cardinality("UNKNOWN", "the process census is incomplete, so every count is a floor"); }
    let counts = rows.iter().map(|r| (field(r, "seat").to_owned(), len_of(r, "live") as i64)).collect();
    cardinality(&counts, factor)
}

fn g(x: f64) -> String { if x.fract() == 0.0 && x.abs() < 1e15 { format!("{}", x as i64) } else { format!("{x}") } }

/// gen3 `cardinality_line`.
pub fn cardinality_line(seat: &str, count: i64, baseline: f64, limit: f64) -> String {
    format!("BEACON CARDINALITY SEAT {seat} — {count} live beacons against a fleet baseline of {} (over the {} threshold beacons.surplus_factor sets). A persistent Monitor re-arms itself and a wake is proof it is working, so a seat that re-arms on wake builds one beacon per wake; `fleet beacons --seat {seat}` names its live set.", g(baseline), g(limit))
}

fn over_of(card: &Value) -> Vec<(String, i64)> {
    arr_of(card, "over").iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_owned(), p.get(1)?.as_i64()?))).collect()
}

fn cardinality_tail(card: Option<&Value>) -> String {
    let Some(card) = card else { return String::new() };
    match str_of(card, "verdict") {
        Some("over") => format!("; CARDINALITY OVER baseline {}: {}", g(num(card.get("baseline")).unwrap_or(0.0)),
                                over_of(card).iter().map(|(k, c)| format!("{k} {c}")).collect::<Vec<_>>().join(", ")),
        Some("UNKNOWN") => format!("; CARDINALITY UNKNOWN ({})", str_of(card, "why").unwrap_or("None")),
        _ => String::new(),
    }
}

fn rows_of<'a>(rep: &'a Map<String, Value>, key: &str) -> &'a [Value] {
    rep.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str { str_of(row, key).unwrap_or("") }

/// gen3 `summary`: the one count line, counted per verdict, never by subtraction.
pub fn summary(rep: &Map<String, Value>) -> String {
    let tail = rows_of(rep, "unrolled");
    let total = rows_of(rep, "seats").len() + tail.len();
    let counts: Vec<String> = ["covered", "WAKING", "BUSY", "DEAF", "DEAF-IN-EFFECT", "RESTING", "MISROUTED", "VACANT", "UNPROVEN"]
        .iter().map(|w| format!("{} {w}", rows_of(rep, bucket(w)).len())).collect();
    let ghosts = rows_of(rep, "ghosts").len();
    let beacons = rep.get("beacons").and_then(Value::as_u64).unwrap_or(0) as usize;
    format!("fleet beacons: {total} seat{}, {}, {} no-beacon, {ghosts} ghost waiter{}, {beacons} beacon{} ({} surplus){}",
            s(total), counts.join(", "), tail.iter().filter(|r| field(r, "verdict") == "no-beacon").count(), s(ghosts), s(beacons),
            rep.get("surplus").and_then(Value::as_u64).unwrap_or(0), cardinality_tail(rep.get("cardinality")))
}

fn push_detail(out: &mut Vec<String>, rep: &Map<String, Value>, key: &str, tag: &str, tail: &str) {
    for row in rows_of(rep, key) {
        out.push(format!("  {tag} SEAT {} — {}. {tail}", field(row, "seat"), field(row, "why")));
    }
}

fn push_remedy(out: &mut Vec<String>, rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>, spec: (&str, &str, &str, &str)) {
    let (key, tag, before, after) = spec;
    for row in rows_of(rep, key) {
        let seat = field(row, "seat");
        out.push(format!("  {tag} SEAT {seat} — {}. {before}{}{after}", field(row, "why"), remedy_for_seat(seat, str_of(row, "harness"), recipes, seats)));
    }
}

/// gen3 `detail_lines`: one sentence per seat that is not plainly covered.
pub fn detail_lines(rep: &Map<String, Value>) -> Vec<String> { detail_lines_with(rep, &[], None) }

fn detail_lines_with(rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>) -> Vec<String> {
    let mut out = Vec::new();
    push_remedy(&mut out, rep, recipes, seats, ("misrouted", "MISROUTED", "Re-arm from the top-level conversation, never a subagent: ", "."));
    for (k, tag, tail) in [
        ("waking", "WAKING", "Not DEAF: it reads DEAF only if the grace passes with no re-arm."),
        ("busy", "BUSY", "The pane is working but its beacon is not armed; re-arm it after this turn."),
        ("resting", "RESTING", "Not DEAF: it rests, so no beacon is owed until the rest ends."),
    ] {
        push_detail(&mut out, rep, k, tag, tail);
    }
    push_remedy(&mut out, rep, recipes, seats, ("deaf", "DEAF", "It must re-arm ", " to be reachable here."));
    push_detail(&mut out, rep, "deaf_in_effect", "DEAF-IN-EFFECT", "Re-arming fixes nothing: the pane itself has to take a turn.");
    for row in rows_of(rep, "seats").iter().filter(|r| truthy(r.get("undrained_hygiene"))) {
        let old = row.get("undrained_evidence").and_then(|e| e.get("oldest_row")).filter(|o| truthy(Some(o)));
        let named = if old.is_some() { named_row(old) } else { "an owed backlog".to_owned() };
        out.push(format!("  LEDGER HYGIENE SEAT {} — {named}, older than its last proven turn and its current beacon's arm: a row owed from before it last worked, not a present deafness; no wake owed.", field(row, "seat")));
    }
    for row in rows_of(rep, "vacant") {
        let live = len_of(row, "live");
        out.push(format!("  VACANT SEAT {} — its wake path is LIVE and nobody is home: {live} live beacon{} consume its rows ({}).", field(row, "seat"), s(live), field(row, "why")));
    }
    push_detail(&mut out, rep, "unproven", "UNPROVEN", "Not a clean bill: the instruments could not name its state.");
    if let Some(card) = rep.get("cardinality") {
        match str_of(card, "verdict") {
            Some("over") => {
                let (base, limit) = (num(card.get("baseline")).unwrap_or(0.0), num(card.get("limit")).unwrap_or(0.0));
                out.extend(over_of(card).into_iter().map(|(seat, count)| format!("  {}", cardinality_line(&seat, count, base, limit))));
            }
            Some("UNKNOWN") => out.push(format!("  BEACON CARDINALITY UNKNOWN — {}. Not an all-clear: no seat is proven at its baseline.", str_of(card, "why").unwrap_or("None"))),
            _ => {}
        }
    }
    out
}

/// gen3 `Beacons.render`: the screen.
pub fn render(rep: &Map<String, Value>) -> Vec<String> { render_with(rep, &[], None) }

pub(crate) fn render_with(rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>) -> Vec<String> {
    let mut lines = vec!["fleet beacons — the inbox beacon is fleet's only wake path to a seat".to_owned()];
    if !truthy(rep.get("live_probe")) { lines.push("  the process census is incomplete — nothing below is a death claim".to_owned()); }
    if let Some(partial) = text(rep.get("roster_probe")).or_else(|| text(rep.get("no_beacon_probe"))) {
        lines.push(format!("  partial read: {partial}"));
    }
    for r in rows_of(rep, "seats") {
        let (expired, dup) = (len_of(r, "expired"), u64_of(r, "duplicates"));
        lines.push(format!("  {:<22} {:<9} live {}  ghost {}  unknown {}{}{}", field(r, "seat"), field(r, "verdict"), len_of(r, "live"),
                           len_of(r, "ghosts"), len_of(r, "unknown"),
                           if expired > 0 { format!("  expired {expired}") } else { String::new() },
                           if dup > 0 { format!("   (+{dup} surplus)") } else { String::new() }));
    }
    for r in rows_of(rep, "unrolled").iter().filter(|r| field(r, "verdict") == "RESTING") {
        lines.push(format!("  {:<22} {:<9} {}", field(r, "seat"), field(r, "verdict"), field(r, "why")));
    }
    lines.extend(if recipes.is_empty() && seats.is_none() { detail_lines(rep) } else { detail_lines_with(rep, recipes, seats) });
    lines.push(format!("  {}", summary(rep)));
    lines
}

/// gen3 `compact`: the fleet-wide `--json` rendering, each row's census evidence as counts.
pub fn compact(rep: &Map<String, Value>) -> Map<String, Value> {
    let row_of = |row: &Value| -> Value {
        let Some(ev) = row.get("undrained_evidence").and_then(Value::as_object) else { return row.clone() };
        let bounded = ev.get("bounded").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
        for outcome in bounded.values() {
            let key = match outcome.as_array() {
                Some(parts) => parts.iter().filter(|p| truthy(Some(p))).map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned)).collect::<Vec<_>>().join(": "),
                None => outcome.as_str().map_or_else(|| outcome.to_string(), str::to_owned),
            };
            *reasons.entry(key).or_default() += 1;
        }
        let mut small = ev.clone();
        small.insert("scanned".into(), json!(ev.get("scanned").and_then(Value::as_array).map_or(0, Vec::len)));
        small.insert("bounded".into(), json!({"rooms": bounded.len(), "by_reason": reasons,
                                               "first": bounded.keys().take(EVIDENCE_ROOMS_SHOWN).collect::<Vec<_>>()}));
        with(row, json!({"undrained_evidence": Value::Object(small)}))
    };
    let mut out: Map<String, Value> = rep.iter().map(|(k, v)| (k.clone(), match v {
        Value::Array(rows) => Value::Array(rows.iter().map(row_of).collect()),
        other => other.clone(),
    })).collect();
    out.insert("evidence".into(), json!("counts per seat; `fleet beacons --seat S --json` prints one seat's whole census evidence"));
    out
}

/// gen3 `roll`: alarm scope, not roster scope — a beat, own-right attendance, a registered wake, a running main or a
/// census waiter. -> (names, {seat: last seen}, {casefolded standing}).
pub fn roll(rows: &Map<String, Value>, last_seen: impl Fn(&str, &Value) -> Option<f64>, registered: &BTreeSet<String>, procs: &Procs,
            quiet_s: f64, attend_grace_s: f64, now: f64) -> (Vec<String>, BTreeMap<String, Option<f64>>, BTreeSet<String>) {
    let (mut names, mut seen, mut standing) = (BTreeMap::<String, String>::new(), BTreeMap::new(), BTreeSet::new());
    let by_key: BTreeMap<String, &String> = rows.keys().filter(|n| registry::valid_name(n)).map(|n| (n.to_lowercase(), n)).collect();
    for (name, row) in rows {
        if !registry::valid_name(name) { continue; }
        let key = name.to_lowercase();
        let stamp = last_seen(name, row).filter(|t| t.is_finite());
        seen.insert(name.clone(), stamp);
        if stamp.is_some_and(|t| now - t < quiet_s) || registered.contains(&key) { standing.insert(key.clone()); }
        let grace = row.get("attendance").and_then(Value::as_object).is_some_and(|att| {
            ["covered", "standing"].iter().any(|k| num(att.get(*k)).is_some_and(|at| at > 0.0 && now - at < attend_grace_s))
        });
        if standing.contains(&key) || grace { names.insert(key, name.clone()); }
    }
    for key in registered {
        names.entry(key.clone()).or_insert_with(|| by_key.get(key).map_or_else(|| key.clone(), |n| (*n).clone()));
    }
    let mut admit = |key: &str| {
        let k = key.to_lowercase();
        if let Some(name) = by_key.get(&k) { names.entry(k).or_insert_with(|| (*name).clone()); }
    };
    for (key, mains) in &procs.by_seat {
        if mains.iter().any(|m| !m.child && !m.headless) { admit(key); }
    }
    for key in procs.waiters.keys() { admit(key); }
    let mut out: Vec<String> = names.into_values().collect();
    out.sort();
    (out, seen, standing)
}

/// gen3 `pane_reach`: (verdict, why, unread) for a seat only its pane wakes. `typed` is the pane waker's ledger of typed
/// rows (`panewake.typed_rows_checked`), `since` its live run's start, `bound` `beacons.pane_answer_s`.
#[allow(clippy::too_many_arguments)]
pub fn pane_reach(typed: Result<Map<String, Value>, String>, agent: Option<bool>, now: f64, bound: f64, session: Option<&str>,
                  since: Option<f64>, session_why: Option<&str>, opened: impl FnOnce(&str) -> Result<Option<f64>, String>,
                  answered: impl FnOnce(&str) -> bool)
                  -> (String, String, Option<Value>) {
    if agent == Some(false) {
        return ("DEAF".into(), "no live agent of this seat, so a line typed into its pane reaches nobody".into(), None);
    }
    let rows = match typed {
        Ok(rows) => rows,
        Err(why) => return ("UNPROVEN".into(), why.clone(), Some(json!({"wake": null, "at": null, "why": why}))),
    };
    let last = rows.iter().filter_map(|(rid, at)| num(Some(at)).map(|at| (at, rid.clone())))
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
    let Some((last, wake)) = last else {
        return ("covered".into(), "only its pane wakes it, and no wake typed into it is outstanding".into(), None);
    };
    if since.is_some_and(|t| t > last) {
        return ("covered".into(), format!("only its pane wakes it, and its live run started after the last wake (row {wake})"), None);
    }
    if now - last < bound {
        return ("covered".into(), format!("only its pane wakes it; the wake typed {} ago (row {wake}) has {} left to be answered",
                                          age(now - last), age(bound - (now - last))), None);
    }
    // The session is asked first: when its hook record answers the wake (a turn opened after it), no room is read at all.
    let (word, why, owed) = match session.filter(|s| !s.is_empty()) {
        Some(session) => match opened(session) {
            Err(ewhy) => (
                "UNPROVEN".to_owned(),
                format!("the wake typed {} ago (row {wake}) is past the bound and its live run's hook record is unread: {ewhy}", age(now - last)),
                Some(json!({"wake": wake, "at": last, "why": ewhy})),
            ),
            Ok(Some(at)) if at >= last - PANE_SKEW_S => {
                return ("covered".into(),
                        format!("only its pane wakes it, and its live run opened a turn {} after the wake (row {wake})", age((at - last).max(0.0))), None);
            }
            Ok(_) => (
                "DEAF".to_owned(),
                format!("a wake typed into its pane {} ago (row {wake}) opened no turn of its live run within beacons.pane_answer_s ({}s)",
                        age(now - last), bound as i64),
                None,
            ),
        },
        None => {
            let why = session_why.unwrap_or("no session of its live run is named").to_owned();
            (
                "UNPROVEN".to_owned(),
                format!("the wake typed {} ago (row {wake}) is past the bound and its answer is unread: {why}", age(now - last)),
                Some(json!({"wake": wake, "at": last, "why": why})),
            )
        }
    };
    // Only a wake that would otherwise read UNPROVEN or DEAF asks the rooms: a seat's own room row naming the wake
    // (reply_to, an ack, or a sealed verdict tag's `re=`), read through the incremental owed index, clears the ask
    // (task/13914: a seat was raised PANE REACH UNREAD for wake b19f1649c528 it had answered 32 minutes before). A
    // room answer never turns a seat whose pane instrument PROVED DEAF (hook record read, no turn opened after the
    // wake) into covered; it only answers UNPROVEN (codex HOLD on 69, 04:23Z). A covered session never reads a room
    // (the front's read rate is a P1).
    if answered(&wake) {
        if word == "DEAF" {
            return (word, why, None);
        }
        return ("covered".into(), format!("only its pane wakes it, and it answered the wake typed {} ago (row {wake}) in a room", age(now - last)), None);
    }
    (word, why, owed)
}

/// The census evidence as gen3's `Backlog.read` dict carries it.
pub fn evidence_json(e: &Evidence) -> Value {
    json!({
        "oldest": e.oldest.as_ref().map(|(r, i)| json!([r, i])), "oldest_at": e.oldest_at,
        "oldest_row": e.oldest_row, "newest_row": e.newest_row, "owed_at": e.owed_at, "scanned": e.scanned,
        "seen": e.seen.iter().map(|(r, i)| json!([r, i])).collect::<Vec<_>>(),
        "bounded": e.bounded.iter().map(|(room, (o, d))| (room.clone(), json!([o, d]))).collect::<Map<_, _>>(),
        "estate": [e.estate.0, e.estate.1], "basis": e.basis, "unfolded": {"rooms": e.unfolded.0, "complete": e.unfolded.1},
    })
}

/// gen3 `_descends`: the census read this waiter incarnation's ancestry, and it reaches one of the seat's current mains.
fn descends(lineage: Option<&Lineage>, starttime: u64, incarnations: &BTreeSet<(u64, u64)>) -> bool {
    lineage.is_some_and(|l| l.starttime == starttime && l.main > 0 && incarnations.contains(&(l.main, l.main_starttime)))
}

fn with(row: &Value, fields: Value) -> Value {
    let mut out = row.as_object().cloned().unwrap_or_default();
    if let Value::Object(more) = fields { out.extend(more); }
    Value::Object(out)
}

fn classify_beacon(dst: &mut Vec<Value>, beacons: &mut Vec<Value>, row: &Value, fields: Value) {
    let item = with(row, fields);
    dst.push(item.clone());
    beacons.push(item);
}

// ---------------------------------------------------------------------------------------------------------------------
// the census
// ---------------------------------------------------------------------------------------------------------------------

/// The census over one chat store: one [`Backlog`] for the whole duty (gen3 `verbs.beacon_backlog`, so a verb's read and
/// a pass's share one warm cache).
pub struct Beacons {
    pub(crate) store: ChatStore,
    pub(crate) settings: Settings,
    pub(crate) seats: Arc<dyn SeatSide>,
    backlog: Backlog<ChatRooms>,
    pub(crate) proc_root: PathBuf,
    pub(crate) plane: Option<Arc<WakePlane>>,
    /// What the attended pass's pane waker holds between passes (gen3 `_panewake_seen` and the waker's cooldowns).
    pub(crate) pane: Mutex<crate::beaconpass::PaneHeld>,
}

impl Beacons {
    /// A census over `store` (keys and registry under its global dir), duty 2's reads through `seats`, and the /proc it
    /// proves registry pids in.
    pub fn new(store: ChatStore, settings: Settings, seats: Arc<dyn SeatSide>, proc_root: &Path) -> Self {
        let backlog = Backlog::new(ChatRooms::new(store.clone(), settings.clone()), &[SENDER]);
        Beacons { store, settings, seats, backlog, proc_root: proc_root.to_path_buf(), plane: None, pane: Mutex::default() }
    }

    pub(crate) fn seats(&self) -> &Arc<dyn SeatSide> { &self.seats }

    pub(crate) fn set_settings(&mut self, store: ChatStore, settings: Settings) {
        self.backlog = Backlog::new(ChatRooms::new(store.clone(), settings.clone()), &[SENDER]);
        (self.store, self.settings) = (store, settings);
    }

    /// The resident's own wait plane: a seat with a wait parked here has a live wake path (gen3 `owedindex.live_waiter`).
    pub fn with_plane(mut self, plane: Arc<WakePlane>) -> Self { self.plane = Some(plane); self }

    /// gen3 `Beacons.snapshot`: {seat key: rows}, newest first, and why the read is partial. Only the rows a reader needs
    /// (`registry.select`), and with `selected` only those seats'.
    pub fn snapshot(&self, selected: Option<&[String]>, now: f64) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
        let where_ = registry::registry_dir(&self.store.global_dir);
        let keys: Option<BTreeSet<String>> = selected.map(|s| s.iter().map(|x| registry::registry_key(x)).collect());
        let one = keys.as_ref().filter(|k| k.len() == 1).and_then(|k| k.iter().next().cloned());
        let Ok((kept, _dropped)) = registry::select(&where_, one.as_deref(), now, &self.proc_root, &self.settings) else {
            return (BTreeMap::new(), Some("beacon registry could not be listed".to_owned()));
        };
        let (mut rows, mut blind) = (BTreeMap::<String, Vec<Value>>::new(), None);
        for row in kept {
            let key = row.stem.to_lowercase();
            if !registry::valid_name(&row.stem) || keys.as_ref().is_some_and(|k| !k.contains(&key)) { continue; }
            let body = match fleetd_infra::fs::read_regular(&where_.join(&row.name)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // pruned between the listing and the read
                Err(_) => None,
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object),
            }
            .unwrap_or_else(|| {
                blind = Some("beacon registry contains an unreadable row".to_owned());
                json!({"unreadable": true})
            });
            rows.entry(key).or_default().push(with(&body, json!({"pid": row.pid, "seat": row.stem})));
        }
        (rows, blind)
    }

    /// gen3 `Beacons.census`: the whole reading now, `selected` naming one or more seats (else the alarm scope).
    pub fn census(&self, selected: Option<&[String]>) -> Map<String, Value> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        self.census_at(selected, now)
    }

    /// The census as of `now` (gen3 `census` reads `time.time()` once at its start; a replay names its own).
    pub fn census_at(&self, selected: Option<&[String]>, now: f64) -> Map<String, Value> {
        self.census_parted(selected, now, &mut crate::beaconpass::Parts::default())
    }

    /// [Beacons::census_at], each of its parts charged to `parts` (`census.registry`, `census.roster`, `census.walk`,
    /// and per seat `census.backlog` and `census.facts`): the attended pass's cost by part.
    pub fn census_parted(&self, selected: Option<&[String]>, now: f64, parts: &mut crate::beaconpass::Parts) -> Map<String, Value> {
        let (registered, reg_why) = parts.time("census.registry", || self.snapshot(selected, now));
        let (known, roster_failed) = parts.time("census.roster", || crate::roster::roster_checked(&self.store));
        let procs = parts.time("census.walk", || self.seats.procs());
        let registered_keys: BTreeSet<String> = registered.keys().cloned().collect();
        let (admitted, seen, standing) = parts.time("census.roll", || {
            roll(&known, |name, row| crate::roster::last_seen(&self.store, name, row.as_object()), &registered_keys, &procs,
                 self.settings.number("chat.roster_quiet_s"), self.settings.number("beacons.attend_grace_s"), now)
        });
        let names: Vec<String> = selected.map_or(admitted, <[String]>::to_vec);
        let complete = procs.complete;
        let mut result: Map<String, Value> = BUCKETS.iter().map(|(_, b)| ((*b).to_owned(), json!([])))
            .chain([
                ("seats", json!([])), ("unrolled", json!([])), ("no_beacon_probe", json!(reg_why)),
                ("roster_probe", if roster_failed { json!("roster UNKNOWN") } else { Value::Null }),
                ("live_probe", json!(complete)), ("agent_probe", json!(complete)), ("ghosts", json!([])),
                ("beacons", json!(0)), ("surplus", json!(0)), ("unreachable", json!([])), ("basic", json!(true)),
            ].into_iter().map(|(k, v)| (k.to_owned(), v)))
            .collect();
        let grace = self.settings.number("beacons.undrained_s");
        let (mut all_ghosts, mut beacon_total, mut surplus) = (Vec::new(), 0usize, 0usize);
        let _rooms_pass = self.backlog.rooms().begin_pass();
        let mut seat_facts = self.seats.facts_pass();
        for seat in &names {
            let row = self.seat_row(seat, &registered, &known, &procs, reg_why.as_deref(), &seen, &standing, grace, now, parts, &mut *seat_facts);
            all_ghosts.extend_from_slice(arr_of(&row, "ghosts"));
            beacon_total += len_of(&row, "beacons");
            surplus += u64_of(&row, "duplicates") as usize;
            let word = field(&row, "verdict").to_owned();
            push(&mut result, bucket(&word), row.clone());
            if unreachable(&row) { push(&mut result, "unreachable", row.clone()); }
            push(&mut result, "seats", row);
        }
        result.insert("ghosts".into(), Value::Array(all_ghosts));
        result.insert("beacons".into(), json!(beacon_total));
        result.insert("surplus".into(), json!(surplus));
        if selected.is_none() {
            let rolled: BTreeSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
            let mut tail: Vec<&String> = known.keys().filter(|n| !rolled.contains(&n.to_lowercase())).collect();
            tail.sort();
            result.insert("unrolled".into(), Value::Array(tail.into_iter().map(|name| json!({
                "seat": name, "verdict": "no-beacon", "why": "absent; no own-right attendance or registered wake",
                "seen": seen.get(name).copied().flatten(), "standing": false})).collect()));
        }
        let card = reading(rows_of(&result, "seats"), complete, selected.is_some(), self.settings.number("beacons.surplus_factor"));
        result.insert("cardinality".into(), card);
        result
    }

    /// One seat's census row (gen3 `census`'s loop body).
    #[allow(clippy::too_many_arguments)]
    fn seat_row(&self, seat: &str, registered: &BTreeMap<String, Vec<Value>>, known: &Map<String, Value>, procs: &Procs,
                reg_why: Option<&str>, seen: &BTreeMap<String, Option<f64>>, standing: &BTreeSet<String>, grace: f64, now: f64,
                parts: &mut crate::beaconpass::Parts, seat_facts: &mut dyn FnMut(&str) -> SeatFacts) -> Value {
        let folded = seat.to_lowercase();
        let record = self.seats.record(seat);
        let mains: Vec<&Main> = procs.by_seat.iter().filter(|(k, _)| k.to_lowercase() == folded)
            .flat_map(|(_, rs)| rs.iter()).filter(|m| !m.child && !m.headless).collect();
        let sessions: BTreeSet<Option<&str>> = mains.iter().map(|m| m.session.as_deref()).collect();
        let roster_row = crate::roster::seat_row(seat, known).cloned().unwrap_or_default();
        // A WAITER IS BOUND IN THE ID SPACE ITS ROW WAS WRITTEN IN (gen3 11-18): the main's own session, else the
        // record's or the roster row's.
        let session: Option<String> = if mains.is_empty() {
            text(record.get("session")).or_else(|| text(roster_row.get("session"))).map(str::to_owned)
        } else if sessions.len() == 1 {
            sessions.iter().next().copied().flatten().map(str::to_owned)
        } else { None };
        let bound: BTreeSet<String> = session.iter().filter(|s| !s.is_empty()).cloned().collect();
        let canonical = roster_row.get("session").and_then(Value::as_str).map(str::to_owned);
        let incarnations: BTreeSet<(u64, u64)> = mains.iter().map(|m| (m.pid, m.starttime)).collect();
        let facts = parts.time("census.facts", || seat_facts(seat));
        let agent = facts.agent;
        let (mut beacons, mut live, mut unknown, mut expired, mut nonwaking, mut ghosts, mut terminal) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // A seat whose own beacon is a one-shot (its harness takes a turn when a background task ENDS: agy, pi) is not
        // covered by a live `--follow` wait, which never ends (12-15: an agy and a pi seat armed one from Claude-shaped
        // words and took no turn on rows addressed to them). Such a wait is a beacon that cannot wake it.
        let one_shot = seat_arm(&self.settings, &record, seat).filter(|arm| !arm.warm).map(|arm| arm.command);
        let follow_why = one_shot.as_deref().map(|cmd| follow_not_this_seats_beacon(seat, cmd));
        let mut follow_held = false;
        let mut rows: Vec<Value> = registered.get(&folded).cloned().unwrap_or_default();
        let pids: BTreeSet<u64> = rows.iter().filter_map(|r| r.get("pid").and_then(Value::as_u64)).collect();
        // Census-found waiters with no registry row: re-proved below, never given an invented producer origin.
        for (key, waits) in &procs.waiters {
            if key.to_lowercase() == folded {
                rows.extend(waits.iter().filter(|p| !pids.contains(p)).map(|pid| json!({"pid": pid, "seat": seat, "unregistered": true})));
            }
        }
        let mut seat_pids: Vec<i32> = mains.iter().filter_map(|m| i32::try_from(m.pid).ok()).collect();
        if let Some(rec_pid) = record.get("pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()) {
            if !seat_pids.contains(&rec_pid) { seat_pids.push(rec_pid); }
        }
        for row in rows {
            if str_of(&row, "phase").is_some_and(|p| registry::NOT_WAITING.contains(&p)) { continue; }
            let pid = u64_of(&row, "pid");
            if row.get("ended").is_none_or(Value::is_null) && self.seats.alive(&row) {
                let proof = parts.time("census.prove", || self.seats.prove_for_seat(pid, &seat_pids));
                let unregistered = truthy(row.get("unregistered"));
                let row = match &proof {
                    Some(p) if unregistered => with(&row, json!({"starttime": p.starttime})),
                    _ => row,
                };
                let (row_session, starttime, lineage) = (text(row.get("session")), row.get("starttime").and_then(Value::as_u64), procs.lineage.get(&pid));
                match &proof {
                    Some(p) if p.seat.to_lowercase() == folded && !truthy(row.get("unreadable")) => {
                        if starttime.is_some_and(|t| t != p.starttime) {
                            classify_beacon(&mut unknown, &mut beacons, &row, json!({"state": "UNKNOWN", "why": "waiter incarnation changed during proof"}));
                        } else if !unregistered && ((bound.is_empty() && canonical.is_none()) || row_session.is_none()) {
                            classify_beacon(&mut unknown, &mut beacons, &row, json!({"state": "UNKNOWN", "why": "waiter/session binding UNKNOWN"}));
                        } else if ((unregistered && agent != Some(false))
                            || row_session.is_some_and(|s| !bound.contains(s) && canonical.as_deref() == Some(s)))
                            && !descends(lineage, p.starttime, &incarnations)
                        {
                            if lineage.map(|l| l.starttime) != Some(p.starttime) {
                                classify_beacon(&mut unknown, &mut beacons, &row, json!({"state": "UNKNOWN", "why": "waiter lineage to the seat's current main UNKNOWN"}));
                            } else {
                                classify_beacon(&mut ghosts, &mut beacons, &row, json!({"state": "GHOST", "why": "no current main of the seat started this waiter"}));
                            }
                        } else if row_session.is_some_and(|s| !bound.contains(s) && canonical.as_deref() != Some(s)) {
                            classify_beacon(&mut ghosts, &mut beacons, &row, json!({"state": "GHOST", "why": "waiter session differs from the seat's bound session"}));
                        } else {
                            match &p.sink {
                                // registry.proven_wake with the proof just read: alive, this seat's, this incarnation,
                                // its output reaching a reader.
                                Sink::Wakes if follow_why.is_some() && row.get("waiter").and_then(|w| w.get("follow")).and_then(Value::as_bool) == Some(true) => {
                                    follow_held = true;
                                    classify_beacon(&mut nonwaking, &mut beacons, &row, json!({"state": "LIVE", "sink": "FOLLOW", "why": follow_why}));
                                }
                                Sink::Wakes => classify_beacon(&mut live, &mut beacons, &row, json!({"state": "LIVE"})),
                                Sink::Unknown(why) => classify_beacon(&mut unknown, &mut beacons, &row, json!({"state": "UNKNOWN", "why": format!("waiter wake sink UNKNOWN: {why}")})),
                                Sink::Deaf => classify_beacon(&mut nonwaking, &mut beacons, &row, json!({"state": "LIVE", "sink": "REFUTES", "why": "stdout has no proven wake recipient"})),
                            }
                        }
                    }
                    _ => classify_beacon(&mut unknown, &mut beacons, &row, json!({"state": "UNKNOWN", "why": "waiter identity or shape UNKNOWN"})),
                }
            } else {
                let item = registry::terminal_state(&row, now, &self.settings);
                if let Some(past) = item.get("rearm_age").filter(|v| !v.is_null()).cloned() {
                    expired.push(with(&item, json!({"lease_past": past})));
                }
                terminal.push(item);
            }
        }
        // The resident's own wait plane names no pid, so it covers the seat only when no listed waiter already does, and
        // only while its scans can read every room they look at: a wait parked over a room its scan cannot read past is
        // parked, not a wake path, and reads `nonwaking` (12-09: fleet-rebuild-neon's wait sat parked here, this census said
        // `covered`, and two rows addressed to it never rang).
        // Every wait of a seat, a proven pid waiter's included, is parked on this plane, so a blind room blinds them all.
        let blind = self.plane.as_ref().filter(|p| p.parked(seat)).map(|p| p.blind(seat)).unwrap_or_default();
        let blind_why = format!("its wait is parked on fleetd, and the scan cannot read past its position in {}: a row addressed to it there never rings", blind.join(", "));
        // `native` names a live wait armed through this resident (gen3 `owedindex.live_waiter`), which also carries the
        // seat's waiter-epoch candidate below even when a registry row already covers it.
        let native = self.plane.as_ref().is_some_and(|p| p.parked(seat));
        if live.is_empty() && native {
            let item = json!({"pid": null, "seat": seat, "state": "LIVE", "source": "fleetd", "origin": null});
            live.push(item.clone());
            beacons.push(item);
        }
        if !blind.is_empty() {
            for item in std::mem::take(&mut live) {
                let blinded = with(&item, json!({"sink": "BLIND", "rooms": blind, "why": blind_why}));
                if let Some(b) = beacons.iter_mut().find(|b| **b == item) { *b = blinded.clone(); }
                nonwaking.push(blinded);
            }
        }
        let mut waits: Vec<String> = Vec::new();
        for sid in live.iter().chain(&nonwaking).chain(&ghosts).filter_map(|b| text(b.get("session"))) {
            if !waits.iter().any(|w| w == sid) { waits.push(sid.to_owned()); }
        }
        let mut also: Vec<String> = waits.clone();
        also.extend([text(record.get("session")), text(roster_row.get("session"))].into_iter().flatten().map(str::to_owned));
        let asked = session.clone().or_else(|| waits.first().cloned());
        let scope = crate::deliverable::seat_scope(&self.store, seat, now as i64);
        let also_refs: Vec<&str> = also.iter().map(String::as_str).collect();
        let read = parts.time("census.backlog", || self.backlog.read(seat, asked.as_deref(), &scope, now, &also_refs));
        let evidence = evidence_json(&read.evidence);
        let origins: Vec<Value> = live.iter().map(|b| b.get("origin").cloned().unwrap_or(Value::Null)).collect();
        // EVIDENCE FROM NOW (11-15): an unconsumed backlog is a present-tense alarm only when a row is newer than the
        // seat's last proven turn or arrived since its current beacon was armed.
        // The candidates gen3 `beacons.py:669-676` reduces: every live registry row's `armed`, plus -- when the seat has a
        // live wait the resident armed itself (`native`, gen3 `owedindex.live_waiter`) -- that wait's own arm epoch
        // (`index.waiter_epoch`). The resident's epoch is a wall-clock stamp on the owed row's own `ts` basis, so it can
        // sit beside the registry arms; the plane's `arm_seq` counter never can, and stays the identity token only.
        let mut arm_candidates: Vec<f64> = live.iter().filter_map(|b| num(b.get("armed"))).collect();
        if native {
            if let Some(at) = self.plane.as_ref().and_then(|p| p.waiter_epoch(seat)) {
                arm_candidates.push(at);
            }
        }
        let armed = arm_candidates.iter().copied().reduce(f64::min);
        let turn_at = self.seats.last_turn(asked.as_deref(), now);
        let owed_at = &read.evidence.owed_at;
        let (fresh, _) = fresh_evidence(owed_at, Some(grace), turn_at, armed);
        let waited = if read.why.is_none() { read.waited } else { None };
        let inputs = beacon::Inputs {
            live: !live.is_empty(), unknown: unknown.len(), blind: !procs.complete, agent,
            agent_why: if agent == Some(true) { "a seat is home" } else { "no live agent of this seat" }.to_owned(),
            expired: !expired.is_empty(), sidechain: !live.is_empty() && origins.iter().all(|o| o.as_str() == Some("subagent")),
            busy: facts.busy.then(|| "its current turn is open".to_owned()), waited: waited.map(|w| w as i64),
            grace: Some(grace as i64), oldest: Some(named_row(read.evidence.oldest_row.as_ref())),
            nonwaking: !nonwaking.is_empty(), expired_why: registry::terminal_reason(&expired), terminal_why: registry::terminal_reason(&terminal),
        };
        let (mut word, mut why) = beacon::verdict(&inputs, fresh);
        if follow_held && word == "DEAF" {
            if let Some(follow_why) = &follow_why {
                why = format!("its live --follow wait cannot wake it: {follow_why}");
            }
        }
        // A SEAT ONLY ITS PANE WAKES is judged by its pane, never by a wait (ruling 11-25).
        let pane = agent.is_some() && self.seats.hookless(&record);
        let mut pane_unread = Value::Null;
        if pane && procs.complete {
            let census_session = if mains.is_empty() { None } else { session.as_deref() };
            // gen3 `live_session`: the session of the seat's ONE live process, and when that process started.
            let (psession, since, pwhy) = match self.seats.process_start(seat, &record) {
                Err(why) => (None, None, Some(why)),
                Ok(since) => match (self.seats.store_session(&record, since), census_session) {
                    (Some(Ok(sid)), _) => (Some(sid), Some(since), None),
                    (Some(Err(why)), _) => (None, Some(since), Some(why)),
                    (None, Some(sid)) => (Some(sid.to_owned()), Some(since), None),
                    (None, None) => (None, Some(since), Some("no session of its live process is named".to_owned())),
                },
            };
            let store = &self.store;
            let (w, y, unread) = pane_reach(self.typed_rows(seat), agent, now, self.settings.number("beacons.pane_answer_s"),
                                            psession.as_deref(), since, pwhy.as_deref(), |sid| self.seats.turn_opened(sid, now),
                                            |wake| crate::owedindex::answered(store, seat, wake));
            (word, why) = (w, y);
            pane_unread = unread.unwrap_or(Value::Null);
        }
        if live.is_empty() {
            if let Some(failure) = &facts.turn_failure { why = format!("{why}; {failure}"); }
        }
        let (rest_word, rest_why) = self.seats.rest(seat, now);
        if !rest_word.is_empty() { (word, why) = (rest_word.to_owned(), rest_why); }
        if let (Some(reg_why), true, false) = (reg_why, live.is_empty(), pane) {
            (word, why) = ("UNPROVEN".to_owned(), reg_why.to_owned());
        }
        // A waiter the census saw but could not prove is not an absence: with no proven waiter live, the seat is
        // UNPROVEN, never DEAF (fleetd-seats gather's listener reads the same census field the same way).
        if word == "DEAF" && live.is_empty() && !pane {
            if let Some(uwhy) = procs.unproven.iter().find(|(key, _)| key.to_lowercase() == folded).map(|(_, w)| w) {
                (word, why) = ("UNPROVEN".to_owned(), uwhy.clone());
            }
        }
        let owed = !owed_at.is_empty();
        let row = json!({
            "seat": seat, "verdict": word, "why": why, "agent": agent, "live": live, "beacons": beacons,
            "seen": seen.get(seat).copied().flatten(), "standing": standing.contains(&folded),
            "unknown": unknown, "ghosts": ghosts, "nonwaking": nonwaking, "expired": expired, "terminal": terminal,
            "duplicates": live.len().saturating_sub(1), "waited": read.waited, "undrained_unreadable": read.why,
            "undrained_evidence": evidence, "undrained_fresh": fresh, "undrained_hygiene": owed && !fresh,
            "owners": origins, "unattributed": origins.iter().filter(|o| !matches!(o.as_str(), Some("main" | "subagent"))).count(),
            "unlistable": !procs.complete, "pause": null, "rearm": null, "pane_woken": pane, "pane_unread": pane_unread,
        });
        observe(row, roster_row.get("attendance"))
    }

    /// gen3 `panewake.typed_rows_checked`: {row id: stamp} this seat's pane was typed for; an absent ledger is a reading.
    fn typed_rows(&self, seat: &str) -> Result<Map<String, Value>, String> {
        let path = self.store.chat_dir.join("state").join("panewake").join(format!("{}.json", slug(seat)));
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("its pane-wake ledger {} did not read ({e})", path.display())),
        };
        serde_json::from_slice::<Value>(&bytes).ok().and_then(|d| d.get("rows").and_then(Value::as_object).cloned())
            .ok_or_else(|| format!("its pane-wake ledger {} holds no rows map", path.display()))
    }

    /// gen3 `Beacons.serve`: `fleet beacons [--seat S] [--json] [--post]`.
    pub fn serve(&self, args: &[String]) -> CliAnswer {
        let (mut seat, mut as_json, mut post, mut it) = (None, false, false, args.iter());
        let usage = || CliAnswer::refuse(2, USAGE.to_owned());
        while let Some(word) = it.next() {
            match word.as_str() {
                "--json" => as_json = true,
                "--post" => post = true,
                "--seat" => match it.next() {
                    Some(value) if seat.is_none() => seat = Some(value.clone()),
                    _ => return usage(),
                },
                other => match other.strip_prefix("--seat=") {
                    Some(value) if seat.is_none() => seat = Some(value.to_owned()),
                    _ => return usage(),
                },
            }
        }
        if seat.as_deref().is_some_and(|s| !registry::valid_name(s)) { return usage(); }
        let selected: Option<Vec<String>> = seat.map(|s| vec![s]);
        if post { return self.post_answer(selected.as_deref(), as_json, None); }
        let rep = self.census(selected.as_deref());
        let lines = if as_json {
            let shown = if selected.is_some() { rep } else { compact(&rep) };
            serde_json::to_string_pretty(&Value::Object(shown)).unwrap_or_default().lines().map(str::to_owned).collect()
        } else {
            render_with(&rep, &arm_recipes(&self.settings), Some(self.seats.as_ref()))
        };
        CliAnswer::out(0, lines)
    }
}

fn push(rep: &mut Map<String, Value>, key: &str, row: Value) {
    if let Some(Value::Array(rows)) = rep.get_mut(key) { rows.push(row); }
}

// ---------------------------------------------------------------------------------------------------------------------
// duty 2's answers, bound over the seats duty
// ---------------------------------------------------------------------------------------------------------------------

const DOWN_VERDICT_CENSUS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

struct HeldCensus {
    at: std::time::Instant,
    vendored: BTreeSet<String>,
    census: Arc<fleetd_seats::census::Census>,
}

/// [`SeatSide`] over duty 2: its process census, register, state facts, waiter proof and rest record.
pub struct SeatsReads {
    seats: Arc<fleetd_seats::SeatsDuty>,
    global_dir: PathBuf,
    state_root: PathBuf,
    proc: fleetd_seats::census::RealProc,
    held: Mutex<Option<HeldCensus>>,
}

impl SeatsReads {
    pub fn new(seats: Arc<fleetd_seats::SeatsDuty>, global_dir: &Path, state_root: &Path, proc_root: &Path) -> Self {
        let proc = fleetd_seats::census::RealProc { root: proc_root.to_path_buf() };
        SeatsReads { seats, global_dir: global_dir.to_path_buf(), state_root: state_root.to_path_buf(), proc, held: Mutex::new(None) }
    }

    fn lock_held(&self) -> MutexGuard<'_, Option<HeldCensus>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self) -> fleetd_seats::record::Register {
        fleetd_seats::record::Register::new(self.state_root.join("seats"), self.global_dir.join("seats")).with_global_dir(self.global_dir.clone())
    }

    fn held_pids_gone(proc: &fleetd_seats::census::RealProc, census: &fleetd_seats::census::Census, seat: &str) -> bool {
        use fleetd_seats::census::ProcFs;
        let Some(pids) = census.by_seat.get(seat).filter(|p| !p.is_empty()) else { return false };
        // O(1) stat per held PID so a freshly dead seat refreshes immediately instead of waiting out the cache TTL.
        !pids.iter().any(|&pid| {
            let expected_start = census.rows.iter().find(|r| r.pid == pid).map(|r| r.starttime);
            match proc.stat(pid) {
                Ok(Some(st)) => expected_start.is_none_or(|s| st.starttime == s),
                Ok(None) => false,
                Err(_) => true,
            }
        })
    }

    fn cached_census(&self, seat: &str, need_comm: Option<&str>) -> Arc<fleetd_seats::census::Census> {
        let candidate = self.lock_held().as_ref().and_then(|h| {
            (h.at.elapsed() < DOWN_VERDICT_CENSUS_TTL && need_comm.is_none_or(|c| h.vendored.contains(c))).then(|| Arc::clone(&h.census))
        });
        if let Some(c) = candidate.filter(|c| !Self::held_pids_gone(&self.proc, c, seat)) { return c; }
        self.walk(need_comm, true)
    }

    fn seat_census(&self, seat: &str) -> Arc<fleetd_seats::census::Census> {
        let need_comm = self.register().get_map(seat).ok().flatten()
            .and_then(|rec| fleetd_seats::recipe::vendor_comm(&rec));
        self.cached_census(seat, need_comm.as_deref())
    }

    /// A census walked now (and held for the next reader), never the held one. A walk that did not complete replaces the
    /// held census only when `keep_incomplete` (the cache's own refresh, as before): a DOWN check's confirming walk that
    /// fails must not leave every later reader an incomplete census.
    fn walk_now(&self, need_comm: Option<&str>) -> Arc<fleetd_seats::census::Census> { self.walk(need_comm, false) }

    fn walk(&self, need_comm: Option<&str>, keep_incomplete: bool) -> Arc<fleetd_seats::census::Census> {
        let mut vendored = self.seats.vendor_comms();
        if let Some(c) = need_comm { vendored.extend(fleetd_seats::census::names_of(c)); }
        let walked = Arc::new(fleetd_seats::census::walk(
            &self.proc,
            &fleetd_seats::census::WalkOptions { vendored: vendored.clone(), state_dir: Some(self.state_root.clone()), ..Default::default() },
        ));
        if keep_incomplete || walked.complete() {
            *self.lock_held() = Some(HeldCensus { at: std::time::Instant::now(), vendored, census: Arc::clone(&walked) });
        }
        walked
    }
}

impl SeatSide for SeatsReads {
    fn review_duty(&self) -> Option<&fleetd_seats::SeatsDuty> { Some(&self.seats) }

    fn procs(&self) -> Procs {
        let census = self.walk(None, true);
        let by_seat = census.by_seat.iter().map(|(seat, pids)| {
            let mains = census.rows.iter().filter(|r| pids.contains(&r.pid)).map(|r| Main {
                pid: r.pid.max(0) as u64, starttime: r.starttime, session: r.session.clone(), child: r.child, headless: r.headless,
            }).collect();
            (seat.clone(), mains)
        }).collect();
        let waiters = census.waiters.iter().map(|(seat, pids)| (seat.clone(), pids.iter().map(|p| (*p).max(0) as u64).collect())).collect();
        let lineage = census.waiter_lineage.iter().filter_map(|(&pid, l)| u64::try_from(pid).ok().map(|p| {
            let (main, main_starttime) = l.main.and_then(|(m, s)| u64::try_from(m).ok().map(|m| (m, s))).unwrap_or((0, 0));
            (p, Lineage { starttime: l.starttime, main, main_starttime })
        })).collect();
        let unproven = census.waiters_unproven.iter().filter_map(|(seat, rows)| rows.first().map(|(pid, why)| (seat.clone(), format!("a waiter of this seat (pid {pid}) could not be proven to wake it: {why}")))).collect();
        Procs { by_seat, waiters, unproven, lineage, complete: census.complete() }
    }

    fn record(&self, seat: &str) -> Map<String, Value> { self.register().get_map(seat).ok().flatten().unwrap_or_default() }

    fn down_verdict(&self, seat: &str) -> Option<(String, Option<bool>, Map<String, Value>)> {
        let rec = self.register().get_map(seat).ok().flatten()?;
        let need_comm = fleetd_seats::recipe::vendor_comm(&rec);
        let census = self.cached_census(seat, need_comm.as_deref());
        let (v, facts) = self.seats.verdict_with(seat, &census, &self.proc.root).ok()?;
        let down = |s: &str| matches!(s, fleetd_seats::state::CRASHED | fleetd_seats::state::GONE);
        if !down(v.state) { return None; }
        // A DOWN claim stands on a census walked now. The held census answers every live seat cheaply, but a process that
        // started after it was walked is not in it (held_pids_gone only sees pids it already holds), so a seat relaunched
        // within the hold read Crashed beside its own running process. Only a DOWN verdict pays this walk. A walk that
        // cannot complete (an unreadable /proc) is no evidence either way, and the held verdict stands.
        let fresh = self.walk_now(need_comm.as_deref());
        let (v, facts) = if fresh.complete() {
            if fresh.by_seat.get(seat).is_some_and(|p| !p.is_empty()) { return None; }
            self.seats.verdict_with(seat, &fresh, &self.proc.root).ok()?
        } else { (v, facts) };
        let saved = match facts.saved { fleetd_seats::Fact::Bool(b) => Some(b), _ => None };
        down(v.state).then(|| (v.state.to_owned(), saved, rec))
    }

    fn seat_verdict(&self, seat: &str) -> Result<(String, String), String> {
        let census = self.seat_census(seat);
        let (v, _) = self.seats.verdict_with(seat, &census, &self.proc.root)?;
        Ok((v.state.to_owned(), v.reason))
    }

    fn holder_liveness(&self, holder: &str, session: Option<&str>) -> String {
        let census = self.seat_census(holder);
        if session.filter(|s| !s.is_empty()).is_some_and(|sid| {
            census.rows.iter().any(|r| !r.child && !r.headless && r.session.as_deref() == Some(sid))
        }) {
            return "live".into();
        }
        match self.seats.verdict_with(holder, &census, &self.proc.root) {
            Ok((v, _)) => match v.state {
                "Listening" | "Working" | "Paused" | "Unattended" | "Frozen" | "Not listening" | "Stuck" | "Cut off" => "live".into(),
                "Asleep" | "Saved only" | "Crashed" | "Gone" | "Retired" | "Archived" if census.complete() => "stale".into(),
                _ => "unknown".into(),
            },
            Err(_) => "unknown".into(),
        }
    }

    fn facts(&self, seat: &str) -> SeatFacts {
        let mut pass = self.facts_pass();
        pass(seat)
    }

    fn facts_pass(&self) -> Box<dyn FnMut(&str) -> SeatFacts + '_> {
        let census = self.lock_held().as_ref().map(|h| Arc::clone(&h.census));
        let mut pass = self.seats.beacon_facts_pass();
        Box::new(move |seat| {
            let Some(census) = census.as_deref() else { return SeatFacts::default() };
            let Ok(facts) = self.seats.beacon_facts_with(seat, census, &self.proc.root, &mut pass) else { return SeatFacts::default() };
            let agent = match facts.program.as_word() {
                Some(fleetd_seats::state::RUNNING) => Some(true),
                Some(fleetd_seats::state::NOT_RUNNING) => Some(false),
                _ => None,
            };
            let turn = facts.turn.as_word();
            SeatFacts {
                agent,
                busy: turn == Some(fleetd_seats::state::TURN_MID),
                turn_failure: (turn == Some(fleetd_seats::state::TURN_ERRORED))
                    .then_some(facts.turn_detail)
                    .flatten()
                    .filter(|w| w.starts_with(fleetd_seats::state::PROVIDER_FAILURE_PREFIX)),
            }
        })
    }

    fn cached_census_for(&self, seat: &str) -> Option<Arc<fleetd_seats::census::Census>> {
        let need_comm = self.register().get_map(seat).ok().flatten()
            .and_then(|rec| fleetd_seats::recipe::vendor_comm(&rec));
        self.lock_held()
            .as_ref()
            .and_then(|h| (h.at.elapsed() < DOWN_VERDICT_CENSUS_TTL && need_comm.as_deref().is_none_or(|c| h.vendored.contains(c))).then(|| Arc::clone(&h.census)))
            .filter(|c| !Self::held_pids_gone(&self.proc, c, seat))
    }

    fn prove(&self, pid: u64) -> Option<Proof> { self.prove_for_seat(pid, &[]) }

    fn prove_for_seat(&self, pid: u64, seat_pids: &[i32]) -> Option<Proof> {
        use fleetd_seats::census::{waiter_sink, ProcFs};
        use fleetd_seats::wake::waiters;
        let pid = i32::try_from(pid).ok()?;
        let owned = self.proc.owned(pid).map_err(|e| e.to_string());
        let before = self.proc.stat(pid).ok().flatten();
        let argv = self.proc.file(pid, "cmdline").map(|raw| waiters::argv_of(&raw)).map_err(|e| e.to_string());
        let env = || self.proc.file(pid, "environ").map(|raw| waiters::env_of(&raw)).map_err(|e| e.to_string());
        let after = self.proc.stat(pid).ok().flatten();
        match waiters::prove(owned, before.as_ref().map(|s| s.starttime), after.as_ref().map(|s| s.starttime), argv, env) {
            waiters::Proven::Waiter { seat, follower, starttime } => {
                let session = before.map_or(0, |s| s.session);
                Some(Proof { seat, starttime, sink: waiter_sink(&self.proc, pid, follower, session, seat_pids) })
            }
            _ => None,
        }
    }

    fn alive(&self, row: &Value) -> bool { registry::alive(row, &self.proc.root) }

    fn rest(&self, seat: &str, now: f64) -> (&'static str, String) {
        fleetd_seats::wake::policy::census_rest_word(&fleetd_seats::wake::read::rest_record(&self.global_dir, seat), now)
    }

    fn hookless(&self, record: &Map<String, Value>) -> bool {
        record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(record)))
    }

    /// gen5 reads no turn counter for a seat yet (duty 2's facts say so), so no turn proves a row old.
    fn last_turn(&self, _session: Option<&str>, _now: f64) -> Option<f64> { None }
    /// gen3 `state._hook_edges(...)[1]`: the turn the live run's own hook record last opened.
    fn turn_opened(&self, session: &str, now: f64) -> Result<Option<f64>, String> {
        fleetd_seats::gather::hook_edges(&self.global_dir, session, now)
            .map(|(_, opened, _)| opened)
            .ok_or_else(|| format!("no hook record of its live session {session} reads"))
    }

    /// gen3 `hookless._process_start`: when the seat's ONE live process started, the census's main as the resident binds it,
    /// else its record's `session_pid` while `session_pid_identity` still names that same process. Several mains are no proof
    /// of which one is the seat (fleet-codex, meld-1795643122).
    fn process_start(&self, seat: &str, record: &Map<String, Value>) -> Result<f64, String> {
        use fleetd_seats::census::ProcFs;
        let census = self.cached_census_for(seat).unwrap_or_else(|| self.seat_census(seat));
        let mut mains: BTreeMap<i32, u64> = census.by_seat.iter().filter(|(k, _)| k.eq_ignore_ascii_case(seat))
            .flat_map(|(_, pids)| pids.iter())
            .filter_map(|pid| census.rows.iter().find(|r| r.pid == *pid && !r.child && !r.headless).map(|r| (r.pid, r.starttime)))
            .collect();
        if mains.is_empty() {
            let pid = record.get("session_pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0);
            let ident = record.get("session_pid_identity").and_then(Value::as_str);
            if let (Some(pid), Some(ident), Ok(Some(st))) = (pid, ident, pid.map_or(Ok(None), |p| self.proc.stat(p))) {
                if ident == format!("proc:{}", st.starttime) { mains.insert(pid, st.starttime); }
            }
        }
        if mains.len() > 1 {
            return Err(format!("its census names {} live main processes, so which one is the seat is ambiguous", mains.len()));
        }
        mains.values().next().and_then(|start| fleetd_seats::census::started_at(&self.proc.root, *start))
            .ok_or_else(|| "no live process of it is proved".to_owned())
    }

    fn store_session(&self, record: &Map<String, Value>, since: f64) -> Option<Result<String, String>> {
        let store = fleetd_seats::devinstore::store_of(record)?;
        let at = ["worktree", "cwd"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|w| !w.is_empty()));
        Some(match at.filter(|w| w.starts_with('/')) {
            None => Err("its record names no worktree, so its devin store cannot be scoped to it".to_owned()),
            Some(worktree) => fleetd_seats::devinstore::live_session(&store, worktree, since),
        })
    }
    fn project_lead(&self, project: &str) -> Result<Option<String>, String> { fleetd_seats::duty::project_lead(&self.global_dir, project) }
}

impl Beacons {
    /// The beacon census's held state: duty 2's consumption census over this duty's rooms.
    pub(crate) fn heap_census(&self) -> Vec<fleetd_infra::heap::Reading> {
        self.backlog.census("chat.beacons.backlog")
    }
}

#[cfg(test)]
mod arm_recipes_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ARM_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct StubSeats {
        records: BTreeMap<String, Map<String, Value>>,
        proofs: BTreeMap<u64, Proof>,
    }

    impl SeatSide for StubSeats {
        fn procs(&self) -> Procs { Procs { complete: true, ..Default::default() } }
        fn record(&self, seat: &str) -> Map<String, Value> { self.records.get(seat).cloned().unwrap_or_default() }
        fn facts(&self, _seat: &str) -> SeatFacts { SeatFacts { agent: Some(true), busy: false, turn_failure: None } }
        fn prove(&self, pid: u64) -> Option<Proof> { self.proofs.get(&pid).cloned() }
        fn alive(&self, row: &Value) -> bool { row.get("pid").and_then(Value::as_u64).is_some_and(|p| self.proofs.contains_key(&p)) }
        fn rest(&self, _seat: &str, _now: f64) -> (&'static str, String) { ("", String::new()) }
        fn hookless(&self, record: &Map<String, Value>) -> bool {
            record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(record)))
        }
        fn last_turn(&self, _session: Option<&str>, _now: f64) -> Option<f64> { None }
        fn turn_opened(&self, _session: &str, _now: f64) -> Result<Option<f64>, String> { Ok(None) }
        fn process_start(&self, _seat: &str, _record: &Map<String, Value>) -> Result<f64, String> { Err("unused".into()) }
    }

    fn make_record(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn arm_recipes_setting_is_read_and_applied_in_remedy_lines() {
        let dir = std::env::temp_dir().join(format!("gen5-arm-recipes-{}-{}", std::process::id(), ARM_SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"beacons.arm_recipes":["*=fleet chat wait --seat {seat}","agy=fleet chat wait --seat {seat} | cat"]}"#,
        )
        .unwrap();
        let settings = Settings::new(&dir);
        let recipes = arm_recipes(&settings);
        let mut rep = Map::new();
        rep.insert("deaf".into(), json!([{"seat": "neon", "why": "no waiter", "harness": "agy"}]));
        let lines = detail_lines_with(&rep, &recipes, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            lines.iter().any(|l| l.contains("`fleet chat wait --seat neon | cat`")),
            "expected beacons.arm_recipes agy template in DEAF remedy, got {lines:?}"
        );
    }

    #[test]
    fn live_census_render_emits_warm_monitor_remedy_for_deaf_and_misrouted_claude_seats_under_shipped_defaults() {
        let root = std::env::temp_dir().join(format!("gen5-arm-e2e-{}-{}", std::process::id(), ARM_SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat = global.join("chat");
        let proc_dir = root.join("proc");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&proc_dir).unwrap();
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();

        // Register a live subagent waiter for sub-native so it reads MISROUTED.
        let reg_dir = registry::registry_dir(&global);
        std::fs::create_dir_all(&reg_dir).unwrap();
        std::fs::write(
            reg_dir.join("sub-native.4242.json"),
            json!({
                "pid": 4242, "seat": "sub-native", "session": "s-sub",
                "starttime": 77, "armed": 1_790_000_000.0, "origin": "subagent"
            })
            .to_string(),
        )
        .unwrap();

        let mut records = BTreeMap::new();
        records.insert("neon-native".into(), make_record(json!({"seat": "neon-native", "harness": "claude-native", "session": "s-neon"})));
        records.insert("kimi-proxy".into(), make_record(json!({"seat": "kimi-proxy", "harness": "claude-proxy", "family": "morph-kimi", "session": "s-kimi"})));
        records.insert("agy-vendor".into(), make_record(json!({"seat": "agy-vendor", "harness": "vendor-cli", "cli": "agy", "session": "s-agy"})));
        records.insert("sub-native".into(), make_record(json!({"seat": "sub-native", "harness": "claude-native", "session": "s-sub"})));
        let mut proofs = BTreeMap::new();
        proofs.insert(4242, Proof { seat: "sub-native".into(), starttime: 77, sink: Sink::Wakes });

        let seats = Arc::new(StubSeats { records, proofs });
        // No settings.json override at all: must read shipped_fleet.json defaults for beacons.arm_recipes.
        let beacons = Beacons::new(store.clone(), Settings::new(&global), seats.clone(), &proc_dir);

        let native_rep = beacons.census(Some(&["neon-native".into()]));
        let native_rendered = render_with(&native_rep, &arm_recipes(&beacons.settings), Some(seats.as_ref())).join("\n");
        assert!(
            native_rendered.contains("DEAF SEAT neon-native")
                && native_rendered.contains("`fleet chat wait --seat neon-native --replace --follow` as a Monitor"),
            "census() -> render_with() for DEAF claude-native seat must emit warm Monitor remedy; got:\n{native_rendered}"
        );

        let native_out = beacons.serve(&["--seat".into(), "neon-native".into()]).lines.join("\n");
        assert!(
            native_out.contains("DEAF SEAT neon-native")
                && native_out.contains("`fleet chat wait --seat neon-native --replace --follow` as a Monitor"),
            "DEAF claude-native seat must emit warm Monitor remedy under shipped defaults; got:\n{native_out}"
        );
        assert!(
            !native_out.contains("in background"),
            "DEAF claude-native seat must not emit one-shot background text; got:\n{native_out}"
        );

        let proxy_out = beacons.serve(&["--seat".into(), "kimi-proxy".into()]).lines.join("\n");
        assert!(
            proxy_out.contains("DEAF SEAT kimi-proxy")
                && proxy_out.contains("`fleet chat wait --seat kimi-proxy --replace --follow` as a Monitor"),
            "DEAF claude-proxy (morph-kimi) seat must emit warm Monitor remedy under shipped defaults; got:\n{proxy_out}"
        );
        assert!(
            !proxy_out.contains("in background"),
            "DEAF claude-proxy seat must not emit one-shot background text; got:\n{proxy_out}"
        );

        let misrouted_out = beacons.serve(&["--seat".into(), "sub-native".into()]).lines.join("\n");
        assert!(
            misrouted_out.contains("MISROUTED SEAT sub-native")
                && misrouted_out.contains("`fleet chat wait --seat sub-native --replace --follow` as a Monitor"),
            "MISROUTED claude-native seat must emit warm Monitor remedy under shipped defaults; got:\n{misrouted_out}"
        );

        let vendor_out = beacons.serve(&["--seat".into(), "agy-vendor".into()]).lines.join("\n");
        assert!(
            vendor_out.contains("DEAF SEAT agy-vendor")
                && vendor_out.contains("`fleet chat wait --seat agy-vendor` in background"),
            "DEAF vendor-cli (agy) seat must keep one-shot background remedy under shipped defaults; got:\n{vendor_out}"
        );
        assert!(
            !vendor_out.contains("as a Monitor"),
            "DEAF vendor-cli (agy) seat must not emit Monitor text; got:\n{vendor_out}"
        );

        // JSON output stays schema-parity-safe (no extra "harness" field injected onto census seat rows).
        let json_out = beacons.serve(&["--seat".into(), "neon-native".into(), "--json".into()]).lines.join("\n");
        let parsed: Value = serde_json::from_str(&json_out).expect("beacons --json parses");
        let row = &parsed["seats"][0];
        assert_eq!(row["verdict"], "DEAF", "{row}");
        assert!(row.get("harness").is_none(), "census JSON row must stay schema-parity-safe: {row}");

        // Host override in settings.json overrides shipped default (including family-specific agy=).
        std::fs::write(
            global.join("settings.json"),
            r#"{"beacons.arm_recipes":["*=fleet chat wait --seat {seat}","agy=fleet chat wait --seat {seat} | cat"]}"#,
        )
        .unwrap();
        let override_native = beacons.serve(&["--seat".into(), "neon-native".into()]).lines.join("\n");
        assert!(
            override_native.contains("`fleet chat wait --seat neon-native` in background"),
            "explicit beacons.arm_recipes override must supersede shipped defaults; got:\n{override_native}"
        );
        let override_agy = beacons.serve(&["--seat".into(), "agy-vendor".into()]).lines.join("\n");
        assert!(
            override_agy.contains("`fleet chat wait --seat agy-vendor | cat` in background"),
            "explicit family-specific agy= override must match vendor-cli/agy seat; got:\n{override_agy}"
        );

        // Explicit empty override (empty_ok: true in shipped_fleet.json) supersedes shipped defaults.
        std::fs::write(global.join("settings.json"), r#"{"beacons.arm_recipes":[]}"#).unwrap();
        let empty_override = beacons.serve(&["--seat".into(), "neon-native".into()]).lines.join("\n");
        assert!(
            empty_override.contains("`fleet chat wait --seat neon-native` in background"),
            "explicit empty beacons.arm_recipes override must supersede shipped defaults; got:\n{empty_override}"
        );

        // Malformed override falls back to shipped defaults.
        std::fs::write(global.join("settings.json"), r#"{"beacons.arm_recipes":"not-a-list"}"#).unwrap();
        let fallback_native = beacons.serve(&["--seat".into(), "neon-native".into()]).lines.join("\n");
        assert!(
            fallback_native.contains("`fleet chat wait --seat neon-native --replace --follow` as a Monitor"),
            "invalid beacons.arm_recipes override must fall back to shipped defaults; got:\n{fallback_native}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod down_verdict_reuse_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct CleanProc {
        root: PathBuf,
        proc_dir: PathBuf,
    }

    impl Drop for CleanProc {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.proc_dir, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn proc_stat_line(pid: i32, comm: &str, ppid: i32, session: i32, start: u64) -> String {
        let mut rest = vec!["S".to_owned(), ppid.to_string(), pid.to_string(), session.to_string()];
        rest.extend(std::iter::repeat_n("0".to_owned(), 15));
        rest.push(start.to_string());
        rest.extend(std::iter::repeat_n("0".to_owned(), 10));
        format!("{pid} ({comm}) {}\n", rest.join(" "))
    }

    #[test]
    fn down_verdict_reuses_held_census_and_detects_fresh_down() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-down-reuse-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        let _guard = CleanProc { root: root.clone(), proc_dir: proc_dir.clone() };
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let Value::Object(mut gone_rec) = json!({
            "seat": "gone-seat",
            "harness": "claude",
            "session": "11111111-1111-1111-1111-111111111111",
            "ts": "2023-11-14T22:13:20Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "gone-seat", &mut gone_rec).unwrap();
        let Value::Object(mut live_rec) = json!({
            "seat": "live-seat",
            "harness": "claude",
            "session": "22222222-2222-2222-2222-222222222222",
            "ts": "2023-11-14T22:13:20Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "live-seat", &mut live_rec).unwrap();

        // Plant a live Claude process for live-seat under fake /proc/3048171.
        let pid_dir = proc_dir.join("3048171");
        fs::create_dir_all(pid_dir.join("fd")).unwrap();
        fs::write(pid_dir.join("stat"), proc_stat_line(3048171, "claude", 1, 3048171, 33_466_846)).unwrap();
        fs::write(pid_dir.join("cmdline"), b"/opt/claude/bin/claude\0").unwrap();
        let claude_home = root.join("claude-home");
        fs::create_dir_all(&claude_home).unwrap();
        fs::write(
            pid_dir.join("environ"),
            format!("HOME={}\0CLAUDE_CONFIG_DIR={}\0FLEET_CHAT_NAME=live-seat\0", root.display(), claude_home.display()),
        )
        .unwrap();
        symlink("/opt/claude/bin/claude", pid_dir.join("exe")).unwrap();
        symlink(&root, pid_dir.join("cwd")).unwrap();
        symlink("/dev/pts/41", pid_dir.join("fd/0")).unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat)));
        let reads = SeatsReads::new(seats_duty, &global, &global, &proc_dir);

        // Populate self.held via one procs() walk.
        let procs = reads.procs();
        assert!(procs.complete, "initial fake /proc walk must complete");
        assert!(procs.by_seat.contains_key("live-seat"), "live-seat must be observed running");
        assert!(reads.down_verdict("live-seat").is_none(), "live-seat must not report down while running");

        // Make fake /proc unreadable: a fresh walk fails (incomplete -> Unknown -> None),
        // whereas reusing self.held still proves gone-seat is Gone without re-walking /proc.
        fs::set_permissions(&proc_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let reused = reads.down_verdict("gone-seat");
        fs::set_permissions(&proc_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            matches!(reused, Some((ref st, _, _)) if st == fleetd_seats::state::GONE || st == fleetd_seats::state::CRASHED),
            "down_verdict must reuse self.held without re-walking /proc; got {reused:?}"
        );

        // A process that starts after the held walk (12-09: a seat relaunched inside the hold) is no DOWN: the claim is
        // confirmed on a census walked now. Before the cure this read the held census, which never saw the pid.
        let Value::Object(mut late_rec) = json!({
            "seat": "late-seat",
            "harness": "claude",
            "session": "33333333-3333-3333-3333-333333333333",
            "ts": "2026-12-03T08:18:43Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "late-seat", &mut late_rec).unwrap();
        let _ = reads.procs();
        let late_dir = proc_dir.join("3048200");
        fs::create_dir_all(late_dir.join("fd")).unwrap();
        fs::write(late_dir.join("stat"), proc_stat_line(3048200, "claude", 1, 3048200, 33_466_900)).unwrap();
        fs::write(late_dir.join("cmdline"), b"/opt/claude/bin/claude\0").unwrap();
        fs::write(
            late_dir.join("environ"),
            format!("HOME={}\0CLAUDE_CONFIG_DIR={}\0FLEET_CHAT_NAME=late-seat\0", root.display(), claude_home.display()),
        )
        .unwrap();
        symlink("/opt/claude/bin/claude", late_dir.join("exe")).unwrap();
        symlink(&root, late_dir.join("cwd")).unwrap();
        symlink("/dev/pts/42", late_dir.join("fd/0")).unwrap();
        let late = reads.down_verdict("late-seat");
        assert!(late.is_none(), "a seat whose process started after the held census is not down; got {late:?}");
        fs::remove_dir_all(&late_dir).unwrap();

        // Fresh-down detection: remove live-seat's PID dir -> down_verdict must detect the crash immediately.
        fs::remove_dir_all(&pid_dir).unwrap();
        let crashed = reads.down_verdict("live-seat");
        assert!(
            matches!(crashed, Some((ref st, _, _)) if st == fleetd_seats::state::GONE || st == fleetd_seats::state::CRASHED),
            "down_verdict must still detect a freshly dead seat; got {crashed:?}"
        );
    }

    #[test]
    fn census_parted_catches_up_owed_index_once_across_all_seats() {
        let root = std::env::temp_dir().join(format!(
            "gen5-beacon-owed-once-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat = global.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        let _clean = CleanProc { root: root.clone(), proc_dir: proc_dir.clone() };

        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        fs::write(
            store.room_path("main"),
            "{\"id\":\"r1\",\"from\":\"lead\",\"ts\":\"2026-12-13T17:00:01Z\",\"text\":\"@s1 @s2 @s3 @s4 @s5 ping\"}\n",
        )
        .unwrap();
        let seats = ["s1", "s2", "s3", "s4", "s5"];
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut roster = Map::new();
        for seat in seats {
            let Value::Object(mut rec) = json!({
                "seat": seat,
                "harness": "claude",
                "session": format!("11111111-1111-1111-1111-11111111110{}", &seat[1..]),
                "ts": "2026-12-13T16:00:00Z",
            }) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
            roster.insert(seat.to_owned(), json!({"last_seen": 1_797_183_000.0, "session": format!("11111111-1111-1111-1111-11111111110{}", &seat[1..])}));
        }
        fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat)));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store, Settings::new(&global), reads, &proc_dir);

        let before = crate::owedindex::CATCH_UP_CALLS.with(std::cell::Cell::get);
        let mut parts = crate::beaconpass::Parts::default();
        let selected: Vec<String> = seats.iter().map(|s| (*s).to_owned()).collect();
        let _rep = beacons.census_parted(Some(&selected), 1_797_183_500.0, &mut parts);
        let after = crate::owedindex::CATCH_UP_CALLS.with(std::cell::Cell::get);
        assert_eq!(
            after - before,
            1,
            "census_parted over 5 seats must catch up OwedIndex once per pass, not once per seat (ran {} times)",
            after - before
        );
    }
}
