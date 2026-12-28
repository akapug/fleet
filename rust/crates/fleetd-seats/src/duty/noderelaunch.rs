//! THE HUB'S LEG ([`hub`]): a seat whose record names another node is relaunched there, by that node's own relaunch
//! owner, never on this box. The hub forwards the ask over the node's SSH alias, through the one node door a node's
//! tmux pane host already takes (crate::host::alias_argv and alias_command: the alias and its normal known_hosts,
//! `BatchMode`, stderr never kept), binding the session and cwd the hub's record holds, on its own
//! `relaunch-<seat>` thread, and logs the node's typed answer: a receipt naming the seat's process before and
//! after, or its refusal. No hub recipe, proxy identity, process manager, key or grant crosses this seam: the node
//! runs `fleet seat relaunch --node-local` as its own login, and its relaunch owner admits it by its own
//! `require_manage` and census. The binding words are assertions, never grants. The hub has already admitted its
//! own caller (one [`require_act`] lets, or a kernel act such as the node return's) before anything is forwarded.
//!
//! THE NODE'S LEG ([`receive`]): this box is the node. Its relaunch owner relaunches its own seat on the bound session and
//! cwd, proves a new process birth by its own complete census, and answers the receipt. Every refusal is also said on
//! stdout as one {"refused": text, "rc": rc} object ([`typed_refusal`]): the SSH hop keeps no stderr.
//!
//! A drained node's seats come back through here: `fleet seat return --node N` starts each one by its relaunch
//! (crate::nodedrain, duty/nodedoor.rs `start`), which the hub refused before this leg was ported, so every node seat
//! stayed in maintenance at zero capacity after a power cycle.

use super::*;
use super::relaunch::Underway;
use crate::host::{alias_argv, alias_command, AliasRefused, AliasRun};

pub(super) const WIRE: [&str; 2] = ["--node-session", "--node-cwd"];

/// Timeout (seconds) for one node resident census request (matches `host::tmux::TMUX_NODE_CENSUS_TIMEOUT_DEFAULT_S`).
const NODE_CENSUS_TIMEOUT_S: f64 = 2.0;
const TIMEOUT_KEYS: [&str; 3] = ["seats.relaunch_drain_s", "seats.relaunch_now_exit_s", "seats.start_confirm_s"];

pub(super) fn session_id(word: &str) -> bool {
    let parts: Vec<&str> = word.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn binding(record: &Map<String, Value>) -> Result<(String, String), &'static str> {
    let session = record.get("session").and_then(Value::as_str).filter(|s| session_id(s)).ok_or("recorded session UNKNOWN; no hub session fallback")?;
    let cwd = record.get("worktree").and_then(Value::as_str).filter(|c| Path::new(c).is_absolute() && !c.contains('\0')).ok_or("recorded cwd UNKNOWN")?;
    Ok((session.to_owned(), cwd.to_owned()))
}

fn refused(text: &str) -> CliAnswer {
    CliAnswer::refuse(1, format!("fleet seat relaunch: {text}"))
}

