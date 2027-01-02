//! THE CLASS: a seat ends its turn naming an assignment it is about to start, no turn follows, and its lane sits
//! idle until a person notices. Nothing puts the item in front of the seat once the turn that named it is over.
//!
//! THE CURE, one line, once per assignment revision. A seat that duty 2 reads between turns (its own Listening verdict),
//! that is not held on purpose (`fleetd_seats::health_read::seat_hold`: rested, set aside, wanted down, walled, frozen),
//! and that owns an assignment it has not started for longer than `seats.idle_assigned.after_s` gets, through the one
//! `fleet seat type` door (the hold gate, the empty-box proof and the presence check,
//! `fleetd_seats::duty::type_as`):
//!
//!   start your open assignment <id>: <title>
//!
//! AN ASSIGNMENT IS TYPED STATE. The class this must never become: a model's closing prose turned into the fleet's work
//! queue. The items come only from two ledgers: duty 8's task row (id, owner, status, title, revision) and duty 9's
//! owed-ask ledger (id, sender, generation). A line a turn's close names, with no ledger row behind it, is not an
//! assignment; the hint a caller may bind only reorders typed items, never supplies one.
//!
//! DEDUPE is (seat, assignment id, revision): a task row's `native_revision` (duty 8's sha256 over the record, so any
//! edit is a new revision and a re-claim is a new item) or a chat ask's generation. A revision already typed is never
//! typed again, and a new revision decides afresh. A held line spends no revision, so a later sweep decides again.
//!
//! NO WAKE STORM: because any edit is a new revision, the revision alone would let a busy row type a line on every edit,
//! and a held or refused door would be asked again each look (each ask a fresh pane notice). So a seat gets at most ONE
//! line attempt in any `REPEAT_DEFAULT` (600 s), whatever its rows, revisions or the door's answer; the
//! oldest unspent assignment goes first, the next waits its window. The latch is `<global>/.state/idle-assigned.json`,
//! {"spent": {seat: {id: revision}}, "at": {seat: epoch of the last attempt}}.
//!
//! OFF BY ZERO: `seats.idle_assigned.after_s` 0 (or less) returns before reading anything. The default, 120 s, is long
//! enough that a seat starting its work in the same turn is not nagged and short enough that a lane is not left idle.

use std::path::{Path, PathBuf};

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::seat_passes::lifecycle::{progress_at, same_seat};
use fleetd_bones::seat_passes::parse_ts_epoch;
use fleetd_infra::fs::{create_private_dirs, replace_atomic, ReplaceOptions};
use fleetd_seats::duty::{seat_type_as, TypeAs};
use fleetd_seats::SeatsDuty;
use fleetd_bones::Bones;
use serde_json::{Map, Value};

use std::collections::{BTreeMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::{values, Rows};

/// The latch file under the fleet's global dir.
pub const LATCH: [&str; 2] = [".state", "idle-assigned.json"];

/// The label the door marks the line with, and the pass the sweep acts as.
pub const SENDER: &str = "seat-events";

/// The setting that makes the owner's own answer on a row (its last act at or after anyone else's) hold the row.
pub const OWNER_ANSWER_HOLDS: &str = "seats.idle_assigned.owner_answer_holds";
/// Inlined timings for the idle-assigned sweep.
pub const AFTER_DEFAULT: f64 = 120.0;
/// Wake-storm bound in seconds: at most one line attempt per seat in any window of this many seconds.
pub const REPEAT_DEFAULT: f64 = 600.0;
/// Seconds between idle-assigned sweeps (prior default of seats.idle_assigned.look_s).
pub const LOOK_DEFAULT: f64 = 60.0;
/// Maximum lines typed per idle-assigned sweep (prior default of seats.idle_assigned.per_sweep).
pub const PER_SWEEP_DEFAULT: usize = 3;
pub const OWNER_ANSWER_HOLDS_DEFAULT: bool = true;
/// How long past its written end a stand-down whose re-test is owed still holds its row, as
/// [`crate::actuator::standdown_hold`] takes it: three days, so a weekend passes before a parked row counts as work again.
pub const STANDDOWN_LIFT_S: f64 = 72.0 * 3600.0;

/// The ledger registration this body is (`ledger/duty5.jsonl`).
pub const TICK: &str = "timer:kernel:tick:idle-assigned";
const DOC: &str = "each Listening seat with an unstarted open assignment past its idle window, one typed line per repeat window";

/// The word duty 2's classifier answers for a seat between turns whose listener is armed (one const, never a literal here).
use fleetd_seats::state::LISTENING;

/// One typed assignment a seat owns and has not started.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// A task row id or a chat ask id.
    pub id: String,
    /// A task row's `title`, or a chat ask's own owed line (clipped): never prose a model wrote this turn.
    pub title: String,
    /// The dedupe revision: a task row's `native_revision`, a chat ask's generation (else its id).
    pub revision: String,
    /// When it was assigned, epoch seconds: a task row's progress stamp, a chat ask's `ts`.
    pub assigned_at: f64,
}

