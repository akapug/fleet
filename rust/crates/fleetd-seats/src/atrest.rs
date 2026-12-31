
use crate::host::{attended, draft_counts, gate_send, pane_turn, BoxClock, Draft, Gate, HostError, PaneHost, PANE_BUSY};
use crate::wake::rest::TurnState;
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const ESCAPE: &str = "\u{1b}";
/// How often the hook record is read again while an interrupted turn ends.
const LOOK_S: f64 = 0.25;

pub type Press = Arc<dyn Fn(&str, bool, &str) -> Value + Send + Sync>;

/// The planner's full census: session id, parent transcript path, budget in seconds; unread is never zero.
pub type LiveSubagents = Arc<dyn Fn(&str, &str, f64) -> Result<u64, String> + Send + Sync>;

/// The planner's count of a Devin session's running subagents over the CLI's own store: the store, the session, the start
/// of the process that holds it (a head last touched before it died with an earlier run); unread is never zero.
pub type DevinSubagents = Arc<dyn Fn(&std::path::Path, &str, Option<f64>) -> Result<u64, String> + Send + Sync>;

/// The census's verdict on each subagent transcript under one Claude session's `subagents/` folder
/// (`fleetd_planner::census::helper_census`): `Ok(rows)`, one `(id, path, verdict)` for each subagent; `Err(why)` = the session
/// walk did not read -> UNKNOWN. It answers who runs NOW, by live processes: once the process is gone it names nobody who
/// waited for a shell, so no list of who was cut is made from it (crate::helperdoor `ending`).
pub type ClaudeHelperRows = Arc<dyn Fn(&Path) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> + Send + Sync>;

/// One subagent now: running and how, ended (finished, stopped, interrupted or notified), or a tail that did not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperVerdict { Runs(crate::helperdoor::Runs), Ended, Unread }

/// The census's live helper count for one seat of any counted family (Claude, agy, Devin) given its register record,
/// live process ids, and `/proc` (`fleetd_planner::census::helper_census`). `Err(why)` is UNKNOWN, never 0.
pub type SeatHelpers = Arc<dyn Fn(&Map<String, Value>, &[i32], &Path) -> Result<usize, String> + Send + Sync>;

/// One read of a seat's RUNNING helpers (`fleetd_planner::census::helpers_of`), given its register record, its live processes and the process table's root: `Ok(lines)`,
/// one `{id, label, act, age_s, state}` per running child; `Err(why)` = the walk did not read, never an empty list.
pub type HelperLines = Arc<dyn Fn(&Map<String, Value>, &[i32], &std::path::Path) -> Result<Vec<Value>, String> + Send + Sync>;

/// The census's live Devin subagents by held session (`{session: count}` where `count > 0`) for one seat, given its
/// register record, live process ids, and `/proc` (`fleetd_planner::census::helper_census`). `Err(why)` is UNKNOWN, never 0.
pub type DevinSessions = Arc<dyn Fn(&Map<String, Value>, &[i32], &Path) -> Result<BTreeMap<String, u64>, String> + Send + Sync>;

/// THE ONE helper-counting census bound by the front from `fleetd_planner::census::helper_census`:
/// `helperdoor::living`, `relaunch.rs`, `seatmem::devin_helpers` and `precompute::helpers_of` all ask this reader
/// instead of walking transcripts or `/proc` independently.
#[derive(Clone)]
pub struct HelperCensus {
    pub claude_rows: ClaudeHelperRows,
    pub seat_helpers: SeatHelpers,
    pub devin_sessions: DevinSessions,
}

/// What one at-rest pass reads and binds: the label its notes name the door by, the pane host (None when the server
/// binds none), the wait's bound and its name, how long two box reads stand apart (`seats.presence_settle_s`), and the
/// clock it sleeps on.
pub struct Door<'a> {
    pub label: &'a str, pub host: Option<&'a dyn PaneHost>, pub bound: (&'a str, f64),
    pub settle_s: f64, pub clock: BoxClock<'a>,
}

/// A folder outlives its children.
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

fn turn(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, now: f64) -> (Option<&'static str>, Option<String>, String) {
    turn_with(duty, seat, record, now, &duty.walk_census())
}

fn turn_with(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, now: f64, census: &crate::census::Census) -> (Option<&'static str>, Option<String>, String) {
    let unread: Vec<String> = census.sources.iter().filter_map(|(source, state)| match state {
        crate::census::SourceState::Unreadable(why) => Some(format!("{source:?}: {why}")),
        _ => None,
    }).collect();
    if !unread.is_empty() || !census.unclassified.is_empty() {
        let why = if unread.is_empty() { format!("{} pids could not be classified", census.unclassified.len()) } else { unread.join("; ") };
        return (None, None, format!("{seat}'s process census is incomplete ({why}), so this rest cannot prove the seat is at zero requests"));
    }
    let live: Vec<&crate::census::Row> = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.headless).collect();
    if let (true, Some(why)) = (live.is_empty(), census.unproven(seat)) {
        return (None, None, format!("whether {seat} runs is UNKNOWN ({why}), so this rest cannot prove the seat is at zero requests"));
    }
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

pub fn turn_state(duty: &SeatsDuty, seat: &str, now: f64) -> (Option<&'static str>, String) {
    let record = duty.register().get_map(seat).ok().flatten().unwrap_or_default();
    let (state, _session, why) = turn(duty, seat, &record, now);
    (state, why)
}

