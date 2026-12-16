//! The one rest door run after a rest record is written (gen3 `fleetd/seats/atrest.py::quiet`):
//! bring the seat to zero requests, and say what happened, as the event records it.
//!
//! THE READING (gen3 `_turn`). One fresh census: an incomplete one proves nothing (`unproven`); no live process of the seat
//! is `stopped`; a seat on another node is never judged or touched from here; a live seat whose mains record no single
//! session is unproven; else the session's hook record or transcript says whether its own turn ended. An ended Claude
//! parent is at rest only when the planner's live census finds no subagent still running or holding a background shell.
//!
//! THE STOP (`wake::rest::quiet`, the decision the verb shares). Only a hand that may end the seat's turn stops it
//! mid-turn. An interrupt is ONE Escape into the seat's own live pane, and only a claude harness is typed into. THE BOX
//! IS READ AS THE RECUT READS IT (gen3 `recut.type_into_empty`, `host::gate_send`): a Claude Code pane's box is autosuggest
//! and is not read for emptiness, but a person seen in the pane (`host::attended`) stops the key; a pane whose agent the
//! host does not name as Claude is typed into only when its box reads empty, and an unknown box is never typed into. After
//! the key, the hook record is read until it says the turn ended, bounded by `door.bound`, named in the answer.
//!
//! THE FREEZE (gen3 `_freeze_for_rest`): a seat no key can stop (a vendor CLI's pane has none) is frozen through
//! [`SeatsDuty::freeze_for_rest`], its slice or its pane's own scope, with the note it reads after the thaw; a refused freeze
//! reads `unproven` with the freezer's words, never a silent rest.

use crate::host::{attended, draft_counts, gate_send, BoxClock, Draft, Gate, HostError, PaneHost};
use crate::wake::rest::TurnState;
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

/// The one key that ends a Claude Code turn and leaves its session (gen3 verbs.py `ESCAPE`); two open its rewind menu.
pub const ESCAPE: &str = "\u{1b}";
/// How often the hook record is read again while an interrupted turn ends.
const LOOK_S: f64 = 0.25;

/// A hand's press of the door, bound by the front for a door outside this crate (the owner door's Rest, gen3
/// ownerweb.py `rest_seat` -> atrest.py `quiet`): (seat, may this hand end its turn, the label its notes name) -> what
/// bringing the seat to rest did. Its wait is the verb's own bound, `seats.rest_quiet_s` (gen3: the owner door has no
/// deadline of its own, so it keeps the verb's bound).
pub type Press = Arc<dyn Fn(&str, bool, &str) -> Value + Send + Sync>;

/// The planner's full census: session id, parent transcript path, budget in seconds; unread is never zero.
pub type LiveSubagents = Arc<dyn Fn(&str, &str, f64) -> Result<u64, String> + Send + Sync>;

/// What one at-rest pass reads and binds: the label its notes name the door by, the pane host (None when the server
/// binds none), the wait's bound and its name, how long two box reads stand apart (`seats.presence_settle_s`), and the
/// clock it sleeps on.
pub struct Door<'a> {
    pub label: &'a str, pub host: Option<&'a dyn PaneHost>, pub bound: (&'a str, f64),
    pub settle_s: f64, pub clock: BoxClock<'a>,
}

/// A folder outlives its children. Ask the existing census about each matching Claude subagents tree (gen3 `_subagent_trees`).
fn live_children(duty: &SeatsDuty, session: &str, record: &Map<String, Value>) -> Result<u64, String> {
    let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()).ok_or("its record names no config home")?;
    if Path::new(session).file_name().and_then(|n| n.to_str()) != Some(session) {
        return Err("the session id is not a transcript name".into());
    }
    let projects = Path::new(home).join("projects");
    let unread = |e: std::io::Error| format!("{} did not list ({})", projects.display(), e.kind());
    for entry in std::fs::read_dir(&projects).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let kind = entry.file_type().map_err(unread)?;
        if !kind.is_dir() && !kind.is_symlink() { continue; }
        let project = entry.path();
        let folder = project.join(session).join("subagents");
        match std::fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} did not read ({})", folder.display(), e.kind())),
            Ok(_) => {}
        }
        if !folder.is_dir() { return Err(format!("{} did not read as a directory", folder.display())); }
        let project = project.to_str().ok_or("the transcript path is not UTF-8")?;
        let (live, budget) = duty.rest_child_census()?;
        let count = live(session, &format!("{project}/{session}.jsonl"), budget)?;
        if count != 0 { return Ok(count); }
    }
    Ok(0)
}

