//! The seat-reachability census: `fleet beacons`.
//!
//! One process census, one roster snapshot and one registry snapshot for the fleet. For each seat in alarm scope (`roll`)
//! it judges every registered or census-found waiter (LIVE, GHOST, UNKNOWN, a terminal end), reads the seat's owed backlog
//! through duty 2's consumption census ([`fleetd_seats::backlog::Backlog`] over this duty's [`ChatRooms`]), and names its
//! verdict on the beacon ladder (covered, WAKING, BUSY, DEAF, DEAF-IN-EFFECT, RESTING, VACANT, UNPROVEN, MISROUTED). A
//! bare read signals nothing and writes nothing.
//!
//! THE ATTENDED PASS (`--post`, and fleetd's clock over it with its re-arm nag) is [`crate::beaconpass`]'s, and the roster
//! attendance it writes is [`crate::attendance`]'s; this module is the read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use fleetd_infra::duty::CliAnswer;
use fleetd_seats::backlog::{Backlog, Evidence, Reading, Rooms};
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

pub const SENDER: &str = "beacons";

pub const USAGE: &str = "usage: fleet beacons [--seat S] [--json] [--post]\n  The seat-reachability census: each rostered seat's wake path (covered, WAKING, BUSY, DEAF, DEAF-IN-EFFECT,\n  RESTING, VACANT, MISROUTED, UNPROVEN). The bare read signals nothing and writes nothing; --json is a rendering\n  (fleet-wide it counts each seat's census evidence; with --seat S it prints that seat's whole).\n  --post writes each verdict onto its roster row and posts each seat's reachability edge to #seats once; by hand\n  it never types into a pane. fleetd's own pass runs it every beacons.pass_every_s and also types each live seat\n  with no beacon its re-arm, at a turn end and at most once per beacons.rearm_verify_s (rearm_pass).\n  The summary also reads CARDINALITY: a seat over beacons.surplus_factor x the fleet median beacon count is named\n  with its count and the baseline; an unreadable census reads UNKNOWN, never an all-clear.\n  Exit under --post: 0 clean, 1 the census ran and found faults, 2 the pass itself failed.";

/// Rooms of a seat's bounded census each row of a fleet-wide `--json` names; the rest are counted by reason.
pub const EVIDENCE_ROOMS_SHOWN: usize = 5;

/// A wake's answer is the turn its typed line opens; a turn opened this many seconds before the stamp is still its own.
pub const PANE_SKEW_S: f64 = 15.0;

// ---------------------------------------------------------------------------------------------------------------------
// the seat side: what duty 2 answers
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Main {
    pub pid: u64,
    pub starttime: u64,
    pub session: Option<String>,
    pub child: bool,
    pub headless: bool,
}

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
    /// Harness processes whose own environ would not read this pass, as `(pid, why, harness word)`: the exec window of
    /// a program just starting, or a read that failed. One such process leaves the walk incomplete, but it names no seat
    /// and proves no seat absent; a seat is blind beside one only when the seat's own harness could run it, and then the
    /// word says unknown and names the process and its cause, never a fixed sentence. Empty on a complete walk.
    pub env_unreadable: Vec<(u64, String, String)>,
    /// Whether the process listing itself failed. `false` (the default) means the listing answered; a listing that
    /// really failed stays unknown for every seat.
    pub listing_failed: bool,
}

impl Procs {
    /// Whether the process listing itself answered (`false` when it could not be listed).
    pub fn sources_listing_answered(&self) -> bool {
        !self.listing_failed
    }

    /// The census's own reason a seat reads unknown beside: the process that would not read, named with its cause.
    pub fn blind_why(&self) -> String {
        if let Some((pid, why, _)) = self.env_unreadable.first() {
            return format!("process {pid} of this harness did not read: {why}");
        }
        "the process table could not be listed".to_owned()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeatFacts {
    /// `Some(true)` running, `Some(false)` measured gone, `None` unread.
    pub agent: Option<bool>,
    /// Its current turn is open (`facts.turn == TURN_MID`).
    pub busy: bool,
    /// How long its pane has written nothing, None with no pane read.
    pub pane_quiet_s: Option<f64>,
    /// Its last turn stopped on a provider failure, with the reason (`TURN_ERRORED` in `PROVIDER_FAILURE_REASONS`).
    pub turn_failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proof {
    pub seat: String,
    pub starttime: u64,
    pub sink: fleetd_seats::census::Sink,
}

/// Arm admission has a proc root but no census walk. Use the same proof as `SeatsReads::prove`:
/// without seat pids a terminal alone cannot prove a reader.
pub(crate) fn arm_proof(pid: u64, root: &Path) -> Option<crate::beacons::Proven> {
    let proc = fleetd_seats::census::RealProc { root: root.to_path_buf() };
    let proof = prove_waiter(&proc, pid, &[])?;
    Some(crate::beacons::Proven {
        seat: proof.seat,
        start: proof.starttime,
        wakes: proof.sink == fleetd_seats::census::Sink::Wakes,
    })
}

fn prove_waiter(proc: &dyn fleetd_seats::census::ProcFs, pid: u64, seat_pids: &[i32]) -> Option<Proof> {
    use fleetd_seats::census::waiter_sink;
    use fleetd_seats::wake::waiters;
    let pid = i32::try_from(pid).ok()?;
    let owned = proc.owned(pid).map_err(|e| e.to_string());
    let before = proc.stat(pid).ok().flatten();
    let argv = proc.file(pid, "cmdline").map(|raw| waiters::argv_of(&raw)).map_err(|e| e.to_string());
    let env = || proc.file(pid, "environ").map(|raw| waiters::env_of(&raw)).map_err(|e| e.to_string());
    let after = proc.stat(pid).ok().flatten();
    match waiters::prove(owned, before.as_ref().map(|s| s.starttime), after.as_ref().map(|s| s.starttime), argv, env) {
        waiters::Proven::Waiter { seat, follower, starttime } => {
            let session = before.map_or(0, |s| s.session);
            Some(Proof { seat, starttime, sink: waiter_sink(proc, pid, follower, session, seat_pids) })
        }
        _ => None,
    }
}

/// Each seat's wake-path word and why, `None` when it did not read: what [`reader`] answers the capacity board's
/// `beacon` column and the stack's comms line.
pub type BeaconReader = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, Option<(String, String)>> + Send + Sync>;

/// The census's light way ([`Beacons::light`]) as a reader, kept for the resident's life: the census over `reads`.
pub fn reader(wake: Arc<WakePlane>, reads: Arc<SeatsReads>, store: ChatStore, settings: Settings) -> BeaconReader {
    let proc_root = reads.proc.root.clone();
    let census = Beacons::new(store, settings, reads, &proc_root).with_plane(wake);
    Arc::new(move |names, now| census.light(names, now))
}

/// Pass-scoped holder liveness closure returned by [`SeatSide::holder_liveness_pass`].
pub type HolderLivenessPass<'a> = Box<dyn FnMut(&str, Option<&str>) -> String + 'a>;

/// The seat-side reads the census stands on.
pub trait SeatSide: Send + Sync {
    /// The same resident owns the register snapshot and the `seats.list` review door.
    fn review_duty(&self) -> Option<&fleetd_seats::SeatsDuty> { None }
    /// One process census for the whole pass; [`SeatSide::facts`] reads the same one.
    fn procs(&self) -> Procs;
    /// The process census duty 2 already holds, for a light read of `seats`: `None` where none is held or a process it
    /// holds for one of them has since exited. [`SeatSide::facts_pass`] reads it afterwards.
    fn procs_held(&self, _seats: &[String]) -> Option<Procs> { None }
    /// [`Self::procs_held`] with the cached snapshot's elapsed age (`Duration::ZERO` when freshly walked).
    fn procs_held_with_age(&self, seats: &[String]) -> Option<(Procs, std::time::Duration)> {
        self.procs_held(seats).map(|p| (p, std::time::Duration::MAX))
    }
    /// The seat's record (`register.get`), empty when it has none.
    fn record(&self, seat: &str) -> Map<String, Value>;
    fn facts(&self, seat: &str) -> SeatFacts;
    /// The current name of a seat `name` is a proven former name of (a rename while it ran), None when `name` is its own.
    /// The pass files a former name's registry rows and roster standing under the current name, so a renamed seat reads
    /// as one seat and its former name never reads DEAF beside it.
    fn current_name(&self, _name: &str) -> Option<String> { None }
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
    fn prove_for_seat(&self, pid: u64, _seat_pids: &[i32]) -> Option<Proof> {
        self.prove(pid)
    }
    fn alive(&self, row: &Value) -> bool;
    /// The rest word on the ladder (`wake::policy::census_rest_word`): ("", "") none, RESTING or UNPROVEN.
    fn rest(&self, seat: &str, now: f64) -> (&'static str, String);
    /// Only its pane wakes it (`harnesses.hookless`).
    fn hookless(&self, record: &Map<String, Value>) -> bool;
    /// The registered seats with no window, whose waiting rows start their turns.
    fn windowless(&self) -> Vec<String> { Vec::new() }
    /// A seat on another person's machine, whose waiting row starts a session there (fleetd-seats guestdoor.rs).
    fn guest(&self, _seat: &str) -> bool { false }
    /// A guest whose sessions its own person starts: no row starts one.
    fn guest_reads_itself(&self, _seat: &str) -> bool { false }
    fn guest_on_our_key(&self, _seat: &str) -> bool { false }
    /// The seat's last proven turn (`state.last_turn`), `None` unread.
    fn last_turn(&self, session: Option<&str>, now: f64) -> Option<f64>;
    /// Seat-aware [`Self::last_turn`], allowing family-native turn files (e.g. Grok `grok-last-active-at`).
    fn last_turn_for(&self, _seat: &str, _record: &Map<String, Value>, session: Option<&str>, now: f64) -> Option<f64> {
        self.last_turn(session, now)
    }
    /// When the live run's newest turn opened (`state._hook_edges(...)[1]`), `Err` when its hook record is unread.
    fn turn_opened(&self, session: &str, now: f64) -> Result<Option<f64>, String>;
    /// Seat- and process-start-aware [`Self::turn_opened`]: ignores hook records older than `since` and reads
    /// family-native turn files (e.g. Grok `grok-last-active-at`), returning `Err` when neither reads for this run.
    fn turn_opened_for(
        &self,
        _seat: &str,
        _record: &Map<String, Value>,
        session: &str,
        _since: Option<f64>,
        now: f64,
    ) -> Result<Option<f64>, String> {
        self.turn_opened(session, now)
    }
    /// When the seat's live process started (`hookless._process_start`), `Err` with why when unread.
    fn process_start(&self, seat: &str, record: &Map<String, Value>) -> Result<f64, String>;
    fn store_session(&self, _record: &Map<String, Value>, _since: f64) -> Option<Result<String, String>> { None }
    fn live_process_session(&self, _seat: &str, _record: &Map<String, Value>) -> Option<String> { None }
    /// Recorded seat whose program is gone (`Crashed`/`Gone`) -> `(state, saved, record)` for `chat.post`.
    fn down_verdict(&self, _seat: &str) -> Option<(String, Option<bool>, Map<String, Value>)> { None }
    fn seat_verdict(&self, _seat: &str) -> Result<(String, String), String> {
        Ok(("Unknown".into(), "seat verdict unbound".into()))
    }
    /// Pass-scoped [`Self::seat_verdict`] sharing one census walk and one `VerdictPass` across every seat in a
    /// `fleet chat seats` pass; defaults to [`Self::seat_verdict`] per seat for test stubs.
    fn seat_verdict_pass(&self, seats: &[String]) -> BTreeMap<String, Result<(String, String), String>> {
        seats.iter().map(|s| (s.clone(), self.seat_verdict(s))).collect()
    }
    fn holder_liveness(&self, _holder: &str, _session: Option<&str>) -> String {
        "unknown".into()
    }
    /// Pass-scoped [`Self::holder_liveness`] sharing per-pass scratch state (register, settings, census, per-holder
    /// liveness) across all claim rows in one `fleet chat claims` call; defaults to [`Self::holder_liveness`].
    fn holder_liveness_pass(&self) -> HolderLivenessPass<'_> {
        Box::new(|holder, session| self.holder_liveness(holder, session))
    }
    fn project_lead(&self, _project: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}


fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|f| f.is_finite()) }
fn str_of<'a>(row: &'a Value, key: &str) -> Option<&'a str> { row.get(key).and_then(Value::as_str) }
fn text(v: Option<&Value>) -> Option<&str> { v.and_then(Value::as_str).filter(|s| !s.is_empty()) }
fn u64_of(row: &Value, key: &str) -> u64 { row.get(key).and_then(Value::as_u64).unwrap_or(0) }
fn arr_of<'a>(row: &'a Value, key: &str) -> &'a [Value] { row.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
fn len_of(row: &Value, key: &str) -> usize { arr_of(row, key).len() }
fn s(n: usize) -> &'static str { if n == 1 { "" } else { "s" } }

pub fn age(seconds: f64) -> String {
    let secs = seconds.max(0.0) as i64;
    if secs < 120 { format!("{secs}s") } else if secs < 7200 { format!("{}m", secs / 60) } else { format!("{:.1}h", seconds.max(0.0) / 3600.0) }
}

pub fn remedy(seat: &str) -> String { remedy_with(seat, &[], &[]) }

fn remedy_with(seat: &str, names: &[&str], recipes: &[String]) -> String {
    let cmd = fleetd_seats::wake::waiters::arm_recipe_of(names, seat, recipes);
    // The seat's own arm when the recipes are the estate's (or none were handed in): `Arm::said` is the one every text
    // that speaks to a seat uses. A recipe a caller hands in of its own is read by its words alone, and the command
    // with no seat to read keeps `arm_said`.
    let estate = recipes.is_empty() || *recipes == fleetd_seats::wake::waiters::shipped_arm_recipes();
    if estate && !names.is_empty() {
        return fleetd_seats::wake::waiters::beacon_arm(names, seat, &|_| None).said();
    }
    fleetd_seats::wake::waiters::arm_said(&cmd)
}

/// Seconds a seat's own-right attendance retains alarm-scope admission after its beat stops (prior default `beacons.attend_grace_s`).
pub const ATTEND_GRACE_S: f64 = 86_400.0;
/// Age in seconds of an oldest addressed undrained row that refines a covered seat to DEAF-IN-EFFECT (prior default `beacons.undrained_s`).
pub const UNDRAINED_S: f64 = 2700.0;
/// Surplus waiter multiplier over live seats before raising a cardinality alarm (prior default `beacons.surplus_factor`).
pub const SURPLUS_FACTOR: f64 = 4.0;

/// The arm a text that speaks to `seat` teaches it: [`seat_arm`] when its record names a family or harness, else the `*`
/// recipe (the one-shot every harness can hold), never a Claude Code Monitor for a seat no record shows streams one.
pub fn own_arm(settings: &Settings, record: &Map<String, Value>, seat: &str) -> fleetd_seats::wake::waiters::Arm {
    let names = fleetd_seats::recipe::arm_names(record);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|key| settings.lookup(key))
}

/// Why a live `--follow` wait does not wake a seat whose own beacon is a one-shot: the words the census, the wait door's
/// refusal and the remedy share.
pub fn follow_not_this_seats_beacon(seat: &str, arm: &str) -> String {
    format!("this seat's beacon is `{arm}`, one-shot, re-armed each wake; --follow never ends a turn on this harness, so a row for {seat} waits unread")
}

pub(crate) const STARTS_AGAIN: &str = "Fleet starts its wait again with the next line it types.";

pub(crate) fn hook_waited(seat: &str, seats: Option<&dyn SeatSide>, settings: Option<&Settings>) -> bool {
    seats.zip(settings).is_some_and(|(seats, settings)| own_arm(settings, &seats.record(seat), seat).by_hook)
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

/// Shipped per-harness beacon arm recipes ([`fleetd_seats::wake::waiters::ARM_RECIPES`]).
pub(crate) fn arm_recipes(_settings: &Settings) -> Vec<String> {
    fleetd_seats::wake::waiters::shipped_arm_recipes()
}

pub fn named_row(row: Option<&Value>) -> String {
    let Some(row) = row.filter(|r| truthy(r.get("id"))) else { return "a row addressed to it".to_owned() };
    let shown = |k: &str| match row.get(k) {
        Some(Value::String(t)) if !t.is_empty() => t.clone(),
        Some(v) if truthy(Some(v)) => v.to_string(),
        _ => "?".to_owned(),
    };
    format!("row {} in #{} from {} at {}, addressed to it,", shown("id"), shown("room"), shown("from"), shown("ts"))
}

/// Why one owed row is evidence of deafness NOW, or None when it is ledger hygiene.
fn fresh_row(at: f64, last_turn: Option<f64>, armed: Option<f64>) -> Option<&'static str> {
    if last_turn.is_some_and(|t| at > t) { return Some("a row arrived after the seat's last proven turn"); }
    armed.is_some_and(|a| at >= a).then_some("a row was delivered since the seat's current beacon was armed")
}

pub fn fresh_evidence(owed_at: &[f64], grace: Option<f64>, last_turn: Option<f64>, armed: Option<f64>) -> (bool, Option<&'static str>) {
    if owed_at.is_empty() || grace.is_none() { return (false, None); }
    owed_at.iter().find_map(|at| fresh_row(*at, last_turn, armed)).map_or((false, None), |why| (true, Some(why)))
}