/// The words every typed assignment line opens with: the stop guard (fleetd-hooks away_ending, away.ending_refuses_idle_act)
/// reads a prompt carrying them as an act owed this turn.
pub const LINE_LEAD: &str = "start your open assignment";

/// The one fixed line the door types (it adds `[from seat-events] `): a task row's title or the ask's own owed line.
pub fn line(a: &Assignment) -> String {
    format!("{LINE_LEAD} {}: {}", a.id, a.title)
}

/// One seat a sweep types to this pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub seat: String,
    pub assignment: Assignment,
}

/// One registered seat as duty 2 reads it: its verdict word, or why it did not read, and the register record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatRead {
    pub seat: String,
    pub state: Result<String, String>,
    pub record: Map<String, Value>,
}

/// Every input a sweep reads. A read that fails is UNKNOWN: the seats it covers are not acted on, never read as absent.
#[derive(Debug, Clone)]
pub struct Reads {
    /// Duty 2's register and verdicts.
    pub seats: Result<Vec<SeatRead>, String>,
    /// Duty 8's union view: every task row, id to row.
    pub rows: Result<Vec<(String, Value)>, String>,
    /// Duty 9's owed asks, by seat.
    pub asks: BTreeMap<String, Result<Vec<Assignment>, String>>,
}

/// What a sweep types through: the one door.
pub trait Seams {
    fn type_line(&self, seat: &str, text: &str) -> TypeAs;
}

/// The decision, pure. `holds` answers why a seat is held (Err: its hold record did not read); held and unreadable
/// seats are never due. `hint` names a typed id to put first: it reorders typed items and can never supply one.
/// The latch: the revisions spent, and when each seat was last given a line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Latch {
    /// {seat: {id: revision}}.
    pub spent: Map<String, Value>,
    /// {seat: epoch of the last line attempt}.
    pub at: Map<String, Value>,
}

/// The timings: an assignment is due once it sits `after_s`; a seat gets one attempt per `repeat_s`; one sweep types at
/// most `per_sweep` lines (the rest wait the next sweep, oldest seat-assignment first is not promised across seats); a
/// stand-down whose until has passed holds while its re-test is owed, at most `lift_max_s` past it; `owner_answer_holds`
/// makes the owner's own answer on a row hold it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub after_s: f64,
    pub repeat_s: f64,
    pub per_sweep: usize,
    pub lift_max_s: f64,
    pub owner_answer_holds: bool,
}

#[allow(clippy::too_many_arguments)] // the four reads, the clock and the timing: one argument each, none derivable
pub fn plan(
    seats: &[SeatRead],
    rows: &[(String, Value)],
    asks: &BTreeMap<String, Result<Vec<Assignment>, String>>,
    latch: &Latch,
    holds: &dyn Fn(&SeatRead) -> Result<Option<String>, String>,
    hint: &dyn Fn(&str) -> Option<String>,
    now: f64,
    timing: Timing,
    seat_aliases: &BTreeMap<String, String>,
) -> (Map<String, Value>, Vec<Due>) {
    let rules = super::offer::Rules::of_values(&Map::new(), None).with_lift_s(timing.lift_max_s);
    plan_with_rules(seats, rows, asks, latch, holds, hint, now, timing, seat_aliases, &rules)
}

