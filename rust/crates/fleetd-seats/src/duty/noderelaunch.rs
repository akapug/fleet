//! A node seat's relaunch, both legs (gen3 fleetd/seats/noderelaunch.py over nodecensus.py `Reader.relaunch`, pin a760f49072).
//!
//! THE HUB'S LEG ([`hub`]): a seat whose record names another node is relaunched there, by that node's own relaunch owner,
//! never on this box (lead 11-15 CA4: relaunching on the wrong node is a real side effect). The hub forwards the ask over
//! the node's SSH alias, through the one node door a node's tmux pane host already takes (crate::host::alias_argv and
//! alias_command: the alias and its normal known_hosts, `BatchMode`, stderr never kept), binding the session and cwd the
//! hub's record holds, on its own `relaunch-<seat>` thread, and logs the node's typed answer: a receipt naming the seat's process before and after, or
//! its refusal. No hub recipe, proxy identity, process manager, key or grant crosses this seam: the node runs `fleet seat
//! relaunch --node-local` as its own login, and its relaunch owner admits it by its own `require_manage` and census. The
//! binding words are assertions, never grants. The hub has already admitted its own caller (the asker holding
//! seats.manage, or a kernel act such as the node return's) before anything is forwarded.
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

/// The binding words of the node wire (gen3 `WIRE`): assertions the node checks against its own record, never grants.
pub(super) const WIRE: [&str; 2] = ["--node-session", "--node-cwd"];

/// The relaunch's wait on its node: the node's whole relaunch (its drain, its `--now` exit, its start's proof) plus one
/// node request (gen3 `Reader.relaunch`'s timeout, nodecensus.py:80-81), each key's shipped default where it does not read.
const TIMEOUT_KEYS: [(&str, f64); 4] = [("seats.node_census_timeout_s", 2.0), ("seats.relaunch_drain_s", 600.0), ("seats.relaunch_now_exit_s", 60.0), ("seats.start_confirm_s", 20.0)];

/// gen3 `procs.SESSION_ID` (procs.py:366): a lowercase uuid.
pub(super) fn session_id(word: &str) -> bool {
    let parts: Vec<&str> = word.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// The (session, cwd) a seat's record binds its relaunch to (gen3 `_binding`): never a hub session or a guessed cwd.
fn binding(record: &Map<String, Value>) -> Result<(String, String), &'static str> {
    let session = record.get("session").and_then(Value::as_str).filter(|s| session_id(s)).ok_or("recorded session UNKNOWN; no hub session fallback")?;
    let cwd = record.get("worktree").and_then(Value::as_str).filter(|c| Path::new(c).is_absolute() && !c.contains('\0')).ok_or("recorded cwd UNKNOWN")?;
    Ok((session.to_owned(), cwd.to_owned()))
}

fn refused(text: &str) -> CliAnswer {
    CliAnswer::refuse(1, format!("fleet seat relaunch: {text}"))
}

/// gen3 `json_answer`: the document, indented 2 with its keys sorted, one stdout line a line.
pub(super) fn json_answer(doc: &Value) -> CliAnswer {
    CliAnswer::out(0, fleetd_infra::pyjson::dumps_value(doc, Some(2), true).split('\n').map(str::to_owned).collect())
}