fn empty_cardinality(verdict: &str, why: &str) -> Value {
    json!({"verdict": verdict, "baseline": null, "limit": null, "over": [], "why": why})
}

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

pub fn reading(rows: &[Value], complete: bool, selected: bool, factor: f64) -> Value {
    if selected { return empty_cardinality("n/a", "a one-seat read has no fleet baseline"); }
    if !complete { return empty_cardinality("UNKNOWN", "the process census is incomplete, so every count is a floor"); }
    let counts = rows.iter().map(|r| (field(r, "seat").to_owned(), len_of(r, "live") as i64)).collect();
    cardinality(&counts, factor)
}

pub fn cardinality_line(seat: &str, count: i64, baseline: f64, limit: f64) -> String {
    format!("BEACON CARDINALITY SEAT {seat} — {count} live beacons against a fleet baseline of {} (over the {} threshold beacons.surplus_factor sets). A persistent `--follow` wait re-arms itself and a wake is proof it is working, so a seat that re-arms on wake builds one beacon per wake; `fleet beacons --seat {seat}` names its live set.", fleetd_infra::pyjson::num_word(baseline), fleetd_infra::pyjson::num_word(limit))
}

fn over_of(card: &Value) -> Vec<(String, i64)> {
    arr_of(card, "over").iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_owned(), p.get(1)?.as_i64()?))).collect()
}

fn cardinality_tail(card: Option<&Value>) -> String {
    let Some(card) = card else { return String::new() };
    match str_of(card, "verdict") {
        Some("over") => format!("; CARDINALITY OVER baseline {}: {}", fleetd_infra::pyjson::num_word(num(card.get("baseline")).unwrap_or(0.0)),
                                over_of(card).iter().map(|(k, c)| format!("{k} {c}")).collect::<Vec<_>>().join(", ")),
        Some("UNKNOWN") => format!("; CARDINALITY UNKNOWN ({})", str_of(card, "why").unwrap_or("None")),
        _ => String::new(),
    }
}

fn rows_of<'a>(rep: &'a Map<String, Value>, key: &str) -> &'a [Value] {
    rep.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str { str_of(row, key).unwrap_or("") }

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

fn push_remedy(out: &mut Vec<String>, rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>, settings: Option<&Settings>, spec: (&str, &str, &str, &str)) {
    let (key, tag, before, after) = spec;
    for row in rows_of(rep, key) {
        let seat = field(row, "seat");
        let remedy = if hook_waited(seat, seats, settings) {
            STARTS_AGAIN.to_owned()
        } else {
            format!("{before}{}{after}", remedy_for_seat(seat, str_of(row, "harness"), recipes, seats))
        };
        out.push(format!("  {tag} SEAT {seat} — {}. {remedy}", field(row, "why")));
    }
}

pub fn detail_lines(rep: &Map<String, Value>) -> Vec<String> { detail_lines_with(rep, &[], None, None) }

fn detail_lines_with(rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>, settings: Option<&Settings>) -> Vec<String> {
    let mut out = Vec::new();
    push_remedy(&mut out, rep, recipes, seats, settings, ("misrouted", "MISROUTED", "Re-arm from the top-level conversation, never a subagent: ", "."));
    push_detail(&mut out, rep, "waking", "WAKING", "Not DEAF: it reads DEAF only if the grace passes with no re-arm.");
    for row in rows_of(rep, "busy") {
        let seat = field(row, "seat");
        let tail = if hook_waited(seat, seats, settings) { STARTS_AGAIN } else { "The pane is working but its beacon is not armed; re-arm it after this turn." };
        out.push(format!("  BUSY SEAT {seat} — {}. {tail}", field(row, "why")));
    }
    push_detail(&mut out, rep, "resting", "RESTING", "Not DEAF: it rests, so no beacon is owed until the rest ends.");
    push_remedy(&mut out, rep, recipes, seats, settings, ("deaf", "DEAF", "It must re-arm ", " to be reachable here."));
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

pub(crate) fn render_with(rep: &Map<String, Value>, recipes: &[String], seats: Option<&dyn SeatSide>, settings: Option<&Settings>) -> Vec<String> {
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
    lines.extend(if recipes.is_empty() && seats.is_none() { detail_lines(rep) } else { detail_lines_with(rep, recipes, seats, settings) });
    lines.push(format!("  {}", summary(rep)));
    lines
}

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
        with(row.clone(), json!({"undrained_evidence": Value::Object(small)}))
    };
    let mut out: Map<String, Value> = rep.iter().map(|(k, v)| (k.clone(), match v {
        Value::Array(rows) => Value::Array(rows.iter().map(row_of).collect()),
        other => other.clone(),
    })).collect();
    out.insert("evidence".into(), json!("counts per seat; `fleet beacons --seat S --json` prints one seat's whole census evidence"));
    out
}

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

/// A former name's registry rows filed under the seat's current name (`current`, None for a name that is its own): one
/// seat, its waiters under every name it was armed by.
pub fn fold_former_names(registered: BTreeMap<String, Vec<Value>>, current: &mut dyn FnMut(&str) -> Option<String>) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (key, rows) in registered {
        let key = current(&key).map_or(key, |name| name.to_lowercase());
        out.entry(key).or_default().extend(rows);
    }
    out
}

/// The rolled names with each former name of a renamed seat replaced by its current name, once.
pub fn current_names_only(names: Vec<String>, current: &mut dyn FnMut(&str) -> Option<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = current(&name).unwrap_or(name);
        if !out.iter().any(|n| n.eq_ignore_ascii_case(&name)) { out.push(name); }
    }
    out.sort();
    out
}

#[allow(clippy::too_many_arguments)]
pub fn pane_reach(typed: Result<Map<String, Value>, String>, agent: Option<bool>, now: f64, bound: f64, session: Option<&str>,
                  since: Option<f64>, session_why: Option<&str>, opened: impl FnOnce(&str) -> Result<Option<f64>, String>,
                  moved: impl FnOnce(&str) -> Option<f64>, answered: impl FnOnce(&str) -> bool)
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
            Ok(Some(at)) if since.is_some_and(|s| at < s - PANE_SKEW_S) => {
                let ewhy = "its turns do not read";
                (
                    "UNPROVEN".to_owned(),
                    format!("the wake typed {} ago (row {wake}) is past the bound and its live run's hook record is unread: {ewhy}", age(now - last)),
                    Some(json!({"wake": wake, "at": last, "why": ewhy})),
                )
            }
            Ok(opened_at) => {
                if let Some(at) = opened_at.filter(|_| moved(session).is_some_and(|m| now - m < bound)) {
                    return ("covered".into(),
                            format!("only its pane wakes it; it has been in one turn for {}, the wake typed {} ago (row {wake}) waits behind it",
                                    age(now - at), age(now - last)), None);
                }
                (
                    "DEAF".to_owned(),
                    format!("a wake typed into its pane {} ago (row {wake}) opened no turn of its live run within beacons.pane_answer_s ({}s)",
                            age(now - last), bound as i64),
                    None,
                )
            }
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
    if answered(&wake) {
        if word == "DEAF" {
            return (word, why, None);
        }
        return ("covered".into(), format!("only its pane wakes it, and it answered the wake typed {} ago (row {wake}) in a room", age(now - last)), None);
    }
    (word, why, owed)
}

/// The keys beside a row's own in a guest seat's ledger: its second session's start, and its lead told that none answered.
pub const GUEST_AGAIN: &str = "again/";
pub const GUEST_TOLD: &str = "told/";
/// How many answer spells a row waits for its second session before its lead is told all the same (that machine is off, or
/// the day's sessions are spent). Three of beacons.pane_answer_s's shipped 30 min outlast a session's own hour.
const GUEST_AGAIN_SPELLS: f64 = 3.0;

/// Beside a windowless seat's rows in its ledger: a turn was started for the row, and one failed start each
/// ([`crate::beaconpass::Beacons::turn`]). Its second turn and its end carry a guest's two keys.
pub const TURN: &str = "turn/";
pub const TURN_FAILED: &str = "failed/";

/// What a guest seat's started sessions came to ([`guest_reach`]).
#[derive(Debug, PartialEq)]
pub struct GuestReach {
    pub word: &'static str,
    pub why: String,
    /// The row to start one more session for.
    pub again: Option<String>,
    /// The row its project's lead is owed a word about, as [`pane_reach`]'s unread.
    pub unread: Option<Value>,
}

/// A GUEST'S SESSION THAT STARTED WELL MAY STILL DIE (killed, out of memory, refused by its provider), and nothing here
/// sees it. So a start covers its row only for `bound` (`beacons.pane_answer_s`); then the guest's own answer does (a
/// reply or an ack naming the row), else one more session is owed, else one word to the project's lead.
pub fn guest_reach(typed: Result<Map<String, Value>, String>, now: f64, bound: f64, answered: impl Fn(&str) -> bool) -> GuestReach {
    let covered = |why: &str| GuestReach { word: "covered", why: why.to_owned(), again: None, unread: None };
    let rows = match typed {
        Ok(rows) => rows,
        Err(why) => return GuestReach { word: "UNPROVEN", why, again: None, unread: None },
    };
    let mark = |lead: &str, id: &str| rows.contains_key(&format!("{lead}{id}"));
    let lost = rows.iter()
        .filter(|(id, _)| !id.contains('/') && !mark(GUEST_TOLD, id))
        .filter_map(|(id, at)| num(Some(at)).filter(|at| now - at >= bound).map(|at| (at, id)))
        .filter(|(_, id)| !answered(id))
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let Some((at, id)) = lost else {
        return covered("a guest on its own machine: a waiting row starts its session there, and no started session owes an answer");
    };
    let twice = mark(GUEST_AGAIN, id);
    if !twice && now - at < bound * GUEST_AGAIN_SPELLS {
        return GuestReach {
            word: "UNPROVEN",
            why: format!("the session started for row {id} {} ago gave no answer; one more is owed", age(now - at)),
            again: Some(id.clone()), unread: None,
        };
    }
    let how = if twice { "nor did the second session" } else { "and its machine took no second session" };
    let why = format!("the session started for row {id} gave no answer, {how}");
    GuestReach { word: "UNPROVEN", unread: Some(json!({"wake": id, "at": at, "why": why, "guest": true})), why, again: None }
}