#[allow(clippy::too_many_arguments)] // the reads, clock, timing, lineage and shared offer rules
pub fn plan_with_rules(
    seats: &[SeatRead],
    rows: &[(String, Value)],
    asks: &BTreeMap<String, Result<Vec<Assignment>, String>>,
    latch: &Latch,
    holds: &dyn Fn(&SeatRead) -> Result<Option<String>, String>,
    hint: &dyn Fn(&str) -> Option<String>,
    now: f64,
    timing: Timing,
    seat_aliases: &BTreeMap<String, String>,
    rules: &super::offer::Rules,
) -> (Map<String, Value>, Vec<Due>) {
    let mut next = Map::new();
    let mut due = Vec::new();
    if timing.after_s <= 0.0 {
        return (next, due);
    }
    for read in seats {
        let seat = read.seat.as_str();
        let Ok(state) = &read.state else { continue };
        if state != LISTENING || !matches!(holds(read), Ok(None)) {
            continue;
        }
        // One attempt per seat per window: a stamp inside it holds every line, however many rows or revisions wait. A
        // stamp in the future (a clock that stepped back) holds nothing: one extra line is bounded, a seat silenced until
        // the clock catches up is not.
        if latch.at.get(seat).and_then(Value::as_f64).is_some_and(|at| (0.0..timing.repeat_s).contains(&(now - at))) {
            continue;
        }
        if due.len() >= timing.per_sweep {
            break;
        }
        let mut open = unstarted_with_rules(&seat.to_lowercase(), rows, now, timing, seat_aliases, rules);
        if let Some(Ok(more)) = asks.get(seat) {
            open.extend(more.iter().cloned());
        }
        open.sort_by(|a, b| a.assigned_at.total_cmp(&b.assigned_at).then_with(|| a.id.cmp(&b.id)));
        if let Some(want) = hint(seat) {
            if let Some(i) = open.iter().position(|a| a.id == want) {
                open.swap(0, i);
            }
        }
        let prior = latch.spent.get(seat).and_then(Value::as_object);
        let seen = |id: &str| prior.and_then(|p| p.get(id)).and_then(Value::as_str).map(str::to_owned);
        // The latch holds the exact revision last handed to the door, compared whole: a revision can carry any character
        // (a fallback is `<id>@<assigned>`), so a prefix test would let one spend another. `next` carries only what a
        // sweep may spend, and `sweep` merges it in after the door answers, so a held line is never spent. The first
        // unspent assignment past `after_s` is the seat's one line; a spent one never blocks the next.
        let Some(first) = open.iter().find(|a| seen(&a.id).as_deref() != Some(a.revision.as_str()) && now - a.assigned_at >= timing.after_s) else { continue };
        {
            due.push(Due { seat: seat.to_owned(), assignment: first.clone() });
            next.insert(seat.to_owned(), Value::Object(Map::from_iter([(first.id.clone(), Value::String(first.revision.clone()))])));
        }
    }
    (next, due)
}

fn owner_matches(owner: &str, seat_lower: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    !owner.trim().is_empty() && same_seat(owner.trim(), seat_lower, seat_aliases)
}

/// [`unstarted`] judged against `rules` (wired from live settings in [`sweep`] / [`run_sweep_with_door`]).
pub fn unstarted_with_rules(
    seat_lower: &str,
    rows: &[(String, Value)],
    now: f64,
    timing: Timing,
    seat_aliases: &BTreeMap<String, String>,
    rules: &super::offer::Rules,
) -> Vec<Assignment> {
    let mut out = Vec::new();
    for (id, row) in rows {
        if row.get("status").and_then(Value::as_str) != Some("open") {
            continue;
        }
        let owner = row.get("owner").and_then(Value::as_str).unwrap_or("").trim();
        if !owner_matches(owner, seat_lower, seat_aliases) {
            continue;
        }
        if row.get("refs").and_then(Value::as_array).is_some_and(|refs| refs.iter().filter_map(Value::as_str).any(|r| r.to_lowercase().starts_with(CLAIMED))) {
            continue;
        }
        if rules.why_not_offer(row, now).is_some() {
            continue;
        }
        if timing.owner_answer_holds && sweep_answered(row, seat_lower, seat_aliases) {
            continue;
        }
        let Some(assigned) = progress_at(row, seat_lower) else { continue };
        let revision = row.get("native_revision").and_then(Value::as_str).filter(|r| !r.is_empty()).map_or_else(|| format!("{id}@{assigned}"), str::to_owned);
        let title = row.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map_or_else(|| id.clone(), |t| t.chars().take(160).collect());
        out.push(Assignment { id: id.clone(), title, revision, assigned_at: assigned });
    }
    out
}

/// The claim ref prefix `fab task claim` writes (`claimed:<seat>`).
const CLAIMED: &str = "claimed:";

/// Whether the row's owner has answered it: its own last act is at or after the last act on the row by anyone else. Acts
/// are typed (who, when): the inline comments, the stamped event (`by`, `at`), the touch, and, by no seat (so never the
/// owner's), the custody change and the filing. Stand-downs are checked separately, including their expiry.
/// The owner's stamped event counts only past the filing, so a
/// row its owner filed and never answered is not answered by its own `add`. No owner act is no answer.
pub fn answered(row: &Value, owner_lower: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    answered_acts(row, owner_lower, seat_aliases, None, false)
}