/// The hub's leg (gen3 `hub`): forward `seat`'s relaunch to `node` on its own `relaunch-<seat>` thread and answer
/// "queued" at once, every caller alike (gen3 noderelaunch.py:77-88): the node's answer goes to the seat's relaunch log, so
/// a node slow to answer never holds a request or the seat waker's look (the node return starts each seat by this verb).
/// `held` is the seat's one relaunch ([`SeatsDuty::hold_relaunch`]), kept to the forward's end.
#[allow(clippy::too_many_arguments)]
pub(super) fn hub(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, node: &str, words: &[&str], flags: &BTreeMap<&str, &str>, bools: &BTreeSet<&str>, held: Option<Underway>) -> CliAnswer {
    if !super::seatset::node_alias(node) {
        // CA4 (lead 11-15, STAYS-CLOSED): an unread node still refuses, naming the reader, the re-read and that it FAILED.
        return refused(&format!("canonical node UNREAD (the reader FAILED, not a real hold) — the seat record's node (crate::census::remote_node) answered {} for seat {seat}; re-read with `fleet q seats` and `fleet seat show {seat}`, then relaunch. Nothing changed.", crate::pytext::py_repr(node)));
    }
    let (session, cwd) = match binding(record) { Ok(b) => b, Err(why) => return refused(why) };
    if flags.get("--cwd").is_some_and(|c| *c != cwd) {
        return refused("node cwd conflicts with its recorded cwd");
    }
    let now = bools.contains("--now");
    let drain = !now && !bools.contains("--no-drain");
    if bools.contains("--dry-run") {
        let doc = json!({"seat": seat, "node": node, "session": session, "cwd": cwd, "drain": drain, "now": now, "nothing_changed": true});
        if bools.contains("--json") { return json_answer(&doc); }
        return CliAnswer::out(0, vec![
            format!("fleet seat relaunch {seat} - plan (nothing changed):"),
            format!("  node: {node}; session: {session}; cwd: {cwd}; drain: {}", if drain { "True" } else { "False" }),
            "  node-local launch admission and before/after census required; no hub recipe read".to_owned(),
        ]);
    }
    // The drain is the node's: its relaunch owner reads the turn end its own hooks wrote. The hub forwards --now and
    // --no-drain to that drain, the reason and first turn as asked, and `--expect-pid` to be held there: the process it
    // names is the node's, whose census alone can prove it.
    let mut extra: Vec<String> = ["--now", "--no-drain", "--no-first-turn"].iter().filter(|f| bools.contains(**f)).map(|f| (*f).to_owned()).collect();
    let why = flags.get("--why").copied().or_else(|| words.get(1).copied());
    for (flag, value) in [("--why", why), ("--first-turn", flags.get("--first-turn").copied()), ("--expect-pid", flags.get("--expect-pid").copied())] {
        if let Some(value) = value { extra.extend([flag.to_owned(), value.to_owned()]); }
    }
    let log = duty.state_root.join("seats").join(format!("{seat}.relaunch.log"));
    let queued = CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat} queued on node {node} for session {session}; outcome: {}", log.display())]);
    let ask = Forward { seat: seat.to_owned(), node: node.to_owned(), session, cwd, extra, record: record.clone() };
    let (caller, sibling) = (call.caller.cloned(), duty.sibling());
    match std::thread::Builder::new().name(format!("relaunch-{seat}")).spawn(move || ask.run(&sibling, caller.as_ref(), held)) {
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
struct Forward { seat: String, node: String, session: String, cwd: String, extra: Vec<String>, record: Map<String, Value> }

/// Why a forward did not come back with a receipt: the node's own typed refusal, or the failure's class (gen3 names the
/// exception's type alone: the receipt names no secret, and a lost answer can mean the node acted).
enum NodeErr { Refused(String), Failed(&'static str) }

impl Forward {
    /// The forward on its own thread (gen3 noderelaunch.py:77-88): the asker's authority and the planned binding are asked
    /// again before any transport (a change is gen3's ValueError, "authority or node/session binding changed while
    /// queued"), then the node is asked once; the seat is free again before its outcome is logged.
    fn run(self, duty: &SeatsDuty, caller: Option<&Value>, held: Option<Underway>) {
        let Forward { seat, .. } = &self;
        let denied = as_caller(caller, |call| require_manage(duty, call, "fleet seat relaunch", Some(seat)).is_err());
        let outcome = if denied || !matches!(duty.register().get_map(seat), Ok(Some(ref now)) if *now == self.record) {
            Err(NodeErr::Failed("ValueError"))
        } else {
            self.relaunch(duty)
        };
        drop(held);
        let said = match outcome {
            Ok(doc) => fleetd_infra::pyjson::dumps_value(&doc, None, true),
            // The node's own typed answer that it did not act (`receive` -> `typed_refusal`), bounded here.
            Err(NodeErr::Refused(text)) => format!("remote relaunch REFUSED at node: {text}; no hub fallback"),
            // No replay or local fallback: a lost answer can mean the node acted, so the outcome stays UNKNOWN.
            Err(NodeErr::Failed(class)) => format!("remote relaunch UNKNOWN/refused ({class}); no hub fallback"),
        };
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
    }

    /// gen3 `Reader.relaunch`: the node's native relaunch over its alias -> its receipt, checked to bind this ask.
    fn relaunch(&self, duty: &SeatsDuty) -> Result<Value, NodeErr> {
        use crate::host::Settings;
        let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        let ssh = hs.text("seats.node_census_ssh").unwrap_or_else(|_| "ssh".to_owned());
        let cli = hs.text("seats.node_census_cli").unwrap_or_else(|_| "fleet".to_owned());
        let mut words: Vec<String> = [cli.as_str(), "seat", "relaunch", &self.seat, "--node-local", "--node", &self.node, "--node-session", &self.session, "--node-cwd", &self.cwd]
            .iter().map(|w| (*w).to_owned()).collect();
        words.extend(self.extra.iter().cloned());
        let timeout: f64 = TIMEOUT_KEYS.iter().map(|(key, default)| hs.number(key).unwrap_or(*default)).sum();
        let limit = hs.count("seats.node_census_bytes_max").map(|n| n.max(0) as usize).unwrap_or(4_194_304);
        let argv = alias_argv(&ssh, &self.node, &words, false).map_err(|e| NodeErr::Failed(match e { AliasRefused::Unavailable(_) => "FileNotFoundError", AliasRefused::Invalid(_) => "ValueError" }))?;
        let (code, out) = alias_command(&argv, timeout, limit).map_err(|e| NodeErr::Failed(match e { AliasRun::TimedOut => "ConnectionError", AliasRun::Os(_) => "OSError", AliasRun::Oversize => "ValueError" }))?;
        if code != Some(0) {
            let chars = hs.count("seats.node_refusal_chars_max").map(|n| n.max(0) as usize).unwrap_or(300);
            return Err(node_refusal(&out, chars).map_or(NodeErr::Failed("ConnectionError"), NodeErr::Refused));
        }
        let doc = fleetd_infra::json::decode_strict(&out).map_err(|_| NodeErr::Failed("ValueError"))?;
        self.bound(&doc).then_some(doc).ok_or(NodeErr::Failed("ValueError"))
    }

    /// The receipt binds exactly this ask (gen3 nodecensus.py:93-104): its seven keys, this node, seat, session and cwd,
    /// rc 0, a process after (and before, unless the node's complete census proved none ran), and a new birth.
    fn bound(&self, doc: &Value) -> bool {
        let Some(map) = doc.as_object() else { return false };
        let keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
        if keys != BTreeSet::from(["node", "seat", "session", "cwd", "before", "after", "rc"]) { return false; }
        let text = |k: &str| map.get(k).and_then(Value::as_str);
        if (text("node"), text("seat"), text("session"), text("cwd")) != (Some(self.node.as_str()), Some(self.seat.as_str()), Some(self.session.as_str()), Some(self.cwd.as_str()))
            || !(map["rc"].is_i64() && map["rc"].as_i64() == Some(0)) {
            return false;
        }
        let process = |v: &Value| v.as_array().is_some_and(|pair| pair.len() == 2
            && pair[0].as_i64().is_some_and(|pid| pid > 0) && pair[0].is_i64()
            && (pair[1].as_str().is_some_and(|s| !s.is_empty()) || (pair[1].is_i64() && pair[1].as_i64() != Some(0))));
        (map["before"].is_null() || process(&map["before"])) && process(&map["after"]) && map["before"] != map["after"]
    }
}

/// The node's typed refusal from a nonzero relaunch's stdout (gen3 nodecensus.py `_refusal`): exactly {"refused": str,
/// "rc": int}, its text flattened to one printable line and cut at `seats.node_refusal_chars_max` characters.
fn node_refusal(body: &[u8], chars: usize) -> Option<String> {
    let doc = fleetd_infra::json::decode_strict(body).ok()?;
    let map = doc.as_object()?;
    if map.len() != 2 || !map.get("rc").is_some_and(Value::is_i64) { return None; }
    let text = map.get("refused")?.as_str()?;
    let printable: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    Some(crate::pytext::clip(&crate::pytext::one_line(&printable), chars))
}

/// A refusal on the node wire, also said on stdout as one {"refused": text, "rc": rc} object (gen3 `typed_refusal`): the
/// SSH hop keeps no stderr, so the node's own refusal text is its typed answer; its rc stays nonzero and its stderr text
/// stays as it was.
pub(super) fn typed_refusal(answer: CliAnswer) -> CliAnswer {
    if answer.rc == 0 { return answer; }
    let said = if answer.notes.is_empty() { answer.lines.clone() } else { answer.notes.clone() };
    let line = fleetd_infra::pyjson::dumps_value(&json!({"refused": said.join("\n"), "rc": answer.rc}), None, true);
    CliAnswer { lines: vec![line], notes: said, rc: answer.rc }
}

/// The node's leg (gen3 `receive`): the wire, typed.
pub(super) fn receive(duty: &SeatsDuty, call: &Call<'_>, seat: &str, words: &[&str], flags: &BTreeMap<&str, &str>, bools: &BTreeSet<&str>) -> CliAnswer {
    typed_refusal(received(duty, call, seat, words, flags, bools))
}

/// What a seat runs on this node: a main's (pid, birth), [`None`] when a complete census proved no process of the seat
/// runs (gen3 `ABSENT`, said on the wire as `"before": null`), or why it cannot say (gen3 `_local`). A dead seat has
/// nothing to bind (11-27 01:05Z): zero rows on a census that read whole is a proof; a census that did not read, a child
/// left without its main, or a live main whose session, home or birth does not read is never taken for one.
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
    let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
    let named: Vec<&crate::census::Row> = census.rows.iter().filter(|r| pids.contains(&r.pid) || (r.headless && r.seat.as_deref() == Some(seat))).collect();
    if named.is_empty() && pids.is_empty() { return Ok(None); }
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

/// Whether `seat`'s turn has ended (gen3 `_drained`, verbs.py:4765-4795, and the IDLE/ERRORED read after it, 4281): a
/// turn that does not read is no turn end, at once; a turn in flight is waited on, re-read each seats.node_drain_poll_s
/// (gen3 slept on the hook record's inotify), up to seats.relaunch_drain_s; it ends between turns or errored.
fn drained(duty: &SeatsDuty, seat: &str) -> bool {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let cap = fleetd_infra::time::safe_duration_secs(hs.number("seats.relaunch_drain_s").unwrap_or(600.0).clamp(0.0, 86_400.0));
    let poll = fleetd_infra::time::safe_duration_secs(hs.number("seats.node_drain_poll_s").unwrap_or(0.5).clamp(0.05, 10.0));
    let until = std::time::Instant::now() + cap;
    loop {
        let turn = duty.verdict(seat).ok().and_then(|(_, facts)| facts.turn.as_word().map(str::to_owned));
        match turn.as_deref() {
            None => return false,
            Some(crate::state::TURN_MID) => {}
            Some(word) => return matches!(word, crate::state::TURN_BETWEEN | crate::state::TURN_ERRORED),
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() { return false; }
        std::thread::sleep(poll.min(left));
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
    args.extend(["--now", "--no-drain", "--no-first-turn"].iter().filter(|f| bools.contains(**f)).map(|f| (*f).to_owned()));
    let why = flags.get("--why").copied().or_else(|| words.get(1).copied());
    for (flag, value) in [("--why", why), ("--cwd", flags.get("--cwd").copied()), ("--first-turn", flags.get("--first-turn").copied()), ("--expect-pid", flags.get("--expect-pid").copied())] {
        if let Some(value) = value { args.extend([flag.to_owned(), value.to_owned()]); }
    }
    // The seat's one relaunch, held from the census before to the census after (gen3's lifecycle lock).
    let Ok(_held) = duty.hold_relaunch(seat, call.caller_text("name").unwrap_or("caller")) else { return refused("destination lifecycle lock refused") };
    let before = match local(duty, seat, &bound) { Ok(b) => b, Err(why) => return refused(&why) };
    // The process an ask names, held before a turn end is waited on and again by the relaunch itself.
    if let Some(pid) = flags.get("--expect-pid").and_then(|word| word.trim().parse::<i32>().ok()).filter(|pid| before.map(|b| b.0) != Some(*pid)) {
        return refused(&format!("{seat} runs as {} now, not the process {pid} that was asked about; nothing was typed, queued, stopped or started", before.map_or("nothing".to_owned(), |b| format!("pid {}", b.0))));
    }
    if before.is_none() {
        // No process: no turn to drain and no pane to interrupt, so it starts fresh on its recorded session.
        args.retain(|w| w != "--now");
        if !args.iter().any(|w| w == "--no-drain") { args.insert(1, "--no-drain".to_owned()); }
    } else if !bools.contains("--now") && !bools.contains("--no-drain") {
        // A LIVE SEAT'S DRAIN IS DONE HERE, never queued behind its turn (gen3 verbs.py:4279-4283 under `_node_local`): the
        // wire observes its census before and after in this call, so it waits for the turn end within
        // seats.relaunch_drain_s ([`drained`]) and then replaces the process now, stopping the old one first (gen3
        // `_launch(stop_first=True)`), or refuses with nothing typed, queued or started.
        if !drained(duty, seat) { return refused("destination turn boundary UNKNOWN; nothing started"); }
        args.insert(1, "--no-drain".to_owned());
    }
    let answer = super::relaunch::relaunch_with(duty, call, &args, RelaunchAnswer::AtEnd, super::relaunch::Asked::Held);
    if answer.rc != 0 { return answer; }
    let after = match local(duty, seat, &bound) { Ok(a) => a, Err(why) => return refused(&format!("node start UNKNOWN: {why}")) };
    let Some(after) = after.filter(|a| Some(*a) != before) else {
        let queued = crate::relaunchqueue::read(&duty.state_root.join("seats"), seat).map(|_| format!(" (its relaunch is queued to its turn end: {})", answer.lines.join(" "))).unwrap_or_default();
        return refused(&format!("node start UNKNOWN: {}{queued}", if after.is_none() { "no process came up" } else { "no new process birth observed" }));
    };
    json_answer(&json!({"seat": seat, "node": node, "session": session, "cwd": cwd, "before": before.map(|(p, b)| json!([p, b])), "after": [after.0, after.1], "rc": 0}))
}