pub fn evidence_json(e: &Evidence) -> Value {
    json!({
        "oldest": e.oldest.as_ref().map(|(r, i)| json!([r, i])), "oldest_at": e.oldest_at,
        "oldest_row": e.oldest_row, "newest_row": e.newest_row, "owed_at": e.owed_at, "scanned": e.scanned,
        // In step with `owed_at`: who sent each owed row (deafwake.rs names a held seat's senders to its lead).
        "owed_from": e.owed_rows.iter().map(|r| r.get("from").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>(),
        // In step with `owed_at`: whether the rest route carried each owed row to the seat's lead as it was written
        // (deafwake.rs pages a held seat's lead again only for a row it did not).
        "owed_routed": e.owed_rows.iter().map(|r| Value::Bool(r.get("routed").and_then(Value::as_bool).unwrap_or(false))).collect::<Vec<_>>(),
        "seen": e.seen.iter().map(|(r, i)| json!([r, i])).collect::<Vec<_>>(),
        "bounded": e.bounded.iter().map(|(room, (o, d))| (room.clone(), json!([o, d]))).collect::<Map<_, _>>(),
        "estate": [e.estate.0, e.estate.1], "basis": e.basis, "unfolded": {"rooms": e.unfolded.0, "complete": e.unfolded.1},
    })
}

fn descends(lineage: Option<&Lineage>, starttime: u64, incarnations: &BTreeSet<(u64, u64)>) -> bool {
    lineage.is_some_and(|l| l.starttime == starttime && l.main > 0 && incarnations.contains(&(l.main, l.main_starttime)))
}

fn with(row: Value, fields: Value) -> Value {
    let mut out = if let Value::Object(own) = row { own } else { Map::new() };
    if let Value::Object(more) = fields { out.extend(more); }
    Value::Object(out)
}

fn classify_beacon(dst: &mut Vec<Value>, beacons: &mut Vec<Value>, row: &Value, fields: Value) {
    let item = with(row.clone(), fields);
    dst.push(item.clone());
    beacons.push(item);
}

// ---------------------------------------------------------------------------------------------------------------------
// the census
// ---------------------------------------------------------------------------------------------------------------------

/// Maximum per-seat settled backlog readings kept on [`Beacons`]: covers active alarm-scope seats while bounding memory.
const BACKLOG_CACHE_MAX: usize = 256;

/// Effective chat settings affecting backlog room selection and row deliverability.
#[derive(PartialEq, Eq)]
struct BacklogSettingsKey {
    pair_room_addressed: bool,
    broadcast_lead_only: bool,
    broadcast_any_room: bool,
    broadcast_act_crosses_projects: bool,
    owner_names: Vec<String>,
    lean: bool,
}

/// Settled per-seat backlog census reading, reused while every consulted room, ack, journal, cursor, and backlog setting stays unchanged.
struct CachedBacklog {
    asked: String,
    others: Vec<String>,
    scope_fp: String,
    settings_key: BacklogSettingsKey,
    rooms: Vec<String>,
    basis: String,
    reading: Reading,
    stamps: Vec<(PathBuf, crate::statkey::Stamp)>,
}

pub struct Beacons {
    pub(crate) store: ChatStore,
    pub(crate) settings: Settings,
    pub(crate) seats: Arc<dyn SeatSide>,
    backlog: Backlog<ChatRooms>,
    backlog_cache: Mutex<BTreeMap<String, CachedBacklog>>,
    registry_cache: crate::statkey::StatCache<Value>,
    panewake_cache: crate::statkey::StatCache<Map<String, Value>>,
    pub(crate) proc_root: PathBuf,
    pub(crate) plane: Option<Arc<WakePlane>>,
    pub(crate) pane: Mutex<crate::beaconpass::PaneHeld>,
}

impl Beacons {
    /// A census over `store` (keys and registry under its global dir), duty 2's reads through `seats`, and the /proc it
    /// proves registry pids in.
    pub fn new(store: ChatStore, settings: Settings, seats: Arc<dyn SeatSide>, proc_root: &Path) -> Self {
        let backlog = Backlog::new(ChatRooms::new(store.clone(), settings.clone()), &[SENDER]);
        Beacons {
            store,
            settings,
            seats,
            backlog,
            backlog_cache: Mutex::new(BTreeMap::new()),
            registry_cache: crate::statkey::StatCache::new(),
            panewake_cache: crate::statkey::StatCache::new(),
            proc_root: proc_root.to_path_buf(),
            plane: None,
            pane: Mutex::default(),
        }
    }

    pub(crate) fn seats(&self) -> &Arc<dyn SeatSide> { &self.seats }

    pub(crate) fn set_settings(&mut self, store: ChatStore, settings: Settings) {
        self.backlog = Backlog::new(ChatRooms::new(store.clone(), settings.clone()), &[SENDER]);
        self.backlog_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.registry_cache = crate::statkey::StatCache::new();
        self.panewake_cache = crate::statkey::StatCache::new();
        (self.store, self.settings) = (store, settings);
    }

    pub fn with_plane(mut self, plane: Arc<WakePlane>) -> Self { self.plane = Some(plane); self }

    fn backlog_settings_key(&self) -> BacklogSettingsKey {
        let s = self.settings.snapshot();
        BacklogSettingsKey {
            pair_room_addressed: crate::deliverable::PAIR_ROOM_ADDRESSED,
            broadcast_lead_only: s.flag("wake.broadcast_lead_only"),
            broadcast_any_room: true,
            broadcast_act_crosses_projects: true,
            owner_names: crate::needs_act::owner_names(&s),
            lean: s.flag("chat.lean"),
        }
    }

    /// Settled-or-absent stat stamps for every room log, ack log, cursor journal, and cursor file consulted by a backlog read.
    fn backlog_input_stamps(
        &self,
        seat: &str,
        asked: &str,
        others: &[String],
        rooms: &[String],
    ) -> Option<Vec<(PathBuf, crate::statkey::Stamp)>> {
        let cdir = crate::cursor::cursor_dir(&self.store);
        let mut out = Vec::new();
        for room in rooms {
            let mut push_path = |path: PathBuf| -> Option<()> {
                let stamp = crate::statkey::settled_or_absent(&path)?;
                out.push((path, stamp));
                Some(())
            };
            push_path(self.store.room_path(room))?;
            push_path(self.store.ack_path(room))?;
            push_path(cdir.join(format!(".cursor-txn-room.{}.json", slug(room))))?;
            push_path(crate::cursor::cursor_path(&self.store, room, seat, Some(asked), false))?;
            push_path(crate::cursor::cursor_path(&self.store, room, seat, Some(asked), true))?;
            for other in others {
                push_path(crate::cursor::cursor_path(&self.store, room, seat, Some(other), false))?;
                push_path(crate::cursor::cursor_path(&self.store, room, seat, Some(other), true))?;
            }
            push_path(crate::cursor::cursor_path(&self.store, room, seat, None, false))?;
        }
        Some(out)
    }

    /// The seat's cache and candidate memo do not watch the lead's DM lane. Resolve intent after both,
    /// including on cache hits: a failed copy may arrive on retry without changing the original.
    fn read_backlog_cached(
        &self,
        seat: &str,
        asked: Option<&str>,
        scope: &crate::deliverable::Scope,
        now: f64,
        also: &[&str],
    ) -> Reading {
        let mut reading = self.read_source_backlog(seat, asked, scope, now, also);
        for row in &mut reading.evidence.owed_rows {
            let Some(lane) = row["room"].as_str().filter(|r| r.starts_with(crate::store::DM_PREFIX)) else { continue };
            // Only room routes have same-row proof. Match restroute::deliver's keyed copy, not just its id: a copy of one
            // original names it, a copy shared by a service's notices carries their text's digest.
            let delivered = match (row["routed_to"].as_str(), row["id"].as_str()) {
                (Some(to), Some(id)) if !id.is_empty() => {
                    let original = crate::span_index::find_last_by_id(&self.store, lane, id).ok().flatten()
                        .and_then(|r| serde_json::to_value(r).ok());
                    let Some(original) = original.as_ref().and_then(Value::as_object) else {
                        row["routed"] = json!(false);
                        continue;
                    };
                    let (key, shared) = crate::restroute::copy_key(lane, to, original);
                    let (field, want) = match &shared {
                        Some((digest, _)) => (crate::restroute::ROUTED_DIGEST, digest.as_str()),
                        None => (crate::restroute::ROUTED_ROW, id),
                    };
                    let copy_id = crate::post::keyed_id(SENDER, &key);
                    crate::span_index::find_last_by_id(&self.store, &crate::store::dm_room(to), &copy_id)
                        .ok().flatten().is_some_and(|copy| copy.from == SENDER
                            && copy.extra.get(field).and_then(Value::as_str) == Some(want))
                }
                _ => false,
            };
            row["routed"] = json!(delivered);
        }
        reading
    }

    /// Per-seat stat-validated backlog reading: serves unchanged complete readings with 0 file reads and updates `waited` to `now`.
    fn read_source_backlog(
        &self,
        seat: &str,
        asked: Option<&str>,
        scope: &crate::deliverable::Scope,
        now: f64,
        also: &[&str],
    ) -> Reading {
        let Some(asked_str) = asked.filter(|s| !s.is_empty()) else {
            return self.backlog.read(seat, asked, scope, now, also);
        };
        let mut others: Vec<String> = Vec::new();
        for other in also.iter().copied().filter(|s| !s.is_empty() && *s != asked_str) {
            if !others.iter().any(|o| o == other) {
                others.push(other.to_owned());
            }
        }
        let seat_key = seat.to_lowercase();
        let choice = match self.backlog.rooms().rooms(seat, scope) {
            Ok(choice) if choice.complete && choice.unfolded == 0 => choice,
            _ => {
                self.backlog_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&seat_key);
                return self.backlog.read(seat, Some(asked_str), scope, now, also);
            }
        };
        let mut listed = BTreeSet::new();
        let rooms: Vec<String> = choice.rooms.iter().filter(|r| listed.insert(r.as_str())).cloned().collect();
        let settings_key = self.backlog_settings_key();
        let scope_fp = self.backlog.rooms().fingerprint(scope);
        let before = self.backlog_input_stamps(seat, asked_str, &others, &rooms);
        if let Some(ref stamps) = before {
            let hit = {
                let cache = self.backlog_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.get(&seat_key).filter(|entry| {
                    entry.asked == asked_str
                        && entry.others == others
                        && entry.scope_fp == scope_fp
                        && entry.settings_key == settings_key
                        && entry.basis == choice.basis
                        && entry.rooms == rooms
                        && entry.stamps == *stamps
                }).map(|entry| entry.reading.clone())
            };
            if let Some(mut reading) = hit {
                reading.waited = reading.evidence.oldest_at.map(|o| (now - o).max(0.0));
                return reading;
            }
        }
        let reading = self.backlog.read(seat, Some(asked_str), scope, now, also);
        let cacheable = reading.why.is_none()
            && reading.evidence.bounded.is_empty()
            && reading.evidence.estate.0 == "complete";
        if cacheable {
            if let Some(stamps) = before {
                let still_settled = self.backlog_settings_key() == settings_key
                    && self.backlog_input_stamps(seat, asked_str, &others, &rooms).as_ref() == Some(&stamps);
                if still_settled {
                    let mut cache = self.backlog_cache.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() >= BACKLOG_CACHE_MAX && !cache.contains_key(&seat_key) {
                        cache.clear();
                    }
                    cache.insert(seat_key, CachedBacklog {
                        asked: asked_str.to_owned(),
                        others,
                        scope_fp,
                        settings_key,
                        rooms,
                        basis: choice.basis,
                        reading: reading.clone(),
                        stamps,
                    });
                    return reading;
                }
            }
        }
        self.backlog_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&seat_key);
        reading
    }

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
            let path = where_.join(&row.name);
            let body = match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // pruned between the listing and the read
                Ok(st) if st.file_type().is_file() => {
                    let stamp = crate::statkey::stamp_of(&st);
                    let settled = crate::statkey::is_settled(stamp);
                    if let Some(cached) = self.registry_cache.get(&path, stamp, settled) {
                        Some(cached)
                    } else {
                        match fleetd_infra::fs::read_regular(&path) {
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(_) => None,
                            Ok(bytes) => {
                                let parsed = serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object);
                                if let (true, Some(val)) = (settled, parsed.as_ref()) {
                                    self.registry_cache.put_settled(path, stamp, val.clone());
                                }
                                parsed
                            }
                        }
                    }
                }
                _ => None,
            }
            .unwrap_or_else(|| {
                blind = Some("beacon registry contains an unreadable row".to_owned());
                json!({"unreadable": true})
            });
            rows.entry(key).or_default().push(with(body, json!({"pid": row.pid, "seat": row.stem, "written": row.mtime})));
        }
        (rows, blind)
    }

    pub fn census(&self, selected: Option<&[String]>) -> Map<String, Value> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        self.census_at(selected, now)
    }

    pub fn census_at(&self, selected: Option<&[String]>, now: f64) -> Map<String, Value> {
        self.census_parted(selected, now, &mut crate::beaconpass::Parts::default())
    }

    /// [Beacons::census_at], each of its parts charged to `parts` (`census.registry`, `census.roster`, `census.walk`,
    /// and per seat `census.backlog` and `census.facts`): the attended pass's cost by part.
    pub fn census_parted(&self, selected: Option<&[String]>, now: f64, parts: &mut crate::beaconpass::Parts) -> Map<String, Value> {
        let (registered, reg_why) = parts.time("census.registry", || self.snapshot(selected, now));
        let (known, roster_failed) = parts.time("census.roster", || crate::roster::roster_checked(&self.store));
        let procs = parts.time("census.walk", || self.seats.procs());
        let mut current: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut current_of = |name: &str| -> Option<String> {
            current.entry(name.to_lowercase()).or_insert_with(|| self.seats.current_name(name)).clone()
        };
        let registered = fold_former_names(registered, &mut current_of);
        let registered_keys: BTreeSet<String> = registered.keys().cloned().collect();
        const ROSTER_QUIET_S: f64 = 900.0;
        let (mut admitted, seen, standing) = parts.time("census.roll", || {
            roll(&known, |name, row| crate::roster::last_seen(&self.store, name, row.as_object()), &registered_keys, &procs,
                 ROSTER_QUIET_S, ATTEND_GRACE_S, now)
        });
        // A guest between two sessions, and a seat with no window between two turns, beats, waits and runs nowhere, so the
        // roll drops it once it is quiet; the pass is what starts it next, so it is always read. The windowless ones are
        // named by the register: one that never opened chat by itself is on no roster.
        let guests = known.keys().filter(|n| self.seats.guest(n)).cloned();
        for name in guests.chain(self.seats.windowless()).filter(|n| registry::valid_name(n)) {
            if !admitted.iter().any(|n| n.eq_ignore_ascii_case(&name)) { admitted.push(name); }
        }
        let names: Vec<String> = selected.map_or_else(|| current_names_only(admitted, &mut current_of), <[String]>::to_vec);
        let complete = procs.complete;
        let mut result: Map<String, Value> = BUCKETS.iter().map(|(_, b)| ((*b).to_owned(), json!([])))
            .chain([
                ("seats", json!([])), ("unrolled", json!([])), ("no_beacon_probe", json!(reg_why)),
                ("roster_probe", if roster_failed { json!("roster UNKNOWN") } else { Value::Null }),
                ("live_probe", json!(complete)), ("agent_probe", json!(complete)), ("ghosts", json!([])),
                ("beacons", json!(0)), ("surplus", json!(0)), ("unreachable", json!([])), ("basic", json!(true)),
            ].into_iter().map(|(k, v)| (k.to_owned(), v)))
            .collect();
        let grace = UNDRAINED_S;
        let (mut all_ghosts, mut beacon_total, mut surplus) = (Vec::new(), 0usize, 0usize);
        let _rooms_pass = self.backlog.rooms().begin_pass();
        let mut seat_facts = self.seats.facts_pass();
        for seat in &names {
            let row = self.seat_row(seat, &registered, &known, &procs, reg_why.as_deref(), &seen, &standing, grace, now, parts, &mut *seat_facts, false);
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
        let card = reading(rows_of(&result, "seats"), complete, selected.is_some(), SURPLUS_FACTOR);
        result.insert("cardinality".into(), card);
        result
    }

    /// The census's light way: the word and why [`Beacons::census_at`] gives each of `names`, from the same seat row, for
    /// a read that may cost no more than a board. A seat at rest or held down is said at once; the rest are judged over
    /// the census duty 2 already holds, and only a seat that would read unreachable or unproven pays a walk made now. No
    /// room is read, so DEAF-IN-EFFECT is the one the census's last pass wrote on the roster; with the roster unread a
    /// covered seat therefore reads `None`.
    pub fn light(&self, names: &[String], now: f64) -> BTreeMap<String, Option<(String, String)>> {
        let mut out = BTreeMap::new();
        let mut awake: Vec<String> = Vec::new();
        for seat in names {
            let (word, why) = self.seats.rest(seat, now);
            let resting = if word.is_empty() {
                fleetd_seats::wake::rest::down_of(&self.seats.record(seat)).map(|d| ("RESTING".to_owned(), fleetd_seats::wake::rest::describe_down(&d)))
            } else {
                Some((word.to_owned(), why))
            };
            match resting {
                Some(said) => { out.insert(seat.clone(), Some(said)); }
                None => awake.push(seat.clone()),
            }
        }
        if awake.is_empty() { return out; }
        let (registered, reg_why) = self.snapshot(Some(&awake), now);
        let registered = fold_former_names(registered, &mut |name| self.seats.current_name(name));
        let (known, roster_failed) = crate::roster::roster_checked_shared(&self.store);
        // A census walked inside the last 2 seconds (e.g. milliseconds earlier by programs()/verdicts() in the same
        // capacity-board call, or freshly walked inside procs_held_with_age) is already fresh: re-walking /proc for
        // vacant/deaf seats doubles every capacity-board call from 16 MB to 32 MB.
        const FRESH_HELD_AGE: std::time::Duration = std::time::Duration::from_secs(2);
        let held = self.seats.procs_held_with_age(&awake);
        let held_stale = held.as_ref().is_some_and(|(_, age)| *age >= FRESH_HELD_AGE);
        let grace = UNDRAINED_S;
        let mut parts = crate::beaconpass::Parts::default();
        let mut judge = |seats: &[String], procs: &Procs| {
            let mut facts = self.seats.facts_pass();
            seats.iter().map(|seat| {
                let row = self.seat_row(seat, &registered, &known, procs, reg_why.as_deref(), &BTreeMap::new(), &BTreeSet::new(), grace, now, &mut parts, &mut *facts, true);
                (seat.clone(), (field(&row, "verdict").to_owned(), field(&row, "why").to_owned()))
            }).collect::<Vec<_>>()
        };
        let mut said: BTreeMap<String, (String, String)> = judge(&awake, &held.map(|(p, _)| p).unwrap_or_else(|| self.seats.procs())).into_iter().collect();
        let doubted: Vec<String> = said.iter()
            .filter(|(_, (word, _))| held_stale && !matches!(word.as_str(), "covered" | "WAKING" | "BUSY" | "DEAF-IN-EFFECT" | "RESTING"))
            .map(|(seat, _)| seat.clone())
            .collect();
        if !doubted.is_empty() {
            // A walk that did not complete is no evidence either way: the held judgement stands.
            let fresh = self.seats.procs();
            if fresh.complete {
                said.extend(judge(&doubted, &fresh));
            }
        }
        out.extend(said.into_iter().map(|(seat, said)| {
            let unread = roster_failed && said.0 == "covered";
            (seat, (!unread).then_some(said))
        }));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn seat_row(&self, seat: &str, registered: &BTreeMap<String, Vec<Value>>, known: &Map<String, Value>, procs: &Procs,
                reg_why: Option<&str>, seen: &BTreeMap<String, Option<f64>>, standing: &BTreeSet<String>, grace: f64, now: f64,
                parts: &mut crate::beaconpass::Parts, seat_facts: &mut dyn FnMut(&str) -> SeatFacts, light: bool) -> Value {
        let folded = seat.to_lowercase();
        let record = self.seats.record(seat);
        let mains: Vec<&Main> = procs.by_seat.iter().filter(|(k, _)| k.to_lowercase() == folded)
            .flat_map(|(_, rs)| rs.iter()).filter(|m| !m.child && !m.headless).collect();
        let sessions: BTreeSet<Option<&str>> = mains.iter().map(|m| m.session.as_deref()).collect();
        let roster_row = crate::roster::seat_row(seat, known).cloned().unwrap_or_default();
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
        // A `--follow` wait's rows reach a seat only through Claude Code's streaming Monitor; every other named program
        // takes its turn when a background task ends, which a follower never does, so for such a seat a live follower is a
        // beacon that cannot wake it. A record naming no program proves nothing either way.
        let names = fleetd_seats::recipe::arm_names(&record);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let one_shot = (!names.is_empty() && !fleetd_seats::wake::waiters::claude_program(&names))
            .then(|| own_arm(&self.settings, &record, seat).command);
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
                    Some(p) if unregistered => with(row, json!({"starttime": p.starttime})),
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
                    expired.push(with(item.clone(), json!({"lease_past": past})));
                }
                terminal.push(item);
            }
        }
        let blind = self.plane.as_ref().filter(|p| p.parked(seat)).map(|p| p.blind(seat)).unwrap_or_default();
        let blind_why = format!("its wait is parked on fleetd, and the scan cannot read past its position in {}: a row addressed to it there never rings", blind.join(", "));
        let native = self.plane.as_ref().is_some_and(|p| p.parked(seat));
        if live.is_empty() && native {
            let item = json!({"pid": null, "seat": seat, "state": "LIVE", "source": "fleetd", "origin": null});
            live.push(item.clone());
            beacons.push(item);
        }
        if !blind.is_empty() {
            for item in std::mem::take(&mut live) {
                let blinded = with(item.clone(), json!({"sink": "BLIND", "rooms": blind, "why": blind_why}));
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
        // A light read opens no room: the pass's standing DEAF-IN-EFFECT is held by `observe` below.
        let read = if light {
            Reading { waited: None, why: None, evidence: Evidence::default() }
        } else {
            let scope = crate::deliverable::seat_scope(&self.store, seat, now as i64);
            let also_refs: Vec<&str> = also.iter().map(String::as_str).collect();
            parts.time("census.backlog", || self.read_backlog_cached(seat, asked.as_deref(), &scope, now, &also_refs))
        };
        let evidence = evidence_json(&read.evidence);
        let origins: Vec<Value> = live.iter().map(|b| b.get("origin").cloned().unwrap_or(Value::Null)).collect();
        let mut arm_candidates: Vec<f64> = live.iter().filter_map(|b| num(b.get("armed"))).collect();
        if native {
            if let Some(at) = self.plane.as_ref().and_then(|p| p.waiter_epoch(seat)) {
                arm_candidates.push(at);
            }
        }
        let armed = arm_candidates.iter().copied().reduce(f64::min);
        let turn_at = self.seats.last_turn_for(seat, &record, asked.as_deref(), now);
        let owed_at = &read.evidence.owed_at;
        let names: Vec<String> = crate::roster::aliases_for(&self.store, seat).into_iter().collect();
        let restarting = crate::look::restarting(&self.store, seat);
        let kept: Vec<bool> = read.evidence.owed_rows.iter()
            .map(|row| row.as_object()
                .map(|m| {
                    // The service's note that an ask was closed rings nobody, as in the stop and the reach pass.
                    m.get("from").and_then(Value::as_str) != Some(crate::pending::ASK_CLOSE)
                        && !m.get("from").and_then(Value::as_str)
                            .is_some_and(|f| names.iter().any(|n| n.eq_ignore_ascii_case(crate::names::canonical(f).as_deref().unwrap_or(f))))
                        && crate::needs_act::needs_act(&self.settings, m, &names)
                        && (!crate::wait::is_service_sender(&self.settings, m)
                            || crate::wait::wake_kind_allowed(&self.settings, m.get("room").and_then(Value::as_str).unwrap_or(""), m, &names))
                        && (!restarting || crate::look::passes_restart(&self.store, &self.settings, seat, m, now))
                })
                .unwrap_or(true))
            .collect();
        let fresh_ats: Vec<f64> = owed_at.iter().copied().enumerate()
            .filter(|(i, _)| kept.get(*i).copied().unwrap_or(true)).map(|(_, at)| at).collect();
        let (fresh, _) = fresh_evidence(&fresh_ats, Some(grace), turn_at, armed);
        let mut alarm: Vec<(f64, &Value)> = owed_at.iter().copied().enumerate()
            .filter(|(i, _)| kept.get(*i).copied().unwrap_or(true) && fresh_row(owed_at[*i], turn_at, armed).is_some())
            .map(|(i, _)| (owed_at[i], &read.evidence.owed_rows[i]))
            .collect();
        alarm.sort_by(|a, b| a.0.total_cmp(&b.0));
        let pair = |row: &Value| json!([row["room"], row["id"]]);
        let age_of = alarm.first().map(|(at, _)| (now - at).max(0.0)).or(read.waited);
        let waited = if read.why.is_none() { age_of } else { None };
        let listing_failed = !procs.sources_listing_answered();
        let env_could_be_this_seat = procs.env_unreadable.iter()
            .any(|(_, _, word)| fleetd_seats::census::harness_matches_seat(word, &record));
        let blind = listing_failed || env_could_be_this_seat;
        let inputs = beacon::Inputs {
            live: !live.is_empty(), unknown: unknown.len(), blind, agent,
            agent_why: if agent == Some(true) { "a seat is home" } else { "no live agent of this seat" }.to_owned(),
            expired: !expired.is_empty(), sidechain: !live.is_empty() && origins.iter().all(|o| o.as_str() == Some("subagent")),
            busy: facts.busy.then(|| "its current turn is open".to_owned()), waited: waited.map(|w| w as i64),
            grace: Some(grace as i64), oldest: Some(named_row(alarm.first().map(|(_, row)| *row).or(read.evidence.oldest_row.as_ref()))),
            nonwaking: !nonwaking.is_empty(), expired_why: registry::terminal_reason(&expired), terminal_why: registry::terminal_reason(&terminal),
        };
        let (mut word, mut why) = beacon::verdict(&inputs, fresh);
        // A blind seat says unknown with the census's own reason, naming the process, never a fixed sentence.
        if blind && word == "UNPROVEN" {
            why = procs.blind_why();
        }
        if follow_held && word == "DEAF" {
            if let Some(follow_why) = &follow_why {
                why = format!("its live --follow wait cannot wake it: {follow_why}");
            }
        }
        // A SEAT ONLY ITS PANE WAKES is judged by its pane, never by a wait. A guest has no program here whatever the
        // census says of one (None while its last chat call is fresh, or on a walk that did not complete): it is always a
        // seat its row wakes, never a DEAF one the re-arm below types into.
        let guest = self.seats.guest(seat);
        let pane = guest || self.seats.hookless(&record);
        let mut pane_unread = Value::Null;
        let mut guest_again = None;
        if !guest && fleetd_seats::recipe::headless(&record) {
            // It has no pane to be deaf in, and between two turns no process either: its waiting rows start its next turn, and
            // the waker that starts it tells its lead of one that will not (`Beacons::turn`).
            (word, why) = ("covered".to_owned(), "it has no window: a waiting message starts its next turn".to_owned());
        } else if guest {
            // It has no process here to be deaf in, and between two sessions none there either: only its answers tell.
            // Its acks are in its room's own ack file, which the owed index does not fold as answers.
            let (acks, who) = (text(record.get("room")).map(|room| crate::pending::ack_map_shared(&self.store, room).0), seat.to_lowercase());
            let reach = guest_reach(self.typed_rows(seat), now, crate::reach::PANE_ANSWER_S, |row| {
                acks.as_ref().and_then(|map| map.get(row)).is_some_and(|by| by.contains_str(&who)) || crate::owedindex::answered(&self.store, seat, row)
            });
            (word, why, guest_again) = (reach.word.to_owned(), reach.why, reach.again);
            pane_unread = reach.unread.unwrap_or(Value::Null);
        } else if pane && agent.is_none() {
            // Neither a line typed into its pane nor the lack of one says anything of a program that did not read.
            (word, why) = ("UNPROVEN".to_owned(), "only its pane wakes it, and whether its program runs did not read".to_owned());
        } else if pane && procs.complete {
            let census_session = if mains.is_empty() { None } else { session.as_deref() };
            let mut from_live_process = false;
            let (psession, since, pwhy) = match self.seats.process_start(seat, &record) {
                Err(why) => (None, None, Some(why)),
                Ok(since) => match (self.seats.store_session(&record, since), census_session) {
                    (Some(Ok(sid)), _) => (Some(sid), Some(since), None),
                    (Some(Err(why)), _) => (None, Some(since), Some(why)),
                    (None, Some(sid)) => (Some(sid.to_owned()), Some(since), None),
                    (None, None) => match self.seats.live_process_session(seat, &record) {
                        Some(sid) => {
                            from_live_process = true;
                            (Some(sid), Some(since), None)
                        }
                        None => (None, Some(since), Some("no session of its live process is named".to_owned())),
                    },
                },
            };
            let store = &self.store;
            let (mut w, mut y, mut unread) = pane_reach(self.typed_rows(seat), agent, now, crate::reach::PANE_ANSWER_S,
                                            psession.as_deref(), since, pwhy.as_deref(),
                                            |sid| self.seats.turn_opened_for(seat, &record, sid, since, now),
                                            |sid| facts.busy.then(|| {
                                                let wrote = facts.pane_quiet_s.map(|quiet| now - quiet);
                                                [self.seats.last_turn_for(seat, &record, Some(sid), now), wrote].into_iter().flatten().reduce(f64::max)
                                            }).flatten(),
                                            |wake| crate::owedindex::answered(store, seat, wake));
            if w == "UNPROVEN" {
                let last_post = crate::owedindex::last_posted(store, seat);
                let wake_at = unread.as_ref().and_then(|u| num(u.get("at")));
                let answered_in_chat = !facts.busy && wake_at.is_some_and(|at| last_post.is_some_and(|p| p >= at - PANE_SKEW_S));
                if from_live_process || answered_in_chat {
                    w = "covered".to_owned();
                    y = match last_post {
                        Some(at) => format!("answers through its window (last row in chat {})", fleetd_infra::time::epoch_ts(at as i64)),
                        None => "answers through its window (no row in chat yet)".to_owned(),
                    };
                    unread = None;
                }
            }
            (word, why) = (w, y);
            pane_unread = unread.unwrap_or(Value::Null);
        }
        if live.is_empty() {
            if let Some(failure) = &facts.turn_failure { why = format!("{why}; {failure}"); }
        }
        let (rest_word, rest_why) = self.seats.rest(seat, now);
        let unrested = rest_word.is_empty();
        if !unrested { (word, why) = (rest_word.to_owned(), rest_why); }
        // A seat marked down takes no wake on purpose, as one at rest does: no alarm asks it to re-arm.
        else if let Some(down) = fleetd_seats::wake::rest::down_of(&record) {
            (word, why) = ("RESTING".to_owned(), fleetd_seats::wake::rest::describe_down(&down));
        }
        else if let Some((topic, ended)) = fleetd_seats::wake::rest::sleeping_expert(&record, now) {
            (word, why) = ("RESTING".to_owned(), format!("asleep with its goal ended at {ended}; a question opens it with `fleet expert ask {topic}`"));
        }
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
        if word == "DEAF" && !procs.complete && live.is_empty() && !env_could_be_this_seat {
            (word, why) = ("UNPROVEN".to_owned(), procs.blind_why());
        }
        let owed = !owed_at.is_empty();
        let row = json!({
            "seat": seat, "verdict": word, "why": why, "agent": agent, "live": live, "beacons": beacons,
            "seen": seen.get(seat).copied().flatten(), "standing": standing.contains(&folded),
            "unknown": unknown, "ghosts": ghosts, "nonwaking": nonwaking, "expired": expired, "terminal": terminal,
            "duplicates": live.len().saturating_sub(1), "waited": age_of, "undrained_unreadable": read.why,
            "undrained_row": alarm.first().map(|(_, row)| pair(row)), "undrained_fresh_rows": alarm.iter().map(|(_, row)| pair(row)).collect::<Vec<_>>(),
            "undrained_evidence": evidence, "undrained_fresh": fresh, "undrained_hygiene": owed && !fresh,
            "owners": origins, "unattributed": origins.iter().filter(|o| !matches!(o.as_str(), Some("main" | "subagent"))).count(),
            "unlistable": !procs.complete, "pause": null, "rearm": null, "pane_woken": pane, "pane_unread": pane_unread,
        });
        let mut row = row;
        if row["verdict"] == "RESTING" && fleetd_seats::wake::rest::sleeping_expert(&record, now).is_some() {
            row["undrained_evidence"]["owed_quiet"] = json!(self.quiet_for_sleeper(&names, &read.evidence.owed_rows));
            if let Some(until) = record.get("expert").and_then(|mark| num(mark.get("until"))).filter(|_| unrested) {
                row["rest_since"] = json!(until);
            }
        }
        if let Some(id) = guest_again { row["guest_again"] = json!(id); }
        let prior = roster_row.get("attendance");
        if let Some(pair) = prior.and_then(|a| a.get("undrained_row")).and_then(Value::as_array).filter(|a| a.len() == 2) {
            if let (Some(room), Some(id)) = (pair[0].as_str(), pair[1].as_str()) {
                if let Ok(Some(full)) = crate::span_index::find_last_by_id(&self.store, room, id) {
                    let mut full_row = crate::render::Row::new();
                    full_row.insert("text".into(), Value::String(full.text.unwrap_or_default()));
                    full_row.insert("from".into(), Value::String(full.from.clone()));
                    if full.from == crate::pending::ASK_CLOSE
                        || crate::needs_act::own_fyi_declaration(&full_row) && !crate::needs_act::urgent_over_fyi(&self.settings, &full_row) {
                        row["undrained_asks_nothing"] = json!(true);
                    }
                }
            }
        }
        observe(row, prior)
    }

    /// In step with `rows`: true for a row a sleeping expert's lead is owed no word of. The owner's own row always
    /// counts. Any other counts while it asks the seat something ([`crate::needs_act::asks_nothing`]), nobody but its
    /// sender has answered it and its meeting is not closed. A row whose whole text does not read counts.
    fn quiet_for_sleeper(&self, names: &[String], rows: &[Value]) -> Vec<bool> {
        let closed = crate::owedindex::closed_melds(&self.store, rows.iter().filter_map(|r| r["room"].as_str()).collect());
        rows.iter().map(|owed| {
            let (room, id) = (owed["room"].as_str().unwrap_or_default(), owed["id"].as_str().unwrap_or_default());
            let whole = crate::span_index::find_last_by_id(&self.store, room, id).ok().flatten().and_then(|r| serde_json::to_value(r).ok());
            let Some(row) = whole.as_ref().or(Some(owed)).and_then(Value::as_object) else { return false };
            !crate::needs_act::owner_message(row, &self.settings)
                && (crate::needs_act::asks_nothing(&self.settings, row, room, names)
                    || closed.contains(room)
                    || crate::owedindex::answered_by_another(&self.store, owed["from"].as_str().unwrap_or_default(), id))
        }).collect()
    }

    fn typed_rows(&self, seat: &str) -> Result<Map<String, Value>, String> {
        let path = self.store.chat_dir.join("state").join("panewake").join(format!("{}.json", slug(seat)));
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(st) if st.file_type().is_file() => Some(st),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            _ => None,
        };
        if let Some(st) = meta {
            let stamp = crate::statkey::stamp_of(&st);
            let settled = crate::statkey::is_settled(stamp);
            if let Some(cached) = self.panewake_cache.get(&path, stamp, settled) {
                return Ok(cached);
            }
            let bytes = match fleetd_infra::fs::read_regular(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
                Err(e) => return Err(format!("its pane-wake ledger {} did not read ({e})", path.display())),
            };
            let rows = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|d| d.get("rows").and_then(Value::as_object).cloned())
                .ok_or_else(|| format!("its pane-wake ledger {} holds no rows map", path.display()))?;
            if settled {
                self.panewake_cache.put_settled(path, stamp, rows.clone());
            }
            return Ok(rows);
        }
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("its pane-wake ledger {} did not read ({e})", path.display())),
        };
        serde_json::from_slice::<Value>(&bytes).ok().and_then(|d| d.get("rows").and_then(Value::as_object).cloned())
            .ok_or_else(|| format!("its pane-wake ledger {} holds no rows map", path.display()))
    }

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
            render_with(&rep, &arm_recipes(&self.settings), Some(self.seats.as_ref()), Some(&self.settings))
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

    fn as_procs(census: &fleetd_seats::census::Census) -> Procs {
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
        let env_unreadable = census.env_unreadable.iter().filter_map(|(pid, why, kind)| {
            let pid = u64::try_from(*pid).ok()?;
            Some((pid, why.clone(), kind.as_word().unwrap_or("vendor").to_owned()))
        }).collect();
        let listing_failed = !census.sources.get(&fleetd_seats::census::Source::ProcListing).is_none_or(|s| s.answered());
        Procs { by_seat, waiters, unproven, lineage, complete: census.complete(), env_unreadable, listing_failed }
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

    /// Reuse `SeatsDuty`'s shared TTL census cache for `self.proc.root`, so periodic passes
    /// (`stack-fab`, the light read) do not walk `/proc` a second time right after `SeatsDuty`
    /// already walked it. Still runs `held_pids_gone` so freshly dead PIDs refresh immediately.
    fn shared_cached_census_with_age(
        &self,
        extra_comms: &[&str],
        check_seats: &[&str],
    ) -> Option<HeldCensus> {
        let mut opts = self.seats.walk_options();
        for c in extra_comms {
            opts.vendored.extend(fleetd_seats::census::names_of(c));
        }
        let (c, age) = self.seats.walk_census_cached_at_with_age(&self.proc.root, &opts);
        // Keep the time and vendor set of this walk. A second register pass can see a CLI this census never saw.
        let at = std::time::Instant::now().checked_sub(age)?;
        (!check_seats.iter().any(|s| Self::held_pids_gone(&self.proc, &c, s)))
            .then(|| HeldCensus { at, vendored: opts.vendored, census: Arc::new(c) })
    }

    fn shared_cached_census(&self, extra_comms: &[&str], check_seats: &[&str]) -> Option<Arc<fleetd_seats::census::Census>> {
        self.shared_cached_census_with_age(extra_comms, check_seats).map(|held| held.census)
    }

    fn cached_census(&self, seat: &str, need_comm: Option<&str>) -> Arc<fleetd_seats::census::Census> {
        let candidate = self.lock_held().as_ref().and_then(|h| {
            (h.at.elapsed() < DOWN_VERDICT_CENSUS_TTL && need_comm.is_none_or(|c| h.vendored.contains(c))).then(|| Arc::clone(&h.census))
        });
        if let Some(c) = candidate.filter(|c| !Self::held_pids_gone(&self.proc, c, seat)) { return c; }
        let extra: Vec<&str> = need_comm.into_iter().collect();
        if let Some(c) = self.shared_cached_census(&extra, &[seat]) {
            return c;
        }
        self.walk(need_comm, true)
    }

    fn seat_census(&self, seat: &str) -> Arc<fleetd_seats::census::Census> {
        let need_comm = self.seats.seat_record(seat).ok().flatten()
            .and_then(|rec| fleetd_seats::recipe::vendor_comm(&rec));
        self.cached_census(seat, need_comm.as_deref())
    }

    fn census_for_seats(&self, seats: &[String]) -> Arc<fleetd_seats::census::Census> {
        let mut needed: Vec<String> = Vec::new();
        for seat in seats {
            if let Some(comm) = self
                .seats
                .seat_record(seat)
                .ok()
                .flatten()
                .and_then(|rec| fleetd_seats::recipe::vendor_comm(&rec))
            {
                if !needed.contains(&comm) {
                    needed.push(comm);
                }
            }
        }
        let candidate = self.lock_held().as_ref().and_then(|h| {
            (h.at.elapsed() < DOWN_VERDICT_CENSUS_TTL
                && needed.iter().all(|c| h.vendored.contains(c)))
            .then(|| Arc::clone(&h.census))
        });
        if let Some(c) = candidate.filter(|c| !seats.iter().any(|s| Self::held_pids_gone(&self.proc, c, s))) {
            return c;
        }
        let extra: Vec<&str> = needed.iter().map(String::as_str).collect();
        let check: Vec<&str> = seats.iter().map(String::as_str).collect();
        if let Some(c) = self.shared_cached_census(&extra, &check) {
            return c;
        }
        let mut vendored = self.seats.vendor_comms();
        for c in &needed {
            vendored.extend(fleetd_seats::census::names_of(c));
        }
        self.walk_with_vendored(vendored, true)
    }

    /// A census walked now (and held for the next reader), never the held one. A walk that did not complete replaces the
    /// held census only when `keep_incomplete` (the cache's own refresh, as before): a DOWN check's confirming walk that
    /// fails must not leave every later reader an incomplete census.
    fn walk_now(&self, need_comm: Option<&str>) -> Arc<fleetd_seats::census::Census> { self.walk(need_comm, false) }

    fn walk(&self, need_comm: Option<&str>, keep_incomplete: bool) -> Arc<fleetd_seats::census::Census> {
        let mut vendored = self.seats.vendor_comms();
        if let Some(c) = need_comm { vendored.extend(fleetd_seats::census::names_of(c)); }
        self.walk_with_vendored(vendored, keep_incomplete)
    }

    fn walk_with_vendored(
        &self,
        vendored: std::collections::BTreeSet<String>,
        keep_incomplete: bool,
    ) -> Arc<fleetd_seats::census::Census> {
        // Filed under each seat's current name, as every duty reader's census is: a seat renamed while it ran keeps its
        // former name in its environ, and a walk filed by that name split its process from its waiter.
        let walk_opts = fleetd_seats::census::WalkOptions {
            vendored: vendored.clone(),
            state_dir: Some(self.state_root.clone()),
            global_dir: Some(self.global_dir.clone()),
            ..Default::default()
        };
        let raw = fleetd_seats::census::walk(&self.proc, &walk_opts);
        if self.proc.root == Path::new("/proc") && raw.complete() {
            fleetd_seats::census_cache::put_shared_proc_census(&walk_opts, &raw);
        }
        let walked = Arc::new(self.seats.by_current_names(raw));
        if keep_incomplete || walked.complete() {
            *self.lock_held() = Some(HeldCensus { at: std::time::Instant::now(), vendored, census: Arc::clone(&walked) });
        }
        walked
    }
}