/// Whether the row's owner had answered it before `before` (epoch seconds): [`answered`] over only the acts older than the write stamped at `before`.
pub fn answered_before(row: &Value, owner_lower: &str, seat_aliases: &BTreeMap<String, String>, before: f64) -> bool {
    answered_acts(row, owner_lower, seat_aliases, Some(before), false)
}

fn sweep_answered(row: &Value, owner_lower: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    answered_acts(row, owner_lower, seat_aliases, None, true)
}

/// [`answered`], and [`answered_before`] when `before` names an instant: acts at or after it do not count.
fn answered_acts(row: &Value, owner_lower: &str, seat_aliases: &BTreeMap<String, String>, before: Option<f64>, sweep: bool) -> bool {
    let (mut mine, mut theirs): (Option<f64>, Option<f64>) = (None, None);
    let mut act = |by: Option<&str>, at: Option<f64>| {
        let Some(at) = at.filter(|a| a.is_finite()) else { return };
        if before.is_some_and(|b| at >= b) {
            return;
        }
        let slot = if by.is_some_and(|b| same_seat(b.trim(), owner_lower, seat_aliases)) { &mut mine } else { &mut theirs };
        *slot = Some(slot.map_or(at, |s| s.max(at)));
    };
    // What the row's last stamped event is: a comment write stamps `touched` with it too (verbs/write.rs), so in the
    // sweep's reading the touch and the stamp of a comment are one event, not two.
    let last_ev = row.as_object().and_then(crate::record::answer_stamp).and_then(|stamp| stamp.get("ev")).and_then(Value::as_str).map(str::to_owned);
    let last_ev_comment = last_ev.as_deref() == Some("comment");
    for c in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        // Native comments carry `at`; handoffs and older comments carry `ts`.
        let at = c.get("at").and_then(parse_ts_epoch).or_else(|| c.get("ts").and_then(parse_ts_epoch));
        let by = c.get("by").and_then(Value::as_str);
        if sweep && !by.is_some_and(|b| same_seat(b.trim(), owner_lower, seat_aliases)) {
            continue;
        }
        act(by, at);
    }
    if let Some(touch) = row.get("touched") {
        if !(sweep && last_ev_comment) {
            act(touch.get("by").and_then(Value::as_str), touch.get("ts").and_then(parse_ts_epoch));
        }
    }
    // Native `created` and `at` use fractional seconds. `ts` is floor-to-second, so preferring the
    // earlier of the two would mistake an owner's initial filing for an answer.
    let filed = row.get("created").and_then(parse_ts_epoch).or_else(|| row.get("ts").and_then(parse_ts_epoch));
    if let Some(stamp) = row.as_object().and_then(crate::record::answer_stamp) {
        let stamped = stamp.get("at").and_then(parse_ts_epoch);
        let stamped_by = stamp.get("by").and_then(Value::as_str);
        let stamp_is_owner = stamped_by.is_some_and(|b| same_seat(b.trim(), owner_lower, seat_aliases));
        let skip_another_seat_comment = sweep && last_ev_comment && !stamp_is_owner;
        if !skip_another_seat_comment {
            if stamp_is_owner {
                // The owner's own filing (`add` stamps `at` = `created`) is no answer, under a former name too: read the
                // stamp with the same lineage the act slot reads, or a row its renamed owner filed and never answered
                // reads as answered.
                act(stamped_by, stamped.filter(|at| filed.is_none_or(|f| *at > f)));
            } else {
                act(stamped_by, stamped);
            }
        }
    }
    act(None, row.get("takeover").and_then(|t| t.get("ts")).and_then(parse_ts_epoch));
    act(None, row.get("custody_updated").and_then(parse_ts_epoch));
    if sweep {
        act(None, row.get("reopen_at").and_then(parse_ts_epoch));
        act(None, row.get("next_at").and_then(parse_ts_epoch));
        act(None, row.get("reopened_wrong_end").and_then(|r| r.get("at")).and_then(parse_ts_epoch));
    }
    act(None, filed);
    mine.is_some_and(|m| theirs.is_none_or(|t| m >= t))
}

