
use crate::host::{attended, draft_counts, gate_send, BoxClock, Draft, Gate, HostError, PaneHost};
use crate::wake::rest::TurnState;
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

pub const ESCAPE: &str = "\u{1b}";
/// How often the hook record is read again while an interrupted turn ends.
const LOOK_S: f64 = 0.25;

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
        Gate::Person { why } => return Err(format!("no key was typed: a person is in the pane ({why})")),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latch_busy_poll_walks_once_and_the_next_poll_sees_a_departure() {
        use crate::census::{walk, RealProc};
        use fleetd_bones::loops::{LatchPoller, SeatRegister};
        use fleetd_infra::proc::thread_read_bytes;
        use std::{cell::Cell, collections::BTreeMap, fs, os::unix::fs::symlink};

        let root = std::env::temp_dir().join(format!("g5-latch-busy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let state = root.join(".state");
        let proc = RealProc { root: root.join("proc") };
        let duty = Arc::new(SeatsDuty::new(&root, &state, None));
        fs::create_dir_all(state.join("harness-sessions")).unwrap();
        fs::create_dir_all(root.join("projects")).unwrap();
        let mut seats = BTreeMap::new();
        for pid in 5101..=5104 {
            let seat = format!("busy-{pid}");
            let session = format!("11111111-2222-4333-8444-55555555{pid}");
            let dir = proc.root.join(pid.to_string());
            fs::create_dir_all(dir.join("fd")).unwrap();
            fs::write(dir.join("stat"), format!("{pid} (claude) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {} {}\n", 1000 + pid, "0 ".repeat(30))).unwrap();
            fs::write(dir.join("cmdline"), "claude\0").unwrap();
            fs::write(dir.join("environ"), format!("HOME={}\0FLEET_CHAT_NAME={seat}\0PAD={}\0", root.display(), "x".repeat(8192))).unwrap();
            symlink("/usr/local/bin/claude", dir.join("exe")).unwrap();
            symlink(&root, dir.join("cwd")).unwrap();
            symlink("/dev/pts/9", dir.join("fd/0")).unwrap();
            fs::write(state.join(format!("harness-sessions/{pid}.json")), json!({"pid":pid,"start":(1000+pid).to_string(),"session":session}).to_string()).unwrap();
            let path = crate::gather::counters_path(&root, &session);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, json!({"call-at":999}).to_string()).unwrap();
            let mut record = json!({"seat":seat,"session":session,"session_pid":pid,"harness":"claude-native","config_home":root});
            crate::record::put_map(&duty.register(), &seat, record.as_object_mut().unwrap()).unwrap();
            seats.insert(seat, pid);
        }
        let mut poller = LatchPoller::new(60.0);
        let mut poll = |now| {
            let walks = Cell::new(0);
            let census = |duty: &SeatsDuty| { walks.set(walks.get() + 1); walk(&proc, &duty.walk_options()) };
            let turns = latch_turns_with(Arc::clone(&duty), census);
            let read = thread_read_bytes().unwrap();
            let events = poller.poll(now, || Ok(seats.clone()), |seat| {
                let rec = duty.register().get_map(seat).unwrap().unwrap();
                SeatRegister { session: Some(rec["session"].as_str().unwrap().into()), session_pid: Some(seats[seat]), turn_stamp: None }
            }, |session, at| {
                let seat = format!("busy-{}", &session[32..]);
                let (state, why) = turns(&seat, at);
                (state.map(str::to_owned), Some(why))
            });
            let bytes = thread_read_bytes().unwrap() - read;
            println!("latch busy at {now}: {} walks, {bytes} rchar", walks.get());
            (events, walks.get(), bytes)
        };
        let (first, a, cold) = poll(1000.0);
        assert_eq!(first.iter().filter(|e| e.data["state"] == "BUSY").count(), 4, "{first:?}");
        let (same, b, warm) = poll(1060.0);
        assert!(same.is_empty());
        fs::remove_dir_all(proc.root.join("5104")).unwrap();
        let (changed, c, _) = poll(1120.0);
        assert_eq!(changed.len(), 1, "{changed:?}");
        assert_eq!(changed[0].data["state"], "stopped");
        assert!((32768..65536).contains(&cold) && (32768..65536).contains(&warm));
        assert_eq!([a, b, c], [1, 1, 1]);

        // A later seat disappears during this poll. Its ended hook cannot open an obligation.
        let turns = latch_turns_with(Arc::clone(&duty), |duty| walk(&proc, &duty.walk_options()));
        assert_eq!(turns("busy-5101", 1180.0).0, Some("BUSY"));
        let path = crate::gather::counters_path(&root, "11111111-2222-4333-8444-555555555102");
        fs::write(path, json!({"turn-ended-at":1179,"turn-ended-error":"fixture"}).to_string()).unwrap();
        fs::remove_dir_all(proc.root.join("5102")).unwrap();
        assert_eq!(turns("busy-5102", 1180.0).0, Some("stopped"));
        fs::remove_dir_all(root).unwrap();
    }
}