impl SeatSide for SeatsReads {
    fn review_duty(&self) -> Option<&fleetd_seats::SeatsDuty> { Some(&self.seats) }

    fn procs(&self) -> Procs { Self::as_procs(&self.walk(None, true)) }

    fn procs_held(&self, seats: &[String]) -> Option<Procs> {
        self.procs_held_with_age(seats).map(|(p, _)| p)
    }

    fn procs_held_with_age(&self, seats: &[String]) -> Option<(Procs, std::time::Duration)> {
        let comms: Vec<String> = seats.iter().filter_map(|s| fleetd_seats::recipe::vendor_comm(&self.record(s))).collect();
        let extra: Vec<&str> = comms.iter().map(String::as_str).collect();
        let check: Vec<&str> = seats.iter().map(String::as_str).collect();
        let held = self.shared_cached_census_with_age(&extra, &check)?;
        let answer = (Self::as_procs(&held.census), held.at.elapsed());
        *self.lock_held() = Some(held);
        Some(answer)
    }

    fn record(&self, seat: &str) -> Map<String, Value> { self.seats.seat_record(seat).ok().flatten().unwrap_or_default() }

    fn current_name(&self, name: &str) -> Option<String> { self.seats.current_name_of()(name)?.ok() }

    fn down_verdict(&self, seat: &str) -> Option<(String, Option<bool>, Map<String, Value>)> {
        // A guest between two sessions has no program anywhere, nor a seat with no window between two turns, and a row still
        // reaches them.
        if self.guest(seat) { return None; }
        let rec = self.seats.seat_record(seat).ok().flatten()?;
        if fleetd_seats::recipe::headless(&rec) { return None; }
        let need_comm = fleetd_seats::recipe::vendor_comm(&rec);
        let census = self.cached_census(seat, need_comm.as_deref());
        let (v, facts) = self.seats.verdict_lazy_with(seat, &census, &self.proc.root).ok()?;
        let down = |s: &str| matches!(s, fleetd_seats::state::CRASHED | fleetd_seats::state::GONE);
        if !down(v.state) { return None; }
        // A DOWN claim stands on a census walked now. The held census answers every live seat cheaply, but a process that
        // started after it was walked is not in it (held_pids_gone only sees pids it already holds), so a seat relaunched
        // within the hold read Crashed beside its own running process. Only a DOWN verdict pays this walk. A walk that
        // cannot complete (an unreadable /proc) is no evidence either way, and the held verdict stands.
        let fresh = self.walk_now(need_comm.as_deref());
        let (v, facts) = if fresh.complete() {
            if fresh.by_seat.get(seat).is_some_and(|p| !p.is_empty()) { return None; }
            self.seats.verdict_lazy_with(seat, &fresh, &self.proc.root).ok()?
        } else { (v, facts) };
        let saved = match facts.saved { fleetd_seats::Fact::Bool(b) => Some(b), _ => None };
        down(v.state).then(|| (v.state.to_owned(), saved, rec))
    }