/// Whether a seat — anyone but fleetd's own bookkeeping — acted on `row` after `after` (epoch seconds): the same act walk as [`answered`] (the inline comments, the touch, the stamped event), an act being a `by`/`at` pair stamped later than `after` whose actor is not `fleetd`.
pub fn acted_after(row: &Value, after: f64) -> bool {
    let act = |by: Option<&str>, at: Option<f64>| {
        at.filter(|a| a.is_finite() && *a > after)
            .is_some() && !by.is_some_and(|b| b.trim().eq_ignore_ascii_case("fleetd"))
    };
    for c in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        // Native comments carry `at`; handoffs and older comments carry `ts`.
        let at = c.get("at").and_then(parse_ts_epoch).or_else(|| c.get("ts").and_then(parse_ts_epoch));
        if act(c.get("by").and_then(Value::as_str), at) {
            return true;
        }
    }
    if let Some(touch) = row.get("touched") {
        if act(touch.get("by").and_then(Value::as_str), touch.get("ts").and_then(parse_ts_epoch)) {
            return true;
        }
    }
    if let Some(stamp) = row.as_object().and_then(crate::record::answer_stamp) {
        if act(stamp.get("by").and_then(Value::as_str), stamp.get("at").and_then(parse_ts_epoch)) {
            return true;
        }
    }
    false
}

/// One sweep over the bound reads and door. Err is a latch that will not read or write: nothing is typed past it.
#[allow(clippy::too_many_arguments)] // the reads, the clock, the setting and the door, one argument each
pub fn sweep(global: &Path, reads: &Reads, now: f64, timing: Timing, holds: &dyn Fn(&SeatRead) -> Result<Option<String>, String>, hint: &dyn Fn(&str) -> Option<String>, door: &dyn Seams) -> Result<Swept, String> {
    if timing.after_s <= 0.0 {
        return Ok(Swept::default());
    }
    let path = latch_path(global);
    let latch = read_latch(&path)?;
    sweep_with_latch(global, &path, latch, reads, now, timing, holds, hint, door, &fleetd_seats::record::current_names(global))
}

#[allow(clippy::too_many_arguments)] // the root, latch, reads, clock, setting and door, one argument each
fn sweep_with_latch(root: &Path, path: &Path, latch: Latch, reads: &Reads, now: f64, timing: Timing, holds: &dyn Fn(&SeatRead) -> Result<Option<String>, String>, hint: &dyn Fn(&str) -> Option<String>, door: &dyn Seams, seat_aliases: &BTreeMap<String, String>) -> Result<Swept, String> {
    if timing.after_s <= 0.0 {
        return Ok(Swept::default());
    }
    let seats = reads.seats.as_ref().map_err(Clone::clone)?;
    let rows = reads.rows.as_ref().map_err(Clone::clone)?;
    let (mut spend, due) = if rows.is_empty() {
        plan(seats, rows, &reads.asks, &latch, holds, hint, now, timing, seat_aliases)
    } else {
        let rules = super::offer::Rules::of_root(root).with_lift_s(timing.lift_max_s);
        plan_with_rules(seats, rows, &reads.asks, &latch, holds, hint, now, timing, seat_aliases, &rules)
    };
    let mut out = (Vec::new(), Vec::new(), Vec::new());
    let mut merged = latch.clone();
    for d in due {
        // Every attempt is stamped, whatever the door answers: a held or refused line waits its window like a sent one.
        merged.at.insert(d.seat.clone(), serde_json::json!(now));
        match door.type_line(&d.seat, &line(&d.assignment)) {
            // A held line spends nothing: the seat is latched nothing here, and the first pass that reads it free decides.
            TypeAs::Held(why) => { spend.remove(&d.seat); out.2.push((d.seat.clone(), why)) }
            // A refusal (no live pane, a box that holds a person's text) delivered nothing, so it spends no revision either:
            // the seat's stamp alone holds it until its window passes.
            TypeAs::Refused(why) => { spend.remove(&d.seat); out.1.push((d.seat.clone(), why)) }
            TypeAs::Usage => out.1.push((d.seat.clone(), "the line was empty".into())),
            TypeAs::Sent(_) => out.0.push((d.seat.clone(), d.assignment.id.clone())),
        }
    }
    for (seat, marks) in spend {
        let mut seat_marks = merged.spent.get(&seat).and_then(Value::as_object).cloned().unwrap_or_default();
        seat_marks.extend(marks.as_object().cloned().unwrap_or_default());
        merged.spent.insert(seat, Value::Object(seat_marks));
    }
    if merged != latch {
        write_latch(path, &merged)?;
    }
    Ok(out)
}

/// What one sweep did: the (seat, id) lines typed, the (seat, why) refusals, the (seat, why) holds.
pub type Swept = (Vec<(String, String)>, Vec<(String, String)>, Vec<(String, String)>);

/// The latch path under `global`.
pub fn latch_path(global: &Path) -> PathBuf {
    LATCH.iter().fold(global.to_path_buf(), |p, part| p.join(part))
}