pub(super) fn json_answer(doc: &Value) -> CliAnswer {
    CliAnswer::out(0, fleetd_infra::pyjson::dumps_value(doc, Some(2), true).split('\n').map(str::to_owned).collect())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn hub(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, node: &str, words: &[&str], flags: &BTreeMap<&str, &str>, bools: &BTreeSet<&str>, held: Option<Underway>) -> CliAnswer {
    if !super::seatset::node_alias(node) {
        // CA4: an unread node still refuses, naming the reader, the re-read and that it FAILED.
        return refused(&format!("canonical node UNREAD (the reader FAILED, not a real hold) — the seat record's node (crate::census::remote_node) answered {} for seat {seat}; re-read with `fleet q seats` and `fleet seat show {seat}`, then relaunch. Nothing changed.", crate::pytext::py_repr(node)));
    }
    let (session, cwd) = match binding(record) { Ok(b) => b, Err(why) => return refused(why) };
    if flags.get("--cwd").is_some_and(|c| *c != cwd) {
        return refused("node cwd conflicts with its recorded cwd");
    }
    let now = bools.contains("--now");
    let drain = !now && !bools.contains("--no-drain");
    // --fresh: the node starts the seat's harness with no resume (duty/relaunch.rs `fresh_start`), through this same door.
    let fresh = bools.contains("--fresh");
    if bools.contains("--dry-run") {
        let turn = flags.get("--first-turn").copied();
        let doc = json!({"seat": seat, "node": node, "session": session, "cwd": cwd, "drain": drain, "now": now, "nothing_changed": true, "fresh": fresh, "first_turn": turn});
        if bools.contains("--json") { return json_answer(&doc); }
        let starts = if fresh { format!("fresh, no resume (leaves {session}, kept as session_prev)") } else { session.clone() };
        let mut lines = vec![
            format!("fleet seat relaunch {seat} - plan (nothing changed):"),
            format!("  node: {node}; session: {starts}; cwd: {cwd}; drain: {}", if drain { "True" } else { "False" }),
        ];
        if fresh {
            let said = if bools.contains("--no-first-turn") { "none".to_owned() } else { turn.map_or_else(|| "the spawn's default".to_owned(), |t| format!("{t:?}")) };
            lines.push(format!("  first turn: {said}"));
        }
        lines.push("  node-local launch admission and before/after census required; no hub recipe read".to_owned());
        return CliAnswer::out(0, lines);
    }
    // The drain is the node's: its relaunch owner reads the turn end its own hooks wrote. The hub forwards --now and
    // --no-drain to that drain, the reason and first turn as asked, and `--expect-pid` to be held there: the process it
    // names is the node's, whose census alone can prove it.
    let mut extra: Vec<String> = ["--now", "--no-drain", "--force", "--no-first-turn", "--fresh"].iter().filter(|f| bools.contains(**f)).map(|f| (*f).to_owned()).collect();
    let why = flags.get("--why").copied().or_else(|| words.get(1).copied());
    for (flag, value) in [("--why", why), ("--first-turn", flags.get("--first-turn").copied()), ("--expect-pid", flags.get("--expect-pid").copied())] {
        if let Some(value) = value { extra.extend([flag.to_owned(), value.to_owned()]); }
    }
    let log = duty.state_root.join("seats").join(format!("{seat}.relaunch.log"));
    let queued = CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat} queued on node {node} for session {session}; outcome: {}", log.display())]);
    let ask = Forward { seat: seat.to_owned(), node: node.to_owned(), session, cwd, extra, record: record.clone(), fresh };
    let (caller, sibling) = (call.caller.cloned(), duty.sibling());
    let duty_name = format!("relaunch-{seat}");
    match std::thread::Builder::new().name(duty_name.clone()).spawn(move || fleetd_infra::dutyio::fold(&duty_name, || ask.run(&sibling, caller.as_ref(), held))) {
        Ok(_) => queued,
        Err(e) => refused(&format!("its relaunch-{seat} thread did not start ({e}); nothing was sent to node {node}")),
    }
}

/// `act` run as `caller` (the asker's row as its request carried it): the forward's own thread asks its authority again.
fn as_caller<R>(caller: Option<&Value>, act: impl FnOnce(&Call<'_>) -> R) -> R {
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _name: &str) -> Option<bool> { None } }
    let request = Map::new();
    act(&Call { op: "cli.run", request: &request, caller, roster: &Nobody, deadline: std::time::Instant::now() + std::time::Duration::from_secs(300) })
}

/// One planned forward: it owns exactly the binding it planned, never a later record, session or node.
/// `fresh`: a --fresh ask, whose receipt names the new session the node started, never the one it left.
struct Forward { seat: String, node: String, session: String, cwd: String, extra: Vec<String>, record: Map<String, Value>, fresh: bool }