/// Keep the parent-turn reader (including its transcript fallback) and check children only before reporting quiet.
pub(crate) fn session_turn(duty: &SeatsDuty, session: &str, now: f64, record: &Map<String, Value>) -> (Option<&'static str>, String) {
    let (state, why) = duty.session_turn(session, now, record);
    // Its hooks dated the turn's end but work of its session is in flight (crate::working): no Escape, as for a child.
    if state == Some(crate::working::WORKING) {
        return (Some("CHILD_BUSY"), why);
    }
    if !matches!(state, Some("IDLE" | "ERRORED"))
        || !matches!(record.get("harness").and_then(Value::as_str), Some("claude-native" | "claude-proxy")) {
        return (state, why);
    }
    match live_children(duty, session, record) {
        Ok(0) => (state, why),
        // Do not send a new Escape merely because a child outlasted its parent turn.
        Ok(count) => (Some("CHILD_BUSY"), format!("{why}, but at least {count} live subagent(s) still hold its session")),
        Err(how) => (None, format!("{why}, but its live subagents could not be counted ({how})")),
    }
}

/// gen3 `_turn`: ("stopped" | "IDLE" | "ERRORED" | "BUSY" | "CHILD_BUSY", or None when unproven; the live session; why).
fn turn(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, now: f64) -> (Option<&'static str>, Option<String>, String) {
    let census = duty.walk_census();
    let unread: Vec<String> = census.sources.iter().filter_map(|(source, state)| match state {
        crate::census::SourceState::Unreadable(why) => Some(format!("{source:?}: {why}")),
        _ => None,
    }).collect();
    if !unread.is_empty() || !census.unclassified.is_empty() {
        let why = if unread.is_empty() { format!("{} pids could not be classified", census.unclassified.len()) } else { unread.join("; ") };
        return (None, None, format!("{seat}'s process census is incomplete ({why}), so this rest cannot prove the seat is at zero requests"));
    }
    let live: Vec<&crate::census::Row> = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.headless).collect();
    if live.is_empty() { return (Some("stopped"), None, "It has no live process, so it makes no requests.".into()); }
    if let Some(node) = record.get("node").and_then(Value::as_str).filter(|n| !n.is_empty() && *n != "local") {
        return (None, None, format!("{seat} has live process(es) on node {node}, and nothing here can read or quiet a turn there, so this \
                                     rest cannot prove the seat is at zero requests (`fleet seat stop {seat}` ends them, then this rest holds)"));
    }
    let held: std::collections::BTreeSet<Option<&str>> = live.iter().filter(|r| !r.child).map(|r| r.session.as_deref()).collect();
    let session = match held.into_iter().collect::<Vec<_>>().as_slice() {
        [Some(one)] => (*one).to_owned(),
        _ => return (None, None, format!("{seat} has live process(es) but records no session uniquely, so nothing tells its turn's end \
                                          from here (`fleet seat stop {seat}` ends them, then this rest holds)")),
    };
    match session_turn(duty, &session, now, record) {
        (None, why) => (None, Some(session), format!("{seat}'s turn state does not read ({why}), so this rest cannot prove the seat is at zero requests")),
        (Some(state), why) => (Some(state), Some(session), why),
    }
}