    fn seat_verdict(&self, seat: &str) -> Result<(String, String), String> {
        let census = self.seat_census(seat);
        let (v, _) = self.seats.verdict_lazy_with(seat, &census, &self.proc.root)?;
        Ok((v.state.to_owned(), v.reason))
    }

    fn seat_verdict_pass(&self, seats: &[String]) -> BTreeMap<String, Result<(String, String), String>> {
        if seats.is_empty() {
            return BTreeMap::new();
        }
        let census = self.census_for_seats(seats);
        let mut pass = self.seats.verdict_lazy_pass();
        seats
            .iter()
            .map(|seat| {
                let res = self
                    .seats
                    .verdict_lazy_with_pass(seat, &census, &self.proc.root, &mut pass)
                    .map(|(v, _)| (v.state.to_owned(), v.reason));
                (seat.clone(), res)
            })
            .collect()
    }

    fn holder_liveness(&self, holder: &str, session: Option<&str>) -> String {
        let mut pass = self.holder_liveness_pass();
        pass(holder, session)
    }

    fn holder_liveness_pass(&self) -> HolderLivenessPass<'_> {
        let mut check = self.seats.holder_liveness_fn(&self.proc.root);
        let mut censuses: std::collections::HashMap<String, Arc<fleetd_seats::census::Census>> = std::collections::HashMap::new();
        Box::new(move |holder, session| {
            let census = censuses
                .entry(holder.to_owned())
                .or_insert_with(|| self.seat_census(holder));
            if session.filter(|s| !s.is_empty()).is_some_and(|sid| {
                census.rows.iter().any(|r| !r.child && !r.headless && r.session.as_deref() == Some(sid))
            }) {
                return "live".into();
            }
            check(holder, census).unwrap_or("unknown").to_owned()
        })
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
                pane_quiet_s: facts.pane_quiet_s,
                turn_failure: (turn == Some(fleetd_seats::state::TURN_ERRORED))
                    .then_some(facts.turn_detail)
                    .flatten()
                    .filter(|w| w.starts_with(fleetd_seats::state::PROVIDER_FAILURE_PREFIX)),
            }
        })
    }

    fn cached_census_for(&self, seat: &str) -> Option<Arc<fleetd_seats::census::Census>> {
        let need_comm = self.seats.seat_record(seat).ok().flatten()
            .and_then(|rec| fleetd_seats::recipe::vendor_comm(&rec));
        self.lock_held()
            .as_ref()
            .and_then(|h| (h.at.elapsed() < DOWN_VERDICT_CENSUS_TTL && need_comm.as_deref().is_none_or(|c| h.vendored.contains(c))).then(|| Arc::clone(&h.census)))
            .filter(|c| !Self::held_pids_gone(&self.proc, c, seat))
    }

    fn prove(&self, pid: u64) -> Option<Proof> { self.prove_for_seat(pid, &[]) }

    fn prove_for_seat(&self, pid: u64, seat_pids: &[i32]) -> Option<Proof> {
        prove_waiter(&self.proc, pid, seat_pids)
    }

    fn alive(&self, row: &Value) -> bool { registry::alive(row, &self.proc.root) }

    fn rest(&self, seat: &str, now: f64) -> (&'static str, String) {
        fleetd_seats::wake::policy::census_rest_word(&fleetd_seats::wake::read::rest_record(&self.global_dir, seat), now, &fleetd_seats::wake::rest::owner_names(&self.global_dir))
    }

    fn hookless(&self, record: &Map<String, Value>) -> bool {
        record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::fleet_wakes(h, Some(record)))
    }

    fn windowless(&self) -> Vec<String> {
        self.seats.records().map(|all| all.into_iter().filter(|(_, record)| fleetd_seats::recipe::headless(record)).map(|(seat, _)| seat).collect()).unwrap_or_default()
    }
    fn guest(&self, seat: &str) -> bool { self.seats.guest_sessions(seat).is_some() }
    fn guest_reads_itself(&self, seat: &str) -> bool { self.seats.guest_sessions(seat) == Some(0) }
    fn guest_on_our_key(&self, seat: &str) -> bool { self.seats.guest_on_our_key(seat) }

    fn last_turn(&self, session: Option<&str>, now: f64) -> Option<f64> {
        let (call, opened, ended) = fleetd_seats::gather::hook_edges(&self.global_dir, session?, now)?;
        [call, opened, ended].into_iter().flatten().reduce(f64::max)
    }
    fn last_turn_for(&self, seat: &str, record: &Map<String, Value>, session: Option<&str>, now: f64) -> Option<f64> {
        let sid = session?;
        let hook = self.last_turn(Some(sid), now);
        let grok = self.grok_last_active(seat, record, sid, now);
        [hook, grok].into_iter().flatten().reduce(f64::max)
    }
    fn turn_opened(&self, session: &str, now: f64) -> Result<Option<f64>, String> {
        fleetd_seats::gather::hook_edges(&self.global_dir, session, now)
            .map(|(_, opened, _)| opened)
            .ok_or_else(|| format!("no hook record of its live session {session} reads"))
    }
    /// When the live run's newest turn opened: fresh hook edge (`>= since - PANE_SKEW_S`) or Grok's
    /// `<grok-home>/agent-host/sessions/<SID>/grok-last-active-at`; `Err` when neither reads for this live run
    /// (never `Ok` of a stale pre-start hook edge).
    fn turn_opened_for(
        &self,
        seat: &str,
        record: &Map<String, Value>,
        session: &str,
        since: Option<f64>,
        now: f64,
    ) -> Result<Option<f64>, String> {
        let fresh = |at: f64| since.is_none_or(|s| at >= s - PANE_SKEW_S);
        let hook = fleetd_seats::gather::hook_edges(&self.global_dir, session, now)
            .and_then(|(_, opened, _)| opened)
            .filter(|&at| fresh(at));
        let grok = self.grok_last_active(seat, record, session, now).filter(|&at| fresh(at));
        match [hook, grok].into_iter().flatten().reduce(f64::max) {
            Some(at) => Ok(Some(at)),
            None => Err("its turns do not read".to_owned()),
        }
    }

    fn process_start(&self, seat: &str, record: &Map<String, Value>) -> Result<f64, String> {
        let (_, start) = self.live_main(seat, record)?;
        fleetd_seats::census::started_at(&self.proc.root, start)
            .ok_or_else(|| "no live process of it is proved".to_owned())
    }

    fn live_process_session(&self, seat: &str, record: &Map<String, Value>) -> Option<String> {
        let (pid, _) = self.live_main(seat, record).ok()?;
        fleetd_seats::wake::boot::live_sessions(&self.proc.root, pid)
            .and_then(|ids| ids.into_iter().next())
            .or_else(|| fleetd_seats::wake::boot::argv_session(&self.proc.root, pid))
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

impl SeatsReads {
    /// The seat's ONE live main `(pid, starttime)`, from the census else its verified `session_pid`.
    fn live_main(&self, seat: &str, record: &Map<String, Value>) -> Result<(i32, u64), String> {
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
        mains.into_iter().next().ok_or_else(|| "no live process of it is proved".to_owned())
    }

    /// `<grok-home>` (`GROK_HOME`, else `HOME/.grok`) for a Grok seat, from its live process's environ else its
    /// record's `agent_cmd`; never the coordinator's ambient `$HOME`.
    fn grok_home(&self, seat: &str, record: &Map<String, Value>) -> Option<PathBuf> {
        if !fleetd_seats::recipe::program_row(record).is_some_and(|f| f.name == "grok") {
            return None;
        }
        use fleetd_seats::census::ProcFs;
        let proc_env = self.live_main(seat, record).ok()
            .and_then(|(pid, _)| self.proc.file(pid, "environ").ok())
            .map(|raw| fleetd_seats::wake::waiters::env_of(&raw));
        let cmd_env = record.get("agent_cmd").and_then(Value::as_str).map(fleetd_seats::recipe::launch_env);
        let lookup = |key: &str| -> Option<String> {
            proc_env.as_ref().and_then(|e| e.get(key).cloned())
                .filter(|v| v.starts_with('/'))
                .or_else(|| cmd_env.as_ref().and_then(|pairs| {
                    pairs.iter().rev().find(|(k, v)| k == key && v.starts_with('/')).map(|(_, v)| v.clone())
                }))
        };
        if let Some(dir) = lookup("GROK_HOME") {
            return Some(PathBuf::from(dir));
        }
        lookup("HOME").map(|home| Path::new(&home).join(".grok"))
    }

    /// `<grok-home>/agent-host/sessions/<SID>/grok-last-active-at`, parsed as RFC 3339 UTC epoch seconds.
    /// `None` for any non-Grok seat, invalid session name, missing/non-regular/oversized/corrupt file, or future stamp.
    fn grok_last_active(&self, seat: &str, record: &Map<String, Value>, session: &str, now: f64) -> Option<f64> {
        let mut comps = Path::new(session).components();
        if !matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None)) {
            return None;
        }
        let path = self.grok_home(seat, record)?.join("agent-host").join("sessions").join(session).join("grok-last-active-at");
        std::fs::symlink_metadata(&path).ok().filter(|m| m.is_file() && m.len() <= 128)?;
        let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        let at = fleetd_infra::time::UtcTimestamp::parse_rfc3339(text)?.as_unix_f64();
        (at.is_finite() && at <= now + 60.0).then_some(at)
    }
}