/// Which of `seats` (name, record) are between two turns with no helper running, over one walk of the processes: Some(true) idle, Some(false) at work, None where that does not read, or where no process of the seat runs.
pub(crate) fn idle_of<'a>(duty: &SeatsDuty, seats: &[(&'a str, &Map<String, Value>)], now: f64) -> BTreeMap<&'a str, Option<bool>> {
    if seats.is_empty() { return BTreeMap::new(); }
    let census = duty.walk_census_cached();
    seats.iter().map(|&(seat, record)| {
        let idle = match turn_with(duty, seat, record, now, &census).0 {
            Some("IDLE" | "ERRORED") => {
                // A family whose helpers have no count of their own shows them as processes of the seat.
                let beside = census.rows.iter().any(|r| r.seat.as_deref() == Some(seat) && (r.child || r.headless));
                match duty.helpers_running_with_census(record, &census) {
                    Some(n) => Some(n == 0 && !beside),
                    None if crate::recipe::program_row(record).is_some_and(|f| matches!(f.name, "agy" | "devin" | "pi")) => None,
                    None => Some(!beside),
                }
            }
            Some("stopped") | None => None,
            Some(_) => Some(false),
        };
        (seat, idle)
    }).collect()
}

/// One latch poll only. Construct inside the poll, never at mount. Only observations share
/// the walk: an ended turn that could open a relaunch must stand on its own fresh read.
pub fn latch_turns(duty: Arc<SeatsDuty>) -> impl Fn(&str, f64) -> (Option<&'static str>, String) {
    latch_turns_with(duty, SeatsDuty::walk_census)
}

fn latch_turns_with<'a>(duty: Arc<SeatsDuty>, walk: impl Fn(&SeatsDuty) -> crate::census::Census + 'a)
    -> impl Fn(&str, f64) -> (Option<&'static str>, String) + 'a
{
    let pass = std::cell::OnceCell::new();
    move |seat, now| {
        let record = || duty.register().get_map(seat).ok().flatten().unwrap_or_default();
        let shared = pass.get().is_some();
        let (state, _, why) = turn_with(&duty, seat, &record(), now, pass.get_or_init(|| walk(&duty)));
        if shared && state.is_some_and(|s| fleetd_bones::loops::LATCH_ENDED.contains(&s)) {
            let (state, _, why) = turn_with(&duty, seat, &record(), now, &walk(&duty));
            return (state, why);
        }
        (state, why)
    }
}

pub fn free_hung_turn(duty: &SeatsDuty, record: &Map<String, Value>, door: &mut Door<'_>) -> Result<bool, String> {
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("its record names no session")?;
    // A lost reply can follow dispatch. Spend the incident without claiming its turn ended.
    interrupt(duty, record, session, door).map(|result| matches!(result, Interrupt::Ended))
}

enum Interrupt {
    Ended,
    TimedOut,
    Unconfirmed(HostError),
}

/// One Escape into the seat's live pane through the box gate. Only a refusal BEFORE dispatch is Err.
fn interrupt(duty: &SeatsDuty, record: &Map<String, Value>, session: &str, door: &mut Door<'_>) -> Result<Interrupt, String> {
    let host = door.host.ok_or("no pane host is bound here")?;
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).ok_or("no live pane is its")?;
    let pane = host.list(Some(5.0)).map_err(|e| format!("its pane host did not answer ({e})"))?
        .into_iter().find(|p| p.handle == handle).ok_or_else(|| format!("its pane {handle} is not listed"))?;
    if !pane.alive { return Err(format!("the pane {handle} is listed but dead")); }
    // A line fleet itself is still typing there moves the box too, and was taken for a person: written to and then
    // rested, an agent worked on.
    let typing = pane_turn(handle).ok_or_else(|| format!("no key was typed: {PANE_BUSY}"))?;
    let mut read = || -> Draft { host.draft(handle).unwrap_or_else(|| Err(HostError::unreadable("the host reads no input box"))) };
    let person = if draft_counts(pane.agent.as_deref()) { None } else { attended(&mut read, door.settle_s, door.clock.sleep) };
    match gate_send(&read(), pane.agent.as_deref(), person) {
        Gate::Pass => {}
        Gate::Refuse { why } => return Err(format!("no key was typed: {why}")),
        Gate::Person { why } => return Err(format!("no key was typed: a person is in the pane ({why})")),
    }
    if let Err(e) = host.send(handle, ESCAPE, false) {
        return Ok(Interrupt::Unconfirmed(e));
    }
    drop(typing);
    let deadline = (door.clock.now)() + door.bound.1.max(0.0);
    loop {
        match session_turn(duty, session, crate::record::now_epoch(), record).0 {
            Some("IDLE" | "ERRORED") => return Ok(Interrupt::Ended),
            _ if (door.clock.now)() >= deadline => return Ok(Interrupt::TimedOut),
            _ => (door.clock.sleep)(LOOK_S),
        }
    }
}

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
        || match interrupt(duty, &record, &turn.1, door)? {
            Interrupt::Ended => Ok(true),
            Interrupt::TimedOut => Ok(false),
            Interrupt::Unconfirmed(e) => Err(format!("the pane host refused the Escape ({e})")),
        }, || duty.freeze_at_rest(seat, label),
    );
    json!({"outcome": at.outcome, "sentence": at.sentence, "notes": at.notes, "bound": name})
}