/// gen3 `atrest.turn`: (state, why), is `seat` between turns, as a rest that may not end one reads it: "stopped" (no live
/// process), "IDLE" or "ERRORED" (its turn ended), "BUSY", or None (unproven: the census, the node or the session does not
/// say). A derived rest lands only on a seat this reads idle (duty 10's family rest, gen3 incident 11-27 13:55Z).
pub fn turn_state(duty: &SeatsDuty, seat: &str, now: f64) -> (Option<&'static str>, String) {
    let record = duty.register().get_map(seat).ok().flatten().unwrap_or_default();
    let (state, _session, why) = turn(duty, seat, &record, now);
    (state, why)
}

/// One Escape into the seat's live pane through the recut's box gate (module doc). Ok(true) once its turn reads ended
/// inside the bound, Ok(false) when it did not, Err when no key was typed.
fn interrupt(duty: &SeatsDuty, record: &Map<String, Value>, session: &str, door: &mut Door<'_>) -> Result<bool, String> {
    let host = door.host.ok_or("no pane host is bound here")?;
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).ok_or("no live pane is its")?;
    let pane = host.list(Some(5.0)).map_err(|e| format!("its pane host did not answer ({e})"))?
        .into_iter().find(|p| p.handle == handle).ok_or_else(|| format!("its pane {handle} is not listed"))?;
    if !pane.alive { return Err(format!("the pane {handle} is listed but dead")); }
    let mut read = || -> Draft { host.draft(handle).unwrap_or_else(|| Err(HostError::unreadable("the host reads no input box"))) };
    let now = (door.clock.now)();
    let person = if draft_counts(pane.agent.as_deref()) { None } else { attended(&mut read, None, None, door.settle_s, now, door.clock.sleep) };
    match gate_send(&read(), pane.agent.as_deref(), person) {
        Gate::Pass => {}
        Gate::Refuse { why } => return Err(format!("no key was typed: {why}")),
        Gate::Box { why, .. } => return Err(format!("no key was typed: a person is in the pane ({why})")),
    }
    host.send(handle, ESCAPE, false).map_err(|e| format!("the pane host refused the Escape ({e})"))?;
    let deadline = (door.clock.now)() + door.bound.1.max(0.0);
    loop {
        match session_turn(duty, session, crate::record::now_epoch(), record).0 {
            Some("IDLE" | "ERRORED") => return Ok(true),
            None => return Ok(false),
            Some(_) if (door.clock.now)() >= deadline => return Ok(false),
            Some(_) => (door.clock.sleep)(LOOK_S),
        }
    }
}

/// gen3 `quiet` behind every door (the owner door's Rest): what bringing `seat` to rest did, as the event records it.
/// `interrupt_ok` is the caller's answer to "may this hand end the seat's turn".
pub fn at_rest(duty: &SeatsDuty, seat: &str, interrupt_ok: bool, door: &mut Door<'_>) -> Value {
    let Some(record) = duty.register().get_map(seat).ok().flatten() else {
        return json!({"outcome": "unproven", "said": format!("{seat} has no seat record that reads; the rest record stands")});
    };
    let (state, session, why) = turn(duty, seat, &record, crate::record::now_epoch());
    let turn = match (state, session) {
        (None | Some("CHILD_BUSY"), _) => return json!({"outcome": "unproven", "sentence": null, "notes": [format!("{}: {why}", door.label)]}),
        (Some("stopped"), _) => return json!({"outcome": "stopped", "sentence": why, "notes": []}),
        (Some("BUSY"), Some(session)) => (TurnState::MidTurn, session),
        (Some(_), _) => (TurnState::Idle(why), String::new()),
    };
    let (name, quiet_s, label) = (door.bound.0.to_owned(), door.bound.1, door.label);
    let at = crate::wake::rest::quiet(
        seat, record.get("harness").and_then(Value::as_str), &duty.relaunch_at_once(seat, Some(&record)), label, turn.0, interrupt_ok, quiet_s,
        || interrupt(duty, &record, &turn.1, door), || duty.freeze_at_rest(seat, label),
    );
    json!({"outcome": at.outcome, "sentence": at.sentence, "notes": at.notes, "bound": name})
}