/// The latch as it reads; Err (nothing typed past it) when it does not read as the two maps.
pub fn read_latch(path: &Path) -> Result<Latch, String> {
    let doc = match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| match v { Value::Object(m) => Some(m), _ => None }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Latch::default()),
        Err(e) => return Err(format!("the idle-assigned latch {} did not read ({e})", path.display())),
    };
    let part = |doc: &Map<String, Value>, k: &str| match doc.get(k) {
        None => Some(Map::new()),
        Some(Value::Object(m)) => Some(m.clone()),
        Some(_) => None,
    };
    doc.and_then(|d| Some(Latch { spent: part(&d, "spent")?, at: part(&d, "at")? }))
        .ok_or_else(|| format!("the idle-assigned latch {} does not read as {{spent, at}}", path.display()))
}

fn write_latch(path: &Path, latch: &Latch) -> Result<(), String> {
    create_private_dirs(path.parent().unwrap_or(path)).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc = serde_json::json!({"v": 2, "spent": latch.spent, "at": latch.at});
    let body = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the idle-assigned latch {}: {e:?}", path.display()))
}

/// Duty 9's owed asks for one seat: `due` answers only unacked asks, so a due row is the un-started one; its ledger row
/// supplies the generation (the revision) and `ts`, and the line `due` words is the title.
pub fn chat_asks(store: &fleetd_chat::store::ChatStore, seat: &str, now: f64) -> Result<Vec<Assignment>, String> {
    use fleetd_chat::{deliverable, delivery, owedasks};
    let names = || deliverable::seat_names(seat, &delivery::seat_scope(store, seat));
    let (rows, _stale) = owedasks::due(store, seat, names, now, &owedasks::Settings::of(store))?;
    let ledger = fleetd_infra::fs::read_regular(&owedasks::ledger_path(store, seat, "owed")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    let asks = ledger.get("asks").and_then(Value::as_object);
    let mut out = Vec::new();
    for (id, line) in rows {
        let Some(id) = id else { continue };
        let ask = asks.and_then(|m| m.get(&id));
        let assigned = ask.and_then(|a| a.get("ts")).and_then(parse_ts_epoch).unwrap_or(now);
        let revision = ask.and_then(|a| a.get("generation")).map_or_else(|| id.clone(), |g| if let Value::String(s) = g { s.clone() } else { g.to_string() });
        out.push(Assignment { id, title: line.chars().take(160).collect(), revision, assigned_at: assigned });
    }
    Ok(out)
}

// =====================================================================================================================
// the resident body, on duty 5's clock
// =====================================================================================================================

/// What the composition binds: duty 2's seats, duty 8's rows, duty 9's store, the freeze directory.
pub struct Binds {
    pub seats: Arc<SeatsDuty>,
    pub rows: Rows,
    pub chat: fleetd_chat::store::ChatStore,
    pub freeze_dir: String,
    pub root: PathBuf,
}

struct Tick {
    binds: Arc<Binds>,
    /// The fleet's global dir: the latch's home, and the settings file each pass reads live.
    root: PathBuf,
    busy: Arc<AtomicBool>,
    /// What the last finished sweep came to, answered by the next look: Ok(typed or refused anything), or why it failed.
    last: Arc<Mutex<Option<Result<bool, String>>>>,
}

/// The pass's timing and cadence from the settings file, each a setting with its shipped default.
fn timing(root: &Path) -> (Timing, f64) {
    let v = values(root);
    let owner_answer_holds = v.get(OWNER_ANSWER_HOLDS).and_then(Value::as_bool).unwrap_or(OWNER_ANSWER_HOLDS_DEFAULT);
    let lift_max_s = STANDDOWN_LIFT_S;
    let timing = Timing { after_s: AFTER_DEFAULT, repeat_s: REPEAT_DEFAULT, per_sweep: PER_SWEEP_DEFAULT, lift_max_s, owner_answer_holds };
    (timing, LOOK_DEFAULT)
}

/// Filter union rows to `status == "open"` entries owned by an eligible seat before deep-cloning into `Value::Object`.
fn filter_open_rows(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    eligible_owners: &HashSet<String>,
    seat_aliases: &BTreeMap<String, String>,
) -> Vec<(String, Value)> {
    if eligible_owners.is_empty() {
        return Vec::new();
    }
    rows.iter()
        .filter(|(_, row)| {
            if row.get("status").and_then(Value::as_str) != Some("open") {
                return false;
            }
            let owner = row.get("owner").and_then(Value::as_str).unwrap_or("").trim();
            !owner.is_empty()
                && eligible_owners
                    .iter()
                    .any(|seat| same_seat(owner, seat, seat_aliases))
        })
        .map(|(id, row)| (id.clone(), Value::Object(row.as_ref().clone())))
        .collect()
}

/// One sweep's reads. Duty 9's owed asks and cloned open task rows are read only for a Listening seat that is neither
/// held nor inside its `repeat_s` cooldown window: no other seat can be due this sweep. Uses `records_and_verdicts()`
/// (cached seat records, shared 10 s `CensusCache`, short-circuiting `verdict_only_with_proc`) instead of uncached
/// `seat_reads()`.
fn reads_with_latch(
    binds: &Binds,
    now: f64,
    timing: Timing,
    latch: &Latch,
    holds: &dyn Fn(&SeatRead) -> Result<Option<String>, String>,
) -> Reads {
    let seats: Result<Vec<SeatRead>, String> = binds.seats.records_and_verdicts().map(|reads| {
        reads
            .into_iter()
            .map(|(seat, (record, state))| SeatRead { seat, state, record })
            .collect()
    });
    let mut eligible_owners: HashSet<String> = HashSet::new();
    let mut asks: BTreeMap<String, Result<Vec<Assignment>, String>> = BTreeMap::new();
    if let Ok(list) = &seats {
        for s in list.iter().filter(|s| s.state.as_ref().is_ok_and(|w| w == LISTENING)) {
            if !matches!(holds(s), Ok(None)) {
                continue;
            }
            if latch
                .at
                .get(&s.seat)
                .and_then(Value::as_f64)
                .is_some_and(|at| (0.0..timing.repeat_s).contains(&(now - at)))
            {
                continue;
            }
            eligible_owners.insert(s.seat.to_lowercase());
            asks.insert(s.seat.clone(), chat_asks(&binds.chat, &s.seat, now));
        }
    }
    let seat_aliases = &fleetd_seats::record::current_names(&binds.root);
    let rows: Result<Vec<(String, Value)>, String> =
        (binds.rows)().map(|rows| filter_open_rows(rows.as_ref(), &eligible_owners, seat_aliases));
    Reads { seats, rows, asks }
}

/// One live sweep over `binds` through `door`, reading `idle-assigned.json` once and seat verdicts through
/// `SeatsDuty::records_and_verdicts()`.
pub fn run_sweep_with_door(
    binds: &Binds,
    root: &Path,
    now: f64,
    timing: Timing,
    door: &dyn Seams,
) -> Result<Swept, String> {
    if timing.after_s <= 0.0 {
        return Ok(Swept::default());
    }
    let path = latch_path(root);
    let latch = read_latch(&path)?;
    let wall = fleetd_seats::walldoor::Door::new(root);
    let holds = |read: &SeatRead| {
        let hold = fleetd_seats::health_read::seat_hold(root, &read.seat, &read.record, &binds.freeze_dir, now)?;
        // The automatic prepaid wake ends the rest before typing, but still owns the turn.
        Ok(hold.or_else(|| wall.owes_credit_turn(&read.seat).then(|| "awaiting a prepaid retry answer".to_owned())))
    };
    let r = reads_with_latch(binds, now, timing, &latch, &holds);
    sweep_with_latch(root, &path, latch, &r, now, timing, &holds, &|_| None, door, &fleetd_seats::record::current_names(&binds.root))
}

/// Unconditionally releases `Tick::busy` when the worker exits or unwinds, so a worker panic never wedges the tick.
struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn run_worker(
    busy: Arc<AtomicBool>,
    last: Arc<Mutex<Option<Result<bool, String>>>>,
    work: impl FnOnce() -> Result<bool, String>,
) {
    let _guard = BusyGuard(busy);
    let result = match catch_unwind(AssertUnwindSafe(work)) {
        Ok(res) => res,
        Err(_) => Err("the idle-assigned sweep's worker panicked".to_string()),
    };
    match last.lock() {
        Ok(mut g) => *g = Some(result),
        Err(p) => *p.into_inner() = Some(result),
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let (timing, look_s) = timing(&self.root);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(look_s));
        let said = match self.last.lock() { Ok(mut g) => g.take(), Err(p) => p.into_inner().take() };
        let outcome = match said {
            Some(Err(why)) => Outcome::Failed(why),
            Some(Ok(true)) => Outcome::Changed,
            _ => Outcome::Unchanged,
        };
        if timing.after_s <= 0.0 || self.busy.swap(true, Ordering::SeqCst) {
            return outcome;
        }
        let (binds, root, busy, last) = (Arc::clone(&self.binds), self.root.clone(), Arc::clone(&self.busy), Arc::clone(&self.last));
        let spawned = std::thread::Builder::new().name("idle-assigned".into()).spawn(move || {
            run_worker(busy, last, move || {
                let door = Door { seats: Arc::clone(&binds.seats) };
                fleetd_infra::dutyio::fold("idle-assigned", || run_sweep_with_door(&binds, &root, now, timing, &door).map(|s| !(s.0.is_empty() && s.1.is_empty())))
            });
        });
        match spawned {
            Ok(_) => outcome,
            Err(e) => {
                self.busy.store(false, Ordering::SeqCst);
                Outcome::Failed(format!("the idle-assigned sweep's worker did not start: {e}"))
            }
        }
    }
}