impl Beacons {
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
        fn facts(&self, _seat: &str) -> SeatFacts { SeatFacts { agent: Some(true), ..SeatFacts::default() } }
        fn prove(&self, pid: u64) -> Option<Proof> { self.proofs.get(&pid).cloned() }
        fn alive(&self, row: &Value) -> bool { row.get("pid").and_then(Value::as_u64).is_some_and(|p| self.proofs.contains_key(&p)) }
        fn rest(&self, _seat: &str, _now: f64) -> (&'static str, String) { ("", String::new()) }
        fn hookless(&self, record: &Map<String, Value>) -> bool {
            record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::fleet_wakes(h, Some(record)))
        }
        fn last_turn(&self, _session: Option<&str>, _now: f64) -> Option<f64> { None }
        fn turn_opened(&self, _session: &str, _now: f64) -> Result<Option<f64>, String> { Ok(None) }
        fn process_start(&self, _seat: &str, _record: &Map<String, Value>) -> Result<f64, String> { Err("unused".into()) }
    }

    fn make_record(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn arm_recipes_constant_is_applied_in_remedy_lines() {
        let recipes = vec!["*=fleet chat wait --seat {seat}".to_owned(), "agy=fleet chat wait --seat {seat} | cat".to_owned()];
        let mut rep = Map::new();
        rep.insert("deaf".into(), json!([{"seat": "neon", "why": "no waiter", "harness": "agy"}]));
        let lines = detail_lines_with(&rep, &recipes, None, None);
        assert!(
            lines.iter().any(|l| l.contains("`fleet chat wait --seat neon | cat`")),
            "expected custom agy recipe template in DEAF remedy, got {lines:?}"
        );
    }

    #[test]
    fn live_census_render_emits_the_one_shot_remedy_for_deaf_and_misrouted_claude_seats_under_shipped_defaults() {
        let root = std::env::temp_dir().join(format!("fleetd-arm-e2e-{}-{}", std::process::id(), ARM_SEQ.fetch_add(1, Ordering::Relaxed)));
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
        records.insert("held-native".into(), make_record(json!({"seat": "held-native", "harness": "claude-native", "session": "s-held"})));
        let mut proofs = BTreeMap::new();
        proofs.insert(4242, Proof { seat: "sub-native".into(), starttime: 77, sink: Sink::Wakes });

        let seats = Arc::new(StubSeats { records, proofs });
        // No override of beacons.arm_recipes: must read the shipped_fleet.json default. Fleet's hook waits for held-native
        // alone; the others run their own wait and keep their command.
        std::fs::write(global.join("settings.json"), json!({"chat.hook_wait": ["*", "-neon-native", "-kimi-proxy", "-sub-native"]}).to_string()).unwrap();
        let beacons = Beacons::new(store.clone(), Settings::new(&global), seats.clone(), &proc_dir);

        let native_rep = beacons.census(Some(&["neon-native".into()]));
        let native_rendered = render_with(&native_rep, &arm_recipes(&beacons.settings), Some(seats.as_ref()), Some(&beacons.settings)).join("\n");
        assert!(
            native_rendered.contains("DEAF SEAT neon-native")
                && native_rendered.contains("`fleet chat wait --seat neon-native --replace` in background"),
            "census() -> render_with() for DEAF claude-native seat must emit the one-shot remedy; got:\n{native_rendered}"
        );
        assert!(!native_rendered.contains("Monitor(") && !native_rendered.contains("--follow"), "no Monitor teaching: {native_rendered}");

        let native_out = beacons.serve(&["--seat".into(), "neon-native".into()]).lines.join("\n");
        assert!(
            native_out.contains("DEAF SEAT neon-native")
                && native_out.contains("`fleet chat wait --seat neon-native --replace` in background"),
            "DEAF claude-native seat must emit the one-shot remedy under shipped defaults; got:\n{native_out}"
        );

        let held_out = beacons.serve(&["--seat".into(), "held-native".into()]).lines.join("\n");
        assert!(
            held_out.contains("DEAF SEAT held-native") && held_out.contains("Fleet starts its wait again with the next line it types.")
                && !held_out.contains("must re-arm") && !held_out.contains("fleet chat wait"),
            "a seat Fleet waits for is asked to arm nothing; got:\n{held_out}"
        );

        let proxy_out = beacons.serve(&["--seat".into(), "kimi-proxy".into()]).lines.join("\n");
        assert!(
            proxy_out.contains("DEAF SEAT kimi-proxy")
                && proxy_out.contains("`fleet chat wait --seat kimi-proxy --replace` in background"),
            "DEAF claude-proxy (morph-kimi) seat must emit the one-shot remedy under shipped defaults; got:\n{proxy_out}"
        );
        assert!(!proxy_out.contains("Monitor(") && !proxy_out.contains("--follow"), "no Monitor teaching: {proxy_out}");

        let misrouted_out = beacons.serve(&["--seat".into(), "sub-native".into()]).lines.join("\n");
        assert!(
            misrouted_out.contains("MISROUTED SEAT sub-native")
                && misrouted_out.contains("`fleet chat wait --seat sub-native --replace` in background"),
            "MISROUTED claude-native seat must emit the one-shot remedy under shipped defaults; got:\n{misrouted_out}"
        );
        assert!(!misrouted_out.contains("Monitor(") && !misrouted_out.contains("--follow"), "no Monitor teaching: {misrouted_out}");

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

    pub(super) fn proc_stat_line(pid: i32, comm: &str, ppid: i32, session: i32, start: u64) -> String {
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

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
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

        // A process that starts after the held walk is no DOWN: the claim is confirmed on a census walked now. Before the
        // cure this read the held census, which never saw the pid.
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

    /// The fresh walk knows its own fleet home, as the shared held one does: a waiter another fleet on the box has for
    /// a seat of the same name is not this seat's.
    #[test]
    fn a_fresh_walk_counts_no_waiter_of_another_fleet_home() {
        let root = std::env::temp_dir().join(format!("g5-two-homes-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let (ours, theirs, proc_dir) = (root.join("one/.fleet"), root.join("two/.fleet"), root.join("proc"));
        let _guard = CleanProc { root: root.clone(), proc_dir: proc_dir.clone() };
        let global = ours.join("_global");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&theirs).unwrap();
        let sock = root.join("sock");
        let _held = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        for (pid, home) in [(3048301, &ours), (3048302, &theirs)] {
            let dir = proc_dir.join(pid.to_string());
            fs::create_dir_all(dir.join("fd")).unwrap();
            fs::write(dir.join("stat"), proc_stat_line(pid, "fleet", 1, pid, 33_466_846)).unwrap();
            fs::write(dir.join("cmdline"), b"fleet\0chat\0wait\0--seat\0seat-a\0").unwrap();
            fs::write(dir.join("environ"), format!("FLEET_HOME={}\0", home.display())).unwrap();
            symlink(&sock, dir.join("fd/1")).unwrap();
        }
        let duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, None));
        let reads = SeatsReads::new(duty, &global, &global, &proc_dir);
        assert_eq!(reads.walk_now(None).waiters.get("seat-a"), Some(&vec![3048301]));
    }

    #[test]
    fn census_parted_catches_up_owed_index_once_across_all_seats() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-beacon-owed-once-{}-{}",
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

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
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

    #[test]
    fn held_dm_requires_a_durable_copy_even_on_a_warm_census() {
        use crate::store::dm_room;
        let root = std::env::temp_dir().join(format!("held-dm-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat = global.join("chat");
        let proc_dir = root.join("proc");
        let _clean = CleanProc { root: root.clone(), proc_dir: proc_dir.clone() };
        fs::create_dir_all(chat.join("dm")).unwrap();
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let lane = dm_room("seat-a");
        let dm = json!({"id":"aa0000000011", "from":"peer", "dm":"seat-a", "to":["seat-a"],
                        "ts":"2026-12-13T17:00:01Z", "text":"@seat-a help", "routed_to":"lead-seat"});
        fs::write(store.room_path(&lane), format!("{dm}\n")).unwrap();
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat)));
        let reads = Arc::new(SeatsReads::new(duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store.clone(), Settings::new(&global), reads, &proc_dir);
        let scope = crate::deliverable::seat_scope(&store, "seat-a", 1_797_183_500);
        let pass = |latch: &Map<String, Value>| {
            let r = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_500.0, &[]);
            assert_eq!(r.evidence.owed_rows.len(), 1, "{r:?}");
            let row = json!({"seat":"seat-a", "verdict":"RESTING", "rest_since":100.0, "undrained_evidence":evidence_json(&r.evidence)});
            crate::deafwake::plan_held(&[row], latch, 1_797_183_500.0).1
        };
        // A routed row already paged this episode. The next DM's intent alone must page once.
        let mut latch = Map::new();
        latch.insert("held:seat-a".into(), json!({"rest":100.0,"newest":200.0,"unrouted":0}));
        let due = pass(&latch);
        assert_eq!(due.len(), 1, "missing copy must page");
        assert_eq!(due[0].unrouted, 1);
        let mut told = latch.clone();
        told["held:seat-a"]["unrouted"] = json!(1);
        told["held:seat-a"]["unrouted_newest"] = json!(due[0].unrouted_newest);
        assert!(pass(&told).is_empty());
        // Only the target lane changes. The real writer's late copy must now suppress a second page.
        crate::restroute::deliver(&store, &lane, dm.as_object().unwrap()).unwrap().unwrap();
        assert!(pass(&latch).is_empty(), "durable copy must count on a cache hit");
        assert!(pass(&latch).is_empty());
        let target = store.room_path(&dm_room("lead-seat"));
        let mut wrong: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        wrong["routed_row"] = json!("another-original");
        fs::write(&target, format!("{wrong}\n")).unwrap();
        assert_eq!(pass(&latch).len(), 1, "the keyed id alone is not proof");
        // A service's notice that another seat got first: one shared copy proves this second original too.
        fs::remove_file(&target).unwrap();
        let mut second = dm.clone();
        second["origin"] = json!("fleetd");
        let mut first = second.clone();
        (first["id"], first["dm"], first["to"], first["text"]) = (json!("aa0000000010"), json!("seat-b"), json!(["seat-b"]), json!("@seat-b help"));
        fs::write(store.room_path(&lane), format!("{second}\n")).unwrap();
        let _again = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        for original in [&first, &second] {
            let from_lane = dm_room(original["dm"].as_str().unwrap());
            crate::restroute::deliver(&store, &from_lane, original.as_object().unwrap()).unwrap().unwrap();
        }
        assert!(pass(&latch).is_empty(), "the second original counts as handed over");
        assert_eq!(fs::read_to_string(&target).unwrap().lines().count(), 1, "one copy");
    }

    #[test]
    fn a_sleeping_experts_held_page_names_only_rows_that_ask_it() {
        let root = std::env::temp_dir().join(format!("held-sleeper-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let (global, chat, proc_dir) = (root.join("_global"), root.join("_global").join("chat"), root.join("proc"));
        let _clean = CleanProc { root: root.clone(), proc_dir: proc_dir.clone() };
        fs::create_dir_all(chat.join("dm")).unwrap();
        fs::create_dir_all(global.join("seats")).unwrap();
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let now = 1_797_183_500.0;
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let rec = json!({"seat": "expert-a", "harness": "claude", "ts": "2026-12-13T16:00:00Z",
            "session": "11111111-1111-1111-1111-111111111101", "stopped": {"by": "expert-a", "at": "2026-12-13T16:00:00Z"},
            "expert": {"topic": "the front", "sid": "sid", "until": 1_797_100_000.0}});
        let Value::Object(mut rec) = rec else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "expert-a", &mut rec).unwrap();
        let lane = store.room_path(&crate::store::dm_room("expert-a"));
        let row = |id: &str, text: &str| format!("{}\n", json!({"id": id, "from": "peer", "dm": "expert-a", "to": ["expert-a"],
                                                                "ts": "2026-12-13T17:00:01Z", "text": text}));
        let named = row("aa0000000001", "[FYI] @expert-a wrote that part, for the record");
        let asked = row("aa0000000002", "[ASK] @expert-a which file holds it?");
        let duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store.clone(), Settings::new(&global), reads, &proc_dir);
        // What the live latch held: the sweep first saw it asleep before these rows.
        let mut seen = Map::new();
        seen.insert("held:expert-a".into(), json!({"since": 1_797_100_000.0, "paged": 0}));
        let pass = |rows: &str, latch: &Map<String, Value>| {
            fs::write(&lane, rows).unwrap();
            let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
            let rep = beacons.census_at(Some(&["expert-a".to_owned()]), now);
            let seat = rep["seats"][0].clone();
            assert_eq!(seat["verdict"], "RESTING", "{seat}");
            assert!(!seat["undrained_evidence"]["owed_at"].as_array().unwrap().is_empty(), "the census read its rows: {seat}");
            crate::deafwake::plan_held(&[seat], latch, now)
        };
        let (latch, due) = pass(&named, &seen);
        assert!(latch.is_empty() && due.is_empty(), "a row that only names it: no page, no latch");
        // With that latch gone, a later ask is still news: its rest began when its goal ended.
        let (_, due) = pass(&format!("{named}{asked}"), &latch);
        assert_eq!(due.iter().map(|d| (d.unread, d.backlog)).collect::<Vec<_>>(), [(1, 0)], "the page names the ask only");
        let reply = json!({"id": "aa0000000003", "from": "lead-seat", "dm": "expert-a", "to": ["peer"], "reply_to": "aa0000000002",
                           "ts": "2026-12-13T17:00:02Z", "text": "[FYI] it is deafwake.rs"});
        let (_, due) = pass(&format!("{named}{asked}{reply}\n"), &latch);
        assert!(due.is_empty(), "an ask somebody answered owes no page");
    }

    #[test]
    fn backlog_and_registry_caches_skip_unchanged_reads_and_invalidate_on_change() {
        let root = std::env::temp_dir().join(format!(
            "beacon-backlog-cache-{}-{}",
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
        let pad = "p".repeat(16_384);
        let row1 = json!({"id": "r1", "from": "lead", "ts": "2026-12-13T17:00:01Z", "text": format!("@seat-a {pad}")});
        fs::write(store.room_path("main"), format!("{row1}\n")).unwrap();
        let reg_dir = registry::registry_dir(&global);
        fs::create_dir_all(&reg_dir).unwrap();
        let reg_file = reg_dir.join("seat-a.9001.json");
        fs::write(
            &reg_file,
            json!({
                "pid": 9001, "seat": "seat-a", "session": "11111111-1111-1111-1111-111111111101",
                "starttime": 55, "armed": 1_797_183_000.0, "origin": "main", "pad": "b".repeat(8192)
            })
            .to_string(),
        )
        .unwrap();

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let Value::Object(mut rec) = json!({
            "seat": "seat-a",
            "harness": "claude",
            "session": "11111111-1111-1111-1111-111111111101",
            "ts": "2026-12-13T16:00:00Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "seat-a", &mut rec).unwrap();
        let roster = json!({
            "seat-a": {"last_seen": 1_797_183_000.0, "session": "11111111-1111-1111-1111-111111111101"}
        });
        fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store.clone(), Settings::new(&global), reads, &proc_dir);

        let scope = crate::deliverable::seat_scope(&store, "seat-a", 1_797_183_500);
        let first = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_500.0, &[]);
        assert_eq!(first.evidence.owed_rows.len(), 1, "cold pass must read r1: {first:?}");
        assert_eq!(first.evidence.owed_rows[0]["id"], json!("r1"));
        let bytes_after_cold = beacons.backlog.kept().bytes_read;
        assert!(bytes_after_cold > 16_000, "cold pass should have read padded room: {bytes_after_cold}");

        // Warm pass with unchanged files: 0 additional backlog bytes, identical evidence, updated `waited`.
        let r0 = fleetd_infra::proc::thread_read_bytes();
        let warm = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_510.0, &[]);
        let r1 = fleetd_infra::proc::thread_read_bytes();
        assert_eq!(beacons.backlog.kept().bytes_read, bytes_after_cold, "warm cache hit must not call Backlog::read");
        assert_eq!(warm.evidence, first.evidence, "warm cache hit must preserve exact evidence");
        assert_eq!(warm.waited, first.waited.map(|w| w + 10.0), "warm cache hit must advance waited with now");
        if let (Some(a), Some(b)) = (r0, r1) {
            assert!(b.saturating_sub(a) < 4096, "warm backlog hit must read 0 room/cursor bytes (delta {})", b.saturating_sub(a));
        }

        // Snapshot warm hit skips re-reading the padded beacon registry file.
        fs::create_dir_all(proc_dir.join("9001")).unwrap();
        let snap_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let (snap1, _) = beacons.snapshot(Some(&["seat-a".into()]), snap_now);
        assert_eq!(snap1.get("seat-a").map(Vec::len), Some(1));
        let sr0 = fleetd_infra::proc::thread_read_bytes();
        let (snap2, _) = beacons.snapshot(Some(&["seat-a".into()]), snap_now + 5.0);
        let sr1 = fleetd_infra::proc::thread_read_bytes();
        assert_eq!(snap2, snap1);
        if let (Some(a), Some(b)) = (sr0, sr1) {
            assert!(b.saturating_sub(a) < 4096, "warm snapshot must not re-read padded registry file (delta {})", b.saturating_sub(a));
        }

        // Updating the registry file invalidates registry_cache immediately.
        fs::write(
            &reg_file,
            json!({
                "pid": 9001, "seat": "seat-a", "session": "11111111-1111-1111-1111-111111111101",
                "starttime": 55, "armed": 1_797_183_999.0, "origin": "subagent"
            })
            .to_string(),
        )
        .unwrap();
        let (snap3, _) = beacons.snapshot(Some(&["seat-a".into()]), snap_now + 10.0);
        assert_eq!(snap3["seat-a"][0]["origin"], json!("subagent"), "modified registry file must invalidate cache");

        // Appending a new row to the room log invalidates the backlog cache immediately.
        let row2 = json!({"id": "r2", "from": "lead", "ts": "2026-12-13T17:01:00Z", "text": "@seat-a second"});
        let mut content = fs::read(store.room_path("main")).unwrap();
        content.extend_from_slice(format!("{row2}\n").as_bytes());
        fs::write(store.room_path("main"), &content).unwrap();
        let after_append = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_520.0, &[]);
        let ids: Vec<&str> = after_append.evidence.owed_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec!["r1", "r2"], "appending to room log must invalidate backlog cache immediately");

        // Writing a delivery cursor past EOF invalidates the backlog cache and clears owed rows.
        let _settled2 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let st = fs::metadata(store.room_path("main")).unwrap();
        let cpath = crate::cursor::cursor_path(&store, "main", "seat-a", Some("11111111-1111-1111-1111-111111111101"), false);
        fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        use std::os::unix::fs::MetadataExt;
        fs::write(
            &cpath,
            json!({"dev": st.dev(), "ino": st.ino(), "off": st.len(), "ct": st.ctime() * 1_000_000_000 + st.ctime_nsec()}).to_string(),
        )
        .unwrap();
        let after_cursor = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_530.0, &[]);
        assert!(after_cursor.evidence.owed_rows.is_empty(), "advancing cursor must invalidate cache and clear owed rows: {after_cursor:?}");

        // Rotating the room log to a fresh inode invalidates the cache immediately.
        let _settled3 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let _ = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_535.0, &[]);
        let tmp = store.chat_dir.join("main.jsonl.rotated");
        let row3 = json!({"id": "r3", "from": "lead", "ts": "2026-12-13T17:02:00Z", "text": "@seat-a rotated"});
        fs::write(&tmp, format!("{row3}\n")).unwrap();
        fs::rename(&tmp, store.room_path("main")).unwrap();
        let after_rotate = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_540.0, &[]);
        let rotated_ids: Vec<&str> = after_rotate.evidence.owed_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(rotated_ids, vec!["r3"], "rotating room log must invalidate backlog cache immediately");
    }

    #[test]
    fn backlog_cache_survives_unrelated_settings_write_and_invalidates_on_relevant() {
        let root = std::env::temp_dir().join(format!(
            "beacon-settings-key-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let chat = global.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let pad = "p".repeat(512);
        let mut lines = String::new();
        for i in 0..80 {
            lines.push_str(&json!({"id": format!("n{i}"), "from": "other", "ts": "2026-12-13T16:59:00Z", "text": pad}).to_string());
            lines.push('\n');
        }
        lines.push_str(&json!({"id": "r1", "from": "lead", "ts": "2026-12-13T17:00:00Z", "text": "@seat-a check"}).to_string());
        lines.push('\n');
        lines.push_str(&json!({"id": "r-own", "from": "alice", "origin": "approved-window", "ts": "2026-12-13T17:00:10Z", "text": "please check this @all"}).to_string());
        lines.push('\n');
        fs::write(store.room_path("main"), lines).unwrap();
        fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"beacons.undrained_s": 600})).unwrap(),
        )
        .unwrap();
        let roster = json!({"seat-a": {"last_seen": 1_797_183_000.0, "session": "11111111-1111-1111-1111-111111111101", "home_room": "main"}});
        fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        let _s1 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store.clone(), Settings::new(&global), reads, &proc_dir);
        let scope = crate::deliverable::seat_scope(&store, "seat-a", 1_797_183_500);

        let cold = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_500.0, &[]);
        let cold_ids: Vec<&str> = cold.evidence.owed_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(cold_ids, vec!["r1"]);
        let bytes_cold = beacons.backlog.kept().bytes_read;
        assert!(bytes_cold > 16_000, "cold pass must read room log: {bytes_cold}");
        assert!(beacons.backlog_cache.lock().unwrap().contains_key("seat-a"));

        // Unrelated setting write (both immediately inside racy window and after settling) must NOT evict or miss backlog_cache.
        fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"beacons.undrained_s": 999})).unwrap(),
        )
        .unwrap();
        let _hot = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_510.0, &[]);
        assert!(beacons.backlog_cache.lock().unwrap().contains_key("seat-a"), "unrelated settings write (racy) must NOT evict backlog_cache");
        let _s2 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let _warm = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_520.0, &[]);
        assert_eq!(beacons.backlog.kept().bytes_read, bytes_cold, "unrelated settings write (settled) must hit backlog_cache");

        // Relevant setting change (chat.owner_names makes r-own an owner @all broadcast) must invalidate immediately.
        fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"beacons.undrained_s": 999, "chat.owner_names": ["alice"]})).unwrap(),
        )
        .unwrap();
        let after = beacons.read_backlog_cached("seat-a", Some("11111111-1111-1111-1111-111111111101"), &scope, 1_797_183_530.0, &[]);
        let after_ids: Vec<&str> = after.evidence.owed_rows.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(after_ids, vec!["r1", "r-own"], "relevant chat.owner_names change must invalidate backlog_cache");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn census_parted_finds_a_ping_in_a_shared_room_for_every_seat() {
        let root = std::env::temp_dir().join(format!(
            "beacon-shared-room-once-{}-{}",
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
        let mut body = String::new();
        let pad = "x".repeat(4000);
        for i in 0..310 {
            let line = json!({
                "id": format!("bg-{i}"),
                "from": "lead",
                "ts": "2026-12-13T16:50:00Z",
                "text": format!("chatter {i} {pad}"),
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        let main_path = store.room_path("main");
        fs::write(&main_path, &body).unwrap();

        let seats = ["s1", "s2", "s3", "s4", "s5"];
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut roster = Map::new();
        for seat in seats {
            let sid = format!("22222222-2222-2222-2222-22222222220{}", &seat[1..]);
            let Value::Object(mut rec) = json!({
                "seat": seat,
                "harness": "claude",
                "session": sid,
                "ts": "2026-12-13T16:00:00Z",
            }) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
            roster.insert(seat.to_owned(), json!({"last_seen": 1_797_183_000.0, "session": sid}));
        }
        fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        // Append one message addressing all 5 seats so all 5 seats inspect the modified shared room.
        let ping = json!({
            "id": "ping-all",
            "from": "lead",
            "ts": "2026-12-13T17:00:01Z",
            "text": "@s1 @s2 @s3 @s4 @s5 urgent check",
        });
        body.push_str(&ping.to_string());
        body.push('\n');
        fs::write(&main_path, &body).unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let beacons = Beacons::new(store.clone(), Settings::new(&global), reads, &proc_dir);

        let selected: Vec<String> = seats.iter().map(|s| (*s).to_owned()).collect();
        let mut parts = crate::beaconpass::Parts::default();
        let rep = beacons.census_parted(Some(&selected), 1_797_183_500.0, &mut parts);
        // Parity check: every seat must still observe ping-all as owed in main.
        let rows = rep["seats"].as_array().expect("seats rows");
        assert_eq!(rows.len(), 5);
        for row in rows {
            let seat = row["seat"].as_str().unwrap();
            assert_eq!(
                row["undrained_evidence"]["oldest"],
                json!(["main", "ping-all"]),
                "seat {seat} must observe ping-all with exact parity: {row}"
            );
            assert_eq!(
                row["undrained_evidence"]["seen"],
                json!([["main", "ping-all"]]),
                "seat {seat} seen list must match: {row}"
            );
        }

        // Settled unchanged pass: read_backlog_cached hits for all 5 seats (0 room window reads).
        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let _prime = beacons.census_parted(Some(&selected), 1_797_183_505.0, &mut parts);
        let warm_before = beacons.backlog.kept().bytes_read;
        let warm_rep = beacons.census_parted(Some(&selected), 1_797_183_510.0, &mut parts);
        assert_eq!(beacons.backlog.kept().bytes_read, warm_before, "unchanged settled pass must still hit read_backlog_cached");
        for row in warm_rep["seats"].as_array().expect("warm seats rows") {
            assert_eq!(row["undrained_evidence"]["oldest"], json!(["main", "ping-all"]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_held_read_reuses_the_seats_census_cache_when_proc_roots_match() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-down-verdicts-shared-census-{}",
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let seat_name = "live-pane-seat";
        let pad = "P".repeat(2500);
        // 300 fake processes (~1.5 MiB total) including our live seat process
        for pid in 20_000..20_300 {
            let pdir = proc_dir.join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            let mut fields = vec!["S".to_owned(), "1".to_owned(), pid.to_string(), pid.to_string()];
            fields.resize(19, "0".to_owned());
            fields.push((1000 + pid as u64).to_string());
            let stat = format!("{pid} (claude) {}\n", fields.join(" "));
            fs::write(pdir.join("stat"), stat).unwrap();
            let env = if pid == 20_000 {
                format!("HOME={}\0FLEET_CHAT_NAME={seat_name}\0PAD={pad}\0", root.display())
            } else {
                format!("HOME={}\0PAD={pad}\0", root.display())
            };
            fs::write(pdir.join("cmdline"), format!("/opt/claude/bin/claude\0--pad={pad}\0")).unwrap();
            fs::write(pdir.join("environ"), env).unwrap();
            std::os::unix::fs::symlink("/opt/claude/bin/claude", pdir.join("exe")).unwrap();
            std::os::unix::fs::symlink(&root, pdir.join("cwd")).unwrap();
        }

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let Value::Object(mut rec) = json!({
            "seat": seat_name,
            "harness": "claude",
            "ts": "2026-12-13T16:00:00Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, seat_name, &mut rec).unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = SeatsReads::new(Arc::clone(&seats_duty), &global, &global, &proc_dir);

        // Prime SeatsDuty's census cache for `proc_dir` (as `stack-fab`'s `read_seat_releases` does 100ms before `comms`).
        let _primed = seats_duty.walk_census_cached_at(&proc_dir, &seats_duty.walk_options());

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let held = reads.procs_held(&[seat_name.to_string()]);
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);

        let _ = fs::remove_dir_all(&root);
        assert!(held.is_some_and(|p| p.by_seat.contains_key(seat_name)), "the held census names the live seat");
        assert!(
            delta < 128 * 1024,
            "a held read must reuse SeatsDuty's warm census cache instead of walking 300 fake PIDs again (< 128 KiB, got {delta} B)"
        );
    }

    /// danger: reached-people: Beacons::light re-walks the entire /proc tree (16 MB) on every capacity-board call for any vacant/deaf seat milliseconds after programs()/verdicts() already walked /proc (0.635 MB/s, 30.58 MB/call)
    #[cfg(target_os = "linux")]
    #[test]
    fn light_reuses_just_walked_census_without_double_walking_proc_for_vacant_or_deaf_seats() {
        let root = std::env::temp_dir().join(format!("fleetd-chat-light-fresh-{}", fleetd_infra::time::unix_now_ns().unwrap()));
        let _ = fs::remove_dir_all(&root);
        let (global, chat, proc_dir) = (root.join("global"), root.join("chat"), root.join("proc"));
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        let pad = "P".repeat(2500);
        for pid in 21_000..21_300 {
            let pdir = proc_dir.join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            let mut fields = vec!["S".to_owned(), "1".to_owned(), pid.to_string(), pid.to_string()];
            fields.resize(19, "0".to_owned());
            fields.push((1000 + pid as u64).to_string());
            fs::write(pdir.join("stat"), format!("{pid} (claude) {}\n", fields.join(" "))).unwrap();
            let env = if pid == 21_000 {
                format!("HOME={}\0FLEET_CHAT_NAME=live-seat\0PAD={pad}\0", root.display())
            } else {
                format!("HOME={}\0PAD={pad}\0", root.display())
            };
            fs::write(pdir.join("cmdline"), format!("/opt/claude/bin/claude\0--pad={pad}\0")).unwrap();
            fs::write(pdir.join("environ"), env).unwrap();
            std::os::unix::fs::symlink("/opt/claude/bin/claude", pdir.join("exe")).unwrap();
            std::os::unix::fs::symlink(&root, pdir.join("cwd")).unwrap();
        }
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats")).with_global_dir(global.clone());
        for seat in ["live-seat", "vacant-seat"] {
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude", "ts": "2026-12-13T16:00:00Z"}) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
        }
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(Arc::clone(&seats_duty), &global, &global, &proc_dir));
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let rdr = reader(Arc::new(WakePlane::new()), reads, store, Settings::new(&global));

        // Prime SeatsDuty's census cache just as capacity-board's programs()/verdicts() does milliseconds before beacons.light().
        let _primed = seats_duty.walk_census_cached_at(&proc_dir, &seats_duty.walk_options());

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let ans = rdr(&["live-seat".to_string(), "vacant-seat".to_string()], 1_796_504_400.0);
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        let _ = fs::remove_dir_all(&root);

        assert!(ans.get("vacant-seat").and_then(|v| v.as_ref()).is_some(), "vacant-seat must still get a verdict: {ans:?}");
        assert!(
            delta < 256 * 1024,
            "Beacons::light must not re-walk 300 fake PIDs milliseconds after programs()/verdicts() walked them (< 256 KiB, got {delta} B)"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn serve_claims_dedups_holders_and_skips_transcript_reads() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-serve-claims-rchar-{}",
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = global.join("chat");
        let proc_dir = root.join("proc");
        let seat_name = "live-claim-seat";
        let claude_cfg = global.join("seats").join(seat_name).join("claude");
        let proj_dir = claude_cfg.join("projects").join("-tmp");
        fs::create_dir_all(&proj_dir).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        // Seed a realistic ~90 KiB settings.json (live ~/.fleet/_global/settings.json is ~88 KiB).
        let settings_pad = "s".repeat(90_000);
        fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"seats.turn_stall_s": 1200, "_pad": settings_pad})).unwrap(),
        )
        .unwrap();

        // Seed a >512 KiB transcript file for the live running seat.
        let transcript = proj_dir.join("sess-live-14093.jsonl");
        {
            let mut f = fs::File::create(&transcript).unwrap();
            let pad = "t".repeat(1000);
            for i in 0..600u64 {
                writeln!(f, "{}", json!({"type": "assistant", "ts": "2026-12-23T16:00:00Z", "n": i, "text": pad})).unwrap();
            }
        }

        // Seed one live claude process in fake /proc for `seat_name`.
        let pid = 21_000u64;
        let pdir = proc_dir.join(pid.to_string());
        fs::create_dir_all(pdir.join("fd")).unwrap();
        let mut fields = vec!["S".to_owned(), "1".to_owned(), pid.to_string(), pid.to_string()];
        fields.resize(19, "0".to_owned());
        fields.push((1000 + pid).to_string());
        fs::write(pdir.join("stat"), format!("{pid} (claude) {}\n", fields.join(" "))).unwrap();
        fs::write(pdir.join("cmdline"), "/opt/claude/bin/claude\0--resume\0sess-live-14093\0").unwrap();
        fs::write(
            pdir.join("environ"),
            format!(
                "HOME={}\0CLAUDE_CONFIG_DIR={}\0FLEET_CHAT_NAME={seat_name}\0",
                root.display(),
                claude_cfg.display()
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink("/opt/claude/bin/claude", pdir.join("exe")).unwrap();
        std::os::unix::fs::symlink(&root, pdir.join("cwd")).unwrap();

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let Value::Object(mut rec) = json!({
            "seat": seat_name,
            "harness": "claude",
            "session": "sess-live-14093",
            "transcript": transcript.to_string_lossy(),
            "ts": "2026-12-23T16:00:00Z",
        }) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, seat_name, &mut rec).unwrap();

        // Seed 25 live claims held by `seat_name` (without session field, matching worktree claims).
        let exp = crate::readop::now_epoch() as f64 + 3600.0;
        let mut claims_doc = serde_json::Map::new();
        claims_doc.insert("_fence".into(), json!(100));
        for i in 1..=25u64 {
            claims_doc.insert(
                format!("worktree:fleet:lane-{i:02}"),
                json!({"holder": seat_name, "fence": i, "exp_wall": exp}),
            );
        }
        fs::write(chat.join(".claims.json"), serde_json::to_vec(&claims_doc).unwrap()).unwrap();

        let store = crate::store::ChatStore::new(chat.clone(), global.clone());
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = SeatsReads::new(Arc::clone(&seats_duty), &global, &global, &proc_dir);
        let _primed = seats_duty.walk_census_cached_at(&proc_dir, &seats_duty.walk_options());

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let ans = crate::chat_read::serve_claims(&store, Some(&reads), None, &[]);
        let delta_25 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);

        assert_eq!(ans.rc, 0, "notes={:?}", ans.notes);
        assert_eq!(ans.lines.len(), 25, "expected 25 live claims");
        assert!(ans.lines.iter().all(|l| !l.contains("[STALE]") && !l.contains("[UNKNOWN]")), "live claims must read live: {:?}", &ans.lines[..2]);
        assert!(
            delta_25 < 1024 * 1024,
            "serve_claims over 25 claims for one live seat read {delta_25} bytes (must be < 1 MiB; was ~70 MB before pass-scoped dedup)"
        );

        // Scaling from 25 -> 125 live claims for the same holder must NOT scale rchar with claim count (O(1) per holder).
        for i in 26..=125u64 {
            claims_doc.insert(
                format!("worktree:fleet:lane-{i:03}"),
                json!({"holder": seat_name, "fence": i, "exp_wall": exp}),
            );
        }
        claims_doc.insert("_fence".into(), json!(200));
        fs::write(chat.join(".claims.json"), serde_json::to_vec(&claims_doc).unwrap()).unwrap();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let ans_125 = crate::chat_read::serve_claims(&store, Some(&reads), None, &[]);
        let delta_125 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);

        let _ = fs::remove_dir_all(&root);
        assert_eq!(ans_125.rc, 0);
        assert_eq!(ans_125.lines.len(), 125);
        assert!(
            delta_125.saturating_sub(delta_25) < 64 * 1024,
            "adding 100 claims for the same holder added {} bytes (delta_25={delta_25}, delta_125={delta_125}; must be < 64 KiB)",
            delta_125.saturating_sub(delta_25)
        );
    }
}

#[cfg(test)]
mod light_tests {
    use crate::beacons;
    use super::*;
    use super::down_verdict_reuse_tests::proc_stat_line;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_light_read_walks_twice_for_any_number_of_down_seats() {
        let root = std::env::temp_dir().join(format!("t14093-board-beacons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        // Populate fake /proc with 400 processes (~1.5 MiB total stat/cmdline/environ) so each full walk_now() is unmistakable.
        let pad = "P".repeat(2500);
        for pid in 10_000..10_400 {
            let pdir = proc_dir.join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            fs::write(pdir.join("stat"), proc_stat_line(pid, "claude", 1, pid, 1000 + pid as u64)).unwrap();
            fs::write(pdir.join("cmdline"), format!("/opt/claude/bin/claude\0--pad={pad}\0")).unwrap();
            fs::write(pdir.join("environ"), format!("HOME={}\0PAD={pad}\0", root.display())).unwrap();
            symlink("/opt/claude/bin/claude", pdir.join("exe")).unwrap();
            symlink(&root, pdir.join("cwd")).unwrap();
        }

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut names = Vec::new();
        for idx in 0..8 {
            let seat = format!("gone-{idx}");
            let serde_json::Value::Object(mut rec) = json!({
                "seat": seat,
                "harness": "claude",
                "session": format!("11111111-1111-1111-1111-11111111111{idx}"),
                "ts": "2023-11-14T22:13:20Z",
            }) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, &seat, &mut rec).unwrap();
            names.push(seat);
        }

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let wake = Arc::new(WakePlane::new());
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);
        let rdr = reader(wake, reads, store, settings);

        // One board call over 8 down seats should do AT MOST 1-2 census walks (cached + 1 batch confirm), NOT 8+ separate walks!
        let mark = fleetd_infra::proc::thread_read_mark();
        let ans = rdr(&names, 1_796_504_400.0);
        let delta = fleetd_infra::proc::thread_read_delta(mark);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(ans.len(), 8);
        for seat in &names {
            let (verdict, why) = ans.get(seat).and_then(|v| v.as_ref()).expect("verdict");
            assert_eq!(verdict, beacons::DEAF, "{seat}: {why}");
            assert!(why.contains("no live beacon"), "{seat}: {why}");
        }
        if let Some(rchar) = delta {
            // Each full walk of 400 fake procs reads ~2.2 MiB. 1-2 walks <= 5 MiB; 8+ walks reads > 16 MiB!
            assert!(
                rchar < 6 * 1024 * 1024,
                "the light read over 8 down seats must share its census walks (< 6 MiB), read {rchar} B"
            );
        }
    }

    #[test]
    fn a_blind_registry_reads_unproven_and_never_covered() {
        let root = std::env::temp_dir().join(format!("t14188-board-beacons-blind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        // Make `.state/beacons` a regular file so `beacons::select` fails and sets `blind == true`.
        fs::write(global.join(".state").join("beacons"), b"not a dir").unwrap();

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, harness) in [("blind-seat", "claude"), ("pane-seat", "vendor-cli")] {
            let Value::Object(mut rec) = json!({"seat": seat, "harness": harness, "ts": "2023-11-14T22:13:20Z"}) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
        }
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let rdr = reader(Arc::new(WakePlane::new()), reads, ChatStore::new(&chat, &global), Settings::new(&global));
        let ans = rdr(&["blind-seat".to_string(), "pane-seat".to_string()], 1_796_504_400.0);
        let _ = fs::remove_dir_all(&root);
        let word = |seat: &str| ans.get(seat).and_then(|v| v.as_ref()).map(|(w, _)| w.as_str());
        assert_eq!(word("blind-seat"), Some("UNPROVEN"), "a registry that does not list proves nothing: {ans:?}");
        assert_eq!(word("pane-seat"), Some("UNPROVEN"), "a pane seat whose program did not read: {ans:?}");
    }

    #[test]
    fn board_and_census_say_one_word_for_each_planted_seat() {
        use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
        let root = std::env::temp_dir().join(format!("t14612-one-reader-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap()));
        let _ = fs::remove_dir_all(&root);
        let (global, chat, proc_dir) = (root.join("global"), root.join("chat"), root.join("proc"));
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        let now = 1_796_504_400.0;
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut census = Census::default();
        census.sources.insert(Source::ProcListing, SourceState::Read);
        census.sources.insert(Source::Environ, SourceState::Read);
        for (pid, seat, harness, home) in [
            (6001, "held-seat", "claude", true),
            (6002, "pane-seat", "vendor-cli", true),
            (6003, "recycled-seat", "claude", true),
            (6004, "empty-seat", "claude", false),
            (6005, "covered-seat", "claude", true),
        ] {
            let serde_json::Value::Object(mut rec) = json!({"v": 2, "seat": seat, "harness": harness, "ts": "2026-12-01T00:00:00Z"}) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
            if home {
                census.rows.push(Row {
                    pid, ppid: 1, starttime: 1000 + pid as u64, comm: "claude".into(), kind: Kind::Codex, cli: "claude",
                    seat: Some(seat.into()), home: Some("/fixture/acct".into()), session: None, session_via: None,
                    attribution: "env", family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None,
                    leader: None, parent_pid: None, headless: false, child: false,
                });
                census.by_seat.insert(seat.into(), vec![pid]);
                fs::create_dir_all(proc_dir.join(pid.to_string())).unwrap();
                fs::write(proc_dir.join(pid.to_string()).join("stat"), proc_stat_line(pid, "claude", 1, pid, 1000 + pid as u64)).unwrap();
            }
        }
        let duty = fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone()))
            .with_runtime(proc_dir.clone(), Arc::new(move |_| census.clone()), Arc::new(|| Ok(Vec::new())));
        let reads = Arc::new(SeatsReads::new(Arc::new(duty), &global, &global, &proc_dir));
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        // held-seat: the census's last pass judged it DEAF-IN-EFFECT on a row not proven consumed.
        fs::write(chat.join(".roster.json"), json!({
            "held-seat": {"attendance": {"state": "DEAF-IN-EFFECT", "undrained_row": ["main", "r1"]}},
            "covered-seat": {},
        }).to_string()).unwrap();
        // pane-seat: a wake typed an hour ago that nothing answered.
        let typed = chat.join("state").join("panewake");
        fs::create_dir_all(&typed).unwrap();
        fs::write(typed.join(format!("{}.json", crate::store::slug("pane-seat"))), json!({"w1": now - 3600.0}).to_string()).unwrap();
        // recycled-seat: a registry row whose pid is alive and is no waiter.
        let beacons_dir = beacons::registry_dir(&global);
        fs::create_dir_all(&beacons_dir).unwrap();
        fs::create_dir_all(proc_dir.join("7001")).unwrap();
        fs::write(proc_dir.join("7001").join("stat"), proc_stat_line(7001, "sleep", 1, 7001, 77)).unwrap();
        fs::write(beacons_dir.join("recycled-seat.7001.json"), json!({"pid": 7001, "starttime": 77, "armed": now - 60.0}).to_string()).unwrap();

        // held-seat, empty-seat and covered-seat have a wait parked on this fleetd.
        let wake = Arc::new(WakePlane::new());
        let parked = ["held-seat", "empty-seat", "covered-seat"];
        let handles: Vec<_> = parked.iter().enumerate().map(|(i, seat)| {
            crate::roster::join(&store, seat, "main").unwrap();
            let (wake_c, store) = (Arc::clone(&wake), store.clone());
            let req = crate::wait::WaitRequest {
                seat: (*seat).into(), session: None, primary: "main".into(), ambient: false, follow: false, kind: None,
                token: None, release: None, hold_ms: 20_000, pid: Some(4242 + i as u64), start: Some(99), rings_max: 64,
            };
            let h = std::thread::spawn(move || { let _ = wake_c.wait(&store, &req, std::time::Instant::now() + std::time::Duration::from_secs(20), None); });
            wake.wait_for_parked(seat);
            h
        }).collect();
        let settings = Settings::new(&global);
        let rdr = reader(Arc::clone(&wake), reads, store, settings);
        let names: Vec<String> = ["held-seat", "pane-seat", "recycled-seat", "empty-seat", "covered-seat"].map(String::from).to_vec();
        let ans = rdr(&names, now);
        for seat in parked {
            wake.wait_down(seat, None);
        }
        for h in handles {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&root);
        let word = |s: &str| ans.get(s).and_then(|v| v.as_ref()).map(|(w, _)| w.as_str()).unwrap_or("unread");
        let said: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), word(n))).collect();
        assert_eq!(
            said,
            [("held-seat", "DEAF-IN-EFFECT"), ("pane-seat", "UNPROVEN"), ("recycled-seat", "UNPROVEN"), ("empty-seat", "VACANT"), ("covered-seat", "covered")],
            "{ans:?}"
        );
    }

    #[test]
    fn a_rested_or_held_down_seat_reads_resting() {
        let root = std::env::temp_dir().join(format!(
            "t14188-board-beacons-resting-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let now = 1_796_504_400.0;
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        // danger: reached-people: an expert asleep with its goal ended must read RESTING and say the command that
        // opens it, or the beacon pass calls it unreachable and the asker is told nothing.
        // The last two seats are its controls: they must still alarm.
        let stopped = json!({"by": "an-expert", "at": "2026-12-25T20:38:03Z"});
        let mark = |until: f64| json!({"topic": "the front", "sid": "sid", "until": until});
        for (seat, extra) in [
            ("rested-seat", None),
            ("down-seat", Some(json!({"desired_down": {"by": "owner", "at": "2026-12-20T00:00:00Z", "reason": "paused"}}))),
            ("sleeping-expert", Some(json!({"expert": mark(now - 3600.0), "stopped": stopped.clone()}))),
            ("awake-expert", Some(json!({"expert": mark(now + 3600.0), "stopped": stopped.clone()}))),
            ("stopped-plain", Some(json!({"stopped": stopped}))),
        ] {
            let mut rec = json!({"seat": seat, "harness": "claude", "ts": "2023-11-14T22:13:20Z"});
            if let Some(extra) = extra {
                let serde_json::Value::Object(more) = extra else { unreachable!() };
                for (k, v) in more {
                    rec[k] = v;
                }
            }
            let serde_json::Value::Object(mut map) = rec else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut map).unwrap();
        }
        fleetd_seats::wake::rest::mark(
            &global,
            "rested-seat",
            "owner paused",
            "owner",
            "owner",
            Some(now + 3600.0),
            now,
        )
        .unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let wake = Arc::new(WakePlane::new());
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);
        let rdr = reader(wake, reads, store, settings);

        let names = vec![
            "rested-seat".to_string(), "down-seat".to_string(), "deaf-seat".to_string(),
            "sleeping-expert".to_string(), "awake-expert".to_string(), "stopped-plain".to_string(),
        ];
        let ans = rdr(&names, now);
        let _ = fs::remove_dir_all(&root);

        let (rested_v, rested_w) = ans.get("rested-seat").and_then(|v| v.as_ref()).expect("rested verdict");
        assert_eq!(rested_v, "RESTING", "rested seat must read RESTING, not DEAF: {rested_w}");
        let (down_v, down_w) = ans.get("down-seat").and_then(|v| v.as_ref()).expect("desired_down verdict");
        assert_eq!(down_v, "RESTING", "desired_down seat must read RESTING, not DEAF: {down_w}");
        let (deaf_v, deaf_w) = ans.get("deaf-seat").and_then(|v| v.as_ref()).expect("deaf verdict");
        assert_eq!(deaf_v, beacons::DEAF, "non-resting down seat must stay DEAF: {deaf_w}");

        // The sleeping expert reads RESTING (not in EDGE, so no reach row) and names the command that opens it.
        let (sleep_v, sleep_w) = ans.get("sleeping-expert").and_then(|v| v.as_ref()).expect("sleeping expert verdict");
        assert_eq!(sleep_v, "RESTING", "a sleeping expert must read RESTING, not DEAF: {sleep_w}");
        assert!(sleep_w.contains("fleet expert ask the front") && sleep_w.contains("goal ended"), "{sleep_w}");
        // Controls: the alarms that must NOT change.
        let (awake_v, awake_w) = ans.get("awake-expert").and_then(|v| v.as_ref()).expect("awake expert verdict");
        assert_eq!(awake_v, beacons::DEAF, "an expert whose window still stands must still alarm: {awake_w}");
        let (plain_v, plain_w) = ans.get("stopped-plain").and_then(|v| v.as_ref()).expect("stopped seat verdict");
        assert_eq!(plain_v, beacons::DEAF, "a stopped seat with no expert mark must still alarm: {plain_w}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn serve_seats_shares_census_and_verdict_pass_across_roster() {
        let root = std::env::temp_dir().join(format!("g5-serve-seats-pass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (global, chat, proc_dir) = (root.join("global"), root.join("chat"), root.join("proc"));
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"));
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().map_or(1_760_000_000.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
        let pad = "x".repeat(4_800);
        let mut roster = Map::new();
        for i in 0..50 {
            let name = format!("roster-seat-{i:02}");
            roster.insert(
                name.clone(),
                json!({"session": format!("s-{i:02}"), "seen": now, "note": pad}),
            );
            if i < 5 {
                let mut map = match json!({"seat": name, "harness": "claude", "ts": "2023-11-14T22:13:20Z"}) {
                    Value::Object(m) => m,
                    _ => unreachable!(),
                };
                fleetd_seats::record::put_map(&reg, &name, &mut map).unwrap();
            }
        }
        fs::write(chat.join(".roster.json"), serde_json::to_vec(&Value::Object(roster)).unwrap()).unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = SeatsReads::new(seats_duty, &global, &global, &proc_dir);
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);

        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let answer = crate::chat_read::serve_seats(&store, &settings, Some(&reads), &["--all".to_string()]);
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(answer.rc, 0);
        assert!(
            delta < 2 * 1024 * 1024,
            "serve_seats over 50 roster seats (~250 KiB .roster.json) must share census + VerdictPass (< 2 MiB, got {delta} B)"
        );
    }

    #[test]
    fn one_process_that_is_just_starting_blinds_no_seat_that_has_its_own_proof() {
        let root = std::env::temp_dir().join(format!(
            "t15716-blind-per-seat-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = fs::remove_dir_all(&root);
        let (global, chat, proc_dir) = (root.join("global"), root.join("chat"), root.join("proc"));
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        let now = 1_796_504_400.0;

        // The fake /proc: one Claude main per seat (environ names it, home reads), one proven waiter per seat, and one
        // UNRELATED process whose environ is empty — the exec window of a program just starting. It runs from a vendored
        // libexec, so `classify` reads it Vendor: a harness of SOME seat, but of neither of these two. The walk it leaves
        // incomplete is nobody's absence.
        let put = |pid: i32, comm: &str, exe: &str, argv: &[&str], env: &[(&str, &str)], fd1: Option<&str>, ppid: i32| {
            let dir = proc_dir.join(pid.to_string());
            fs::create_dir_all(dir.join("fd")).unwrap();
            fs::write(dir.join("stat"), proc_stat_line(pid, comm, ppid, pid, 1000 + pid as u64)).unwrap();
            let mut cmdline = Vec::new();
            for word in argv { cmdline.extend_from_slice(word.as_bytes()); cmdline.push(0); }
            fs::write(dir.join("cmdline"), cmdline).unwrap();
            let mut environ = Vec::new();
            for (key, value) in env { environ.extend_from_slice(key.as_bytes()); environ.push(b'='); environ.extend_from_slice(value.as_bytes()); environ.push(0); }
            fs::write(dir.join("environ"), environ).unwrap();
            symlink(exe, dir.join("exe")).unwrap();
            symlink(&root, dir.join("cwd")).unwrap();
            if let Some(target) = fd1 { symlink(target, dir.join("fd/1")).unwrap(); }
        };
        // A waiter's fd 1 a FIFO: `waiter_sink` reads Fifo -> Wakes, so the proof covers its seat whatever the census
        // beside it did. The unrelated process is NOT a Claude Code main either: it runs from a vendored libexec, so
        // `classify` reads it Vendor — a harness of SOME seat, not of these two. Neither seat's record names that
        // binary, so no seat's harness could be running it: its empty environ leaves the walk incomplete, and that is
        // nobody's absence. Each waiter is a child of its seat's own main, so its lineage proves it was started by that
        // main (an unregistered waiter with no main above it reads GHOST, not live).
        for (seat, pid, waiter_pid) in [("one", 6001i32, 7001i32), ("two", 6002, 7002)] {
            let env: Vec<(&str, &str)> = vec![("FLEET_CHAT_NAME", seat), ("CLAUDE_CONFIG_DIR", "/fixture/claude")];
            let argv: Vec<&str> = vec!["/usr/bin/fleet", "chat", "wait", "--seat", seat];
            put(pid, "claude", "/usr/bin/claude", &["/usr/bin/claude"], &env, None, 1);
            let fifo = root.join(format!("waiter-{seat}-fifo"));
            let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
            assert!(status.success(), "mkfifo failed for waiter {seat}");
            put(waiter_pid, "python3", "/usr/bin/python3", &argv, &env, Some(fifo.to_str().unwrap()), pid);
        }
        let vendored_exe = root.join(".local/libexec/fleet-vendor/other/bin/some-vendor-cli");
        fs::create_dir_all(vendored_exe.parent().unwrap()).unwrap();
        fs::write(&vendored_exe, b"").unwrap();
        put(6003, "MainThread", vendored_exe.to_str().unwrap(), &[vendored_exe.to_str().unwrap()], &[], None, 1);

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats")).with_global_dir(global.clone());
        for seat in ["one", "two"] {
            let Value::Object(mut rec) = json!({"seat": seat, "harness": "claude-native", "ts": "2026-12-01T00:00:00Z"}) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
        }
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&global);
        // The walk must be the REAL one over this fake /proc, so `with_runtime` is NOT used: a census_fn only feeds
        // SeatsDuty::walk_census*, and SeatsReads::procs builds its own RealProc over proc_dir.
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let rdr = reader(Arc::new(WakePlane::new()), Arc::clone(&reads), store, settings.clone());

        // The census the light read judges over: incomplete (one environ empty), but every source that answered says so.
        let procs = reads.procs();
        assert!(!procs.complete, "an empty environ must leave the walk incomplete: {:?}", procs);
        assert!(!procs.listing_failed, "the listing itself answered: {:?}", procs);
        assert_eq!(procs.env_unreadable.len(), 1, "exactly the one unrelated process is unreadable: {:?}", procs.env_unreadable);
        let (pid, why, word) = &procs.env_unreadable[0];
        assert_eq!((*pid, word.as_str()), (6003, "vendor"), "the unreadable process is named with its harness word: {:?}", procs.env_unreadable);
        assert!(why.contains("environ was empty"), "the cause is the census's own: {why}");

        // ARM (a): both agents have a proven live waiter, so both keep COVERED whatever the third process did.
        let said = rdr(&["one".to_string(), "two".to_string()], now);
        for seat in ["one", "two"] {
            let (verdict, why) = said.get(seat).and_then(|v| v.as_ref()).unwrap_or_else(|| panic!("{seat} said nothing: {said:?}"));
            assert_eq!(verdict, beacons::COVERED, "{seat}: {why}");
        }

        // ARM (b): the SAME incomplete walk with no waiter at all. A seat whose own processes read must not read DEAF
        // over another process's sake: it reads UNPROVEN, naming the process and the cause. Drop the two waiters from
        // the fake /proc (the seats' own claude mains stay, so each seat's own processes still read); the walk stays
        // incomplete because pid 6003's environ is still empty.
        for waiter_pid in [7001i32, 7002] {
            let _ = fs::remove_dir_all(proc_dir.join(waiter_pid.to_string()));
        }
        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let rdr = reader(Arc::new(WakePlane::new()), Arc::clone(&reads), ChatStore::new(&chat, &global), settings);
        let procs = reads.procs();
        assert!(!procs.complete, "the walk must still be incomplete beside the empty environ: {:?}", procs);
        assert!(procs.waiters.get("one").is_none_or(Vec::is_empty), "no waiter of this seat anymore: {:?}", procs.waiters);
        let said = rdr(&["one".to_string()], now);
        let (verdict, why) = said.get("one").and_then(|v| v.as_ref()).unwrap_or_else(|| panic!("one said nothing: {said:?}"));
        assert_ne!(verdict, beacons::DEAF, "an incomplete census proves no absence: {why}");
        assert_eq!(verdict, "UNPROVEN", "{why}");
        assert!(why.contains("6003") && why.contains("environ was empty"), "the unknown names the process and its cause: {why}");

        let _ = fs::remove_dir_all(&root);
    }
}