enum NodeErr { Refused(String), Failed(&'static str) }

impl Forward {
    fn run(self, duty: &SeatsDuty, caller: Option<&Value>, held: Option<Underway>) {
        let Forward { seat, .. } = &self;
        let denied = as_caller(caller, |call| require_act(duty, call, "fleet seat relaunch", "relaunch", seat, &self.record, &Beyond::default()).is_err());
        let outcome = if denied || !matches!(duty.register().get_map(seat), Ok(Some(ref now)) if *now == self.record) {
            Err(NodeErr::Failed("ValueError"))
        } else {
            self.relaunch(duty)
        };
        // A fresh start's new session is written to the hub's record inside its custody fence (its old one kept as
        // session_prev by crate::record), so the next relaunch binds the session the node now runs, not the one it left,
        // without clobbering concurrent updates made while SSH ran.
        let took = match (&outcome, self.fresh) {
            (Ok(doc), true) => doc.get("session").and_then(Value::as_str).map(|now| {
                let register = duty.register();
                let wrote = register.update_map(seat, |r| { r.insert("session".into(), json!(now)); true })
                    .map_err(|e| e.to_string())
                    .and_then(|ok| ok.then_some(()).ok_or_else(|| "no record".to_owned()));
                match wrote { Ok(()) => format!("; the hub's record names session {now}, session_prev {}", self.session), Err(why) => format!("; the hub's record did not take session {now} ({why})") }
            }),
            _ => None,
        };
        drop(held);
        let said = match outcome {
            Ok(doc) => format!("{}{}", fleetd_infra::pyjson::dumps_value(&doc, None, true), took.unwrap_or_default()),
            // The node's own typed answer that it did not act (`receive` -> `typed_refusal`), bounded here.
            Err(NodeErr::Refused(text)) => format!("remote relaunch REFUSED at node: {text}; no hub fallback"),
            // No replay or local fallback: a lost answer can mean the node acted, so the outcome stays UNKNOWN.
            Err(NodeErr::Failed(class)) => format!("remote relaunch UNKNOWN/refused ({class}); no hub fallback"),
        };
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
    }

    fn relaunch(&self, duty: &SeatsDuty) -> Result<Value, NodeErr> {
        use crate::host::Settings;
        let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        let ssh = hs.text("seats.node_census_ssh").unwrap_or_else(|_| "ssh".to_owned());
        let cli = hs.text("seats.node_census_cli").unwrap_or_else(|_| "fleet".to_owned());
        let mut words: Vec<String> = [cli.as_str(), "seat", "relaunch", &self.seat, "--node-local", "--node", &self.node, "--node-session", &self.session, "--node-cwd", &self.cwd]
            .iter().map(|w| (*w).to_owned()).collect();
        words.extend(self.extra.iter().cloned());
        let mut timeout: f64 = NODE_CENSUS_TIMEOUT_S + TIMEOUT_KEYS.iter().map(|key| hs.number(key).unwrap_or_else(|_| super::settings::shipped_num(key))).sum::<f64>();
        if !self.extra.iter().any(|f| matches!(f.as_str(), "--now" | "--no-drain" | "--force")) {
            let knobs = crate::helperdoor::Knobs::read(&hs);
            timeout += knobs.wait_s + knobs.cut_s;
        }
        let limit = hs.count("seats.node_census_bytes_max").map(|n| n.max(0) as usize).unwrap_or_else(|_| super::settings::shipped_num("seats.node_census_bytes_max") as usize);
        let argv = alias_argv(&ssh, &self.node, &words, false).map_err(|e| NodeErr::Failed(match e { AliasRefused::Unavailable(_) => "FileNotFoundError", AliasRefused::Invalid(_) => "ValueError" }))?;
        let (code, out) = alias_command(&argv, timeout, limit).map_err(|e| NodeErr::Failed(match e { AliasRun::TimedOut => "ConnectionError", AliasRun::Os(_) => "OSError", AliasRun::Oversize => "ValueError" }))?;
        if code != Some(0) {
            let chars = 300_usize;
            return Err(node_refusal(&out, chars).map_or(NodeErr::Failed("ConnectionError"), NodeErr::Refused));
        }
        let doc = fleetd_infra::json::decode_strict(&out).map_err(|_| NodeErr::Failed("ValueError"))?;
        self.bound(&doc).then_some(doc).ok_or(NodeErr::Failed("ValueError"))
    }

    fn bound(&self, doc: &Value) -> bool {
        let Some(map) = doc.as_object() else { return false };
        let keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
        if keys != BTreeSet::from(["node", "seat", "session", "cwd", "before", "after", "rc"]) { return false; }
        let text = |k: &str| map.get(k).and_then(Value::as_str);
        // A fresh start answers the new session it started, a uuid that is not the one it left.
        let session = if self.fresh { text("session").is_some_and(|s| session_id(s) && s != self.session) } else { text("session") == Some(self.session.as_str()) };
        if (text("node"), text("seat"), text("cwd")) != (Some(self.node.as_str()), Some(self.seat.as_str()), Some(self.cwd.as_str())) || !session
            || !(map["rc"].is_i64() && map["rc"].as_i64() == Some(0)) {
            return false;
        }
        let process = |v: &Value| v.as_array().is_some_and(|pair| pair.len() == 2
            && pair[0].as_i64().is_some_and(|pid| pid > 0) && pair[0].is_i64()
            && (pair[1].as_str().is_some_and(|s| !s.is_empty()) || (pair[1].is_i64() && pair[1].as_i64() != Some(0))));
        (map["before"].is_null() || process(&map["before"])) && process(&map["after"]) && map["before"] != map["after"]
    }
}

fn node_refusal(body: &[u8], chars: usize) -> Option<String> {
    let doc = fleetd_infra::json::decode_strict(body).ok()?;
    let map = doc.as_object()?;
    if map.len() != 2 || !map.get("rc").is_some_and(Value::is_i64) { return None; }
    let text = map.get("refused")?.as_str()?;
    let printable: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    Some(crate::pytext::clip(&crate::pytext::one_line(&printable), chars))
}

pub(super) fn typed_refusal(answer: CliAnswer) -> CliAnswer {
    if answer.rc == 0 { return answer; }
    let said = if answer.notes.is_empty() { answer.lines.clone() } else { answer.notes.clone() };
    let line = fleetd_infra::pyjson::dumps_value(&json!({"refused": said.join("\n"), "rc": answer.rc}), None, true);
    CliAnswer { lines: vec![line], notes: said, rc: answer.rc }
}

pub(super) fn receive(duty: &SeatsDuty, call: &Call<'_>, seat: &str, words: &[&str], flags: &BTreeMap<&str, &str>, bools: &BTreeSet<&str>) -> CliAnswer {
    typed_refusal(received(duty, call, seat, words, flags, bools))
}

fn local(duty: &SeatsDuty, seat: &str, bound: &(String, String)) -> Result<Option<(i32, u64)>, String> {
    let record = match duty.register().get_map(seat) {
        Ok(Some(r)) if crate::census::remote_node(&Value::Object(r.clone())).is_none() => r,
        _ => return Err("destination has no node-local seat record".to_owned()),
    };
    if binding(&record).ok().as_ref() != Some(bound) {
        return Err("destination record/session/cwd binding differs".to_owned());
    }
    let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|h| Path::new(h).is_absolute() && !h.contains('\0')) else {
        return Err("destination config home UNKNOWN".to_owned());
    };
    let census = duty.walk_census();
    if !census.complete() {
        return Err("destination local census UNKNOWN (the process table did not read whole, so absence is unproven)".to_owned());
    }
    if let Some(why) = census.names_unproven.get(seat) {
        return Err(format!("destination local census UNKNOWN ({why}, so absence is unproven)"));
    }
    let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
    let named: Vec<&crate::census::Row> = census.rows.iter().filter(|r| pids.contains(&r.pid) || (r.headless && r.seat.as_deref() == Some(seat))).collect();
    if named.is_empty() && pids.is_empty() { return census.absence(seat).map(|()| None).map_err(|why| format!("destination local census UNKNOWN: {why}")); }
    let mains: Vec<&&crate::census::Row> = named.iter().filter(|r| !r.child && !r.headless).collect();
    if mains.is_empty() {
        let all: Vec<String> = pids.iter().map(i32::to_string).chain(named.iter().filter(|r| !pids.contains(&r.pid)).map(|r| r.pid.to_string())).collect();
        return Err(format!("destination runs {} process(es) under {seat} but no main (pids {}); `fleet seat stop {seat}` ends them", all.len(), all.join(", ")));
    }
    let row = mains[0];
    if mains.len() != 1 || row.session.as_deref() != Some(bound.0.as_str()) || row.pid <= 0 || row.home.as_deref() != Some(home) {
        return Err("destination local process/session binding UNKNOWN (a live main runs whose binding does not read)".to_owned());
    }
    if row.starttime == 0 { return Err("destination process birth UNKNOWN".to_owned()); }
    Ok(Some((row.pid, row.starttime)))
}

fn drained(duty: &SeatsDuty, seat: &str) -> bool {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let cap = fleetd_infra::time::safe_duration_secs(hs.number("seats.relaunch_drain_s").unwrap_or_else(|_| super::settings::shipped_num("seats.relaunch_drain_s")).clamp(0.0, 86_400.0));
    let poll = fleetd_infra::time::safe_duration_secs(hs.number("seats.node_drain_poll_s").unwrap_or_else(|_| super::settings::shipped_num("seats.node_drain_poll_s")).clamp(0.05, 10.0));
    let until = std::time::Instant::now() + cap;
    loop {
        let census = duty.walk_census();
        let turn = duty.verdict_with(seat, &census, &duty.proc_root).ok().and_then(|(_, facts)| facts.turn.as_word().map(str::to_owned));
        match turn.as_deref() {
            None => return false,
            Some(crate::state::TURN_MID) => {
                let now = record::now_epoch();
                if duty.register().get_map(seat).ok().flatten().is_some_and(|rec| super::relaunch::own_turn_over_for(duty, seat, &rec, &census, now)) {
                    return true;
                }
            }
            Some(word) => return matches!(word, crate::state::TURN_BETWEEN | crate::state::TURN_ERRORED),
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() { return false; }
        std::thread::sleep(poll.min(left));
    }
}

fn wait_helpers(duty: &SeatsDuty, seat: &str, session: &str, by: &str) -> Result<Option<Option<crate::helperdoor::Door>>, String> {
    use crate::host::Settings;
    let Ok(Some(record)) = duty.register().get_map(seat) else { return Ok(None); };
    let Some(at) = super::relaunch::door_of(duty, &record, Some(session)) else { return Ok(None); };
    if at.reading_summary().idle() { return Ok(None); }
    let was = crate::helperdoor::read(&at.records_dir, seat);
    let ask = crate::helperdoor::Ask { by, work: None, at_once: false, drain: true };
    at.open(seat, ask).map_err(|why| format!("{seat}: its restart door did not open ({why})"))?;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let poll = fleetd_infra::time::safe_duration_secs(
        hs.number("seats.node_drain_poll_s")
            .unwrap_or_else(|_| super::settings::shipped_num("seats.node_drain_poll_s"))
            .clamp(0.05, 10.0),
    );
    loop {
        let Some(at) = super::relaunch::door_of(duty, &record, Some(session)) else {
            super::relaunch::door_kept(duty, seat, was);
            return Ok(None);
        };
        match super::relaunch::step_door(duty, seat, &at, false, at.knobs) {
            Ok(crate::helperdoor::Step::Due) => return Ok(Some(was)),
            Ok(crate::helperdoor::Step::Waits(_)) => {}
            Ok(crate::helperdoor::Step::Unread(why)) => {
                super::relaunch::door_kept(duty, seat, was);
                return Err(format!("{seat}: {why}; ending its process could cut a helper nobody listed, so nothing was typed, stopped or started. `fleet seat relaunch {seat}` waits for a reading; only `--now` from the owner or the seat's lead goes past it"));
            }
            Err(why) => {
                super::relaunch::door_kept(duty, seat, was);
                return Err(format!("{seat}: its restart door did not read ({why})"));
            }
        }
        let left = crate::helperdoor::read(&at.records_dir, seat)
            .filter(|d| d.coming())
            .map(|d| fleetd_infra::time::safe_duration_secs((d.until - at.now).max(0.0)))
            .unwrap_or(poll);
        std::thread::sleep(poll.min(left.max(std::time::Duration::from_millis(10))));
    }
}

fn received(duty: &SeatsDuty, call: &Call<'_>, seat: &str, words: &[&str], flags: &BTreeMap<&str, &str>, bools: &BTreeSet<&str>) -> CliAnswer {
    // No plan ever reaches this wire, and no caller manufactures a session, cwd or node by adding flags.
    let wire = |k: &str| flags.get(k).copied().filter(|v| !v.is_empty());
    let (Some(node), Some(session), Some(cwd)) = (wire("--node"), wire(WIRE[0]), wire(WIRE[1])) else { return refused("incomplete node binding wire") };
    if bools.contains("--dry-run") { return refused("incomplete node binding wire"); }
    let bound = (session.to_owned(), cwd.to_owned());
    if flags.get("--cwd").is_some_and(|c| *c != cwd) {
        return refused("destination cwd conflicts with binding");
    }
    let mut args: Vec<String> = vec![seat.to_owned()];
    args.extend(["--now", "--no-drain", "--force", "--no-first-turn", "--fresh"].iter().filter(|f| bools.contains(**f)).map(|f| (*f).to_owned()));
    let why = flags.get("--why").copied().or_else(|| words.get(1).copied());
    for (flag, value) in [("--why", why), ("--cwd", flags.get("--cwd").copied()), ("--first-turn", flags.get("--first-turn").copied()), ("--expect-pid", flags.get("--expect-pid").copied())] {
        if let Some(value) = value { args.extend([flag.to_owned(), value.to_owned()]); }
    }
    let Ok(_held) = duty.hold_start(seat, call.caller_text("name").unwrap_or("caller")) else { return refused("destination lifecycle lock refused") };
    let before = match local(duty, seat, &bound) { Ok(b) => b, Err(why) => return refused(&why) };
    // The process an ask names, held before a turn end is waited on and again by the relaunch itself.
    if let Some(pid) = flags.get("--expect-pid").and_then(|word| word.trim().parse::<i32>().ok()).filter(|pid| before.map(|b| b.0) != Some(*pid)) {
        return refused(&format!("{seat} runs as {} now, not the process {pid} that was asked about; nothing was typed, queued, stopped or started", before.map_or("nothing".to_owned(), |b| format!("pid {}", b.0))));
    }
    let mut waited_door: Option<Option<crate::helperdoor::Door>> = None;
    if before.is_none() {
        // No process: no turn to drain and no pane to interrupt, so it starts fresh on its recorded session.
        args.retain(|w| w != "--now");
        if !args.iter().any(|w| w == "--no-drain") { args.insert(1, "--no-drain".to_owned()); }
    } else if !bools.contains("--now") && !bools.contains("--no-drain") {
        if !drained(duty, seat) { return refused("destination turn boundary UNKNOWN; nothing started"); }
        let by = call.caller_text("name").unwrap_or("caller");
        let skip_helpers = bools.contains("--force")
            || by == crate::helperdoor::WALL_SWITCH
            || super::lifecycle::by_the_owner(duty, call);
        if !skip_helpers {
            match wait_helpers(duty, seat, session, by) {
                Ok(waited) => waited_door = waited,
                Err(why) => return refused(&why),
            }
        }
        args.insert(1, "--no-drain".to_owned());
    }
    let answer = super::relaunch::relaunch_with(
        duty,
        call,
        &args,
        RelaunchAnswer::AtEnd,
        super::relaunch::Asked::Held { cut_due: waited_door.is_some() },
    );
    if answer.rc != 0 {
        if let Some(was) = waited_door {
            super::relaunch::door_kept(duty, seat, was);
        }
        return answer;
    }
    // A fresh start is proven on the new session its start published to this record, in the same cwd, never the one left.
    let bound = if !bools.contains("--fresh") { bound } else {
        match duty.register().get_map(seat).ok().flatten().and_then(|r| binding(&r).ok()).filter(|b| b.1 == bound.1 && b.0 != bound.0) {
            Some(now) => now,
            None => return refused(&format!("node start UNKNOWN: its fresh start published no new session to {seat}'s record (it left {})", bound.0)),
        }
    };
    let after = match local(duty, seat, &bound) { Ok(a) => a, Err(why) => return refused(&format!("node start UNKNOWN: {why}")) };
    let Some(after) = after.filter(|a| Some(*a) != before) else {
        let queued = crate::relaunchqueue::read(&duty.state_root.join("seats"), seat).map(|_| format!(" (its relaunch is queued to its turn end: {})", answer.lines.join(" "))).unwrap_or_default();
        return refused(&format!("node start UNKNOWN: {}{queued}", if after.is_none() { "no process came up" } else { "no new process birth observed" }));
    };
    json_answer(&json!({"seat": seat, "node": node, "session": bound.0, "cwd": cwd, "before": before.map(|(p, b)| json!([p, b])), "after": [after.0, after.1], "rc": 0}))
}