/// The one door: `seat_type_as` on the seat's own pane host and the wall clock.
struct Door {
    seats: Arc<SeatsDuty>,
}

impl Seams for Door {
    fn type_line(&self, seat: &str, text: &str) -> TypeAs {
        seat_type_as(&self.seats, seat, SENDER, text)
    }
}

/// Mount the tick on duty 5's clock (the ledger row `timer:kernel:tick:idle-assigned`), over the fleet's global dir. Its
/// first sweep is one look after the start, never at it: a start reads nothing for it (lifecycle's restart byte bound).
pub fn mount(bones: &Bones, global: &Path, binds: Binds) -> Result<(), String> {
    let root = global.to_path_buf();
    let (_, look_s) = timing(&root);
    bones
        .mount(TICK, Mount { inputs: Vec::new(), due_in: Some(fleetd_infra::time::safe_duration_secs(look_s)), at_start: false, doc: DOC.into(), body: Box::new(Tick { binds: Arc::new(binds), root, busy: Arc::default(), last: Arc::default() }) })
        .map_err(|e| format!("duty 8 idle-assigned: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worker_panic_clears_busy_flag_and_records_failure_instead_of_wedging() {
        let busy = Arc::new(AtomicBool::new(true));
        let last: Arc<Mutex<Option<Result<bool, String>>>> = Arc::new(Mutex::new(None));
        run_worker(Arc::clone(&busy), Arc::clone(&last), || {
            panic!("simulated sweep panic")
        });
        assert!(
            !busy.load(Ordering::SeqCst),
            "busy must be cleared when the worker panics"
        );
        let got = last.lock().unwrap().take();
        match got {
            Some(Err(msg)) => assert!(msg.contains("panicked"), "unexpected panic error: {msg}"),
            other => panic!("expected recorded panic Err, got {other:?}"),
        }

        // Subsequent sweep after panic runs normally.
        assert!(!busy.swap(true, Ordering::SeqCst));
        run_worker(Arc::clone(&busy), Arc::clone(&last), || Ok(true));
        assert!(!busy.load(Ordering::SeqCst));
        assert_eq!(last.lock().unwrap().take(), Some(Ok(true)));
    }

    #[test]
    fn filter_open_rows_skips_closed_and_non_eligible_owners_while_keeping_case_insensitive_matches() {
        let make = |id: &str, owner: &str, status: &str| {
            let Value::Object(map) = json!({"id": id, "owner": owner, "status": status}) else {
                unreachable!()
            };
            (id.to_owned(), Arc::new(map))
        };
        let union: BTreeMap<String, Arc<Map<String, Value>>> = [
            make("task/1", "worker-a", "open"),
            make("task/2", " Worker-A ", "open"),
            make("task/3", "worker-a", "closed"),
            make("task/4", "worker-b", "open"),
            make("task/5", "", "open"),
        ]
        .into_iter()
        .collect();

        let no_lineage = BTreeMap::new();
        let empty = filter_open_rows(&union, &HashSet::new(), &no_lineage);
        assert!(empty.is_empty());

        let eligible = HashSet::from(["worker-a".to_string()]);
        let filtered = filter_open_rows(&union, &eligible, &no_lineage);
        let ids: Vec<&str> = filtered.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["task/1", "task/2"]);
    }

    #[test]
    fn filter_open_rows_keeps_a_former_name_row_of_a_renamed_seat_and_still_drops_another_seat() {
        let make = |id: &str, owner: &str| {
            let Value::Object(map) = json!({"id": id, "owner": owner, "status": "open"}) else {
                unreachable!()
            };
            (id.to_owned(), Arc::new(map))
        };
        let union: BTreeMap<String, Arc<Map<String, Value>>> =
            [make("task/1", "worker-old"), make("task/2", "worker-b")].into_iter().collect();
        let lineage = BTreeMap::from([("worker-old".to_string(), "worker-now".to_string())]);

        let eligible = HashSet::from(["worker-now".to_string()]);
        let filtered = filter_open_rows(&union, &eligible, &lineage);
        let ids: Vec<&str> = filtered.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["task/1"], "the seat's own row under its former name was dropped by the exact-string filter");
    }
}
