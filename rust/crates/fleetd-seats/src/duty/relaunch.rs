use super::*;

pub(super) const RELAUNCH_USAGE: &str = "usage: fleet seat relaunch <seat> [--now [WHY]] [--no-drain] [--force] [--session ID] [--cwd DIR] [--first-turn TEXT | --no-first-turn] [--keep-rest] [--expect-pid PID] [--dry-run] [--json]";

/// A relaunch's start: its record's own launch, resuming `session`, with the first turn `turn` asks (`--first-turn` text or
/// `--no-first-turn`; neither is the restart line, gen3 verbs.py `_relaunch` 4169-4186).
#[allow(clippy::too_many_arguments)] // the seat, its record, its cwd, the session asked, the node, the turn words, and dry
pub(super) fn build_relaunch_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, session: Option<&str>, node: Option<&str>, turn: &BTreeMap<&str, &str>, dry: bool) -> Result<crate::recipe::Start, String> {
    // ONE START FOR EVERY HARNESS (12-09): a vendor-CLI relaunch built its own line beside `build_start` and handed it an
    // EMPTY env, so fleet-rebuild-neon (agy) came back with no FLEET_CHAT_NAME, FLEETD_KEY_FILE, FLEETD_SOCK or FLEET_HOME:
    // no key to read or post as, a census that could not name its process, and a waiter it armed by hand. A relaunch is
    // the record's own start, resuming `session` where its family can, with the first turn `turn` asks (`--first-turn`
    // text or `--no-first-turn`; neither is the restart line, gen3 verbs.py `_relaunch` 4169-4186).
    let is_claude = claude_harness(record);
    let mut placed = record.clone();
    if !is_claude && !placed.get("repo").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        placed.insert("repo".into(), json!(cwd.to_string_lossy()));
    }
    // A vendor CLI resumes only through its family's own flag; one that names none starts fresh, which a relaunch refuses.
    let resumes = if is_claude { session } else {
        let filled = catalog_record(duty, seat, &placed, None)?;
        session.filter(|_| crate::recipe::resume_port(&filled).and_then(|p| p.resume_argv).is_some())
    };
    let mut f = turn.clone();
    if let Some(s) = resumes { f.insert("--resume", s); }
    let (mut start, _) = build_start(duty, seat, &placed, cwd, StartReq { flags: &f, tail: &[], mode: StartMode::Relaunch, inherited: None, exec: false, dry })?;
    // A fresh relaunch keeps the id build_start minted for it; a resume keeps the one it was given.
    let kept = start.session.clone().or_else(|| resumes.map(str::to_owned));
    (start.session, start.node) = (kept, node.map(str::to_owned));
    Ok(start)
}

// ---------------------------------------------------------------------------------------------
// gen3 `seats/harnessver.py` (16-107) over `verbs.py` `_newest_harness` (4506-4526): the harness release a start runs.
// `seat.update_on_idle` on (its shipped default), a program the record pins to an installed release starts on the newest
// release of the same install; the key off, every start stays pinned to the release the record names, and says so.
// ---------------------------------------------------------------------------------------------

/// The release a start runs, resolved AT LAUNCH from the program the start will run (`(the record the start is built on, the
/// note gen3 keeps for the relaunch's intent doc)`).
///
/// THE CLASS (12-13 01:37Z, meta 37b): gen5's port read the release from the seat's LIVE process and moved `claude_exe` only
/// when one ran. A queued relaunch fires after its process is gone (crate::relaunchqueue), so it found no process, kept the
/// record's absolute `claude_exe` (28 records pin `~/.local/share/claude/versions/2.1.3xx`), and one worker seat came back
/// on 2.1.337 five times in an hour while 2.1.346 was installed, each new pid asked again by crate::harnessver. So the
/// release is read from the record's own program, never a live process: a Claude Code seat's `claude_exe`, a vendor
/// seat's `agent_cmd` first word, each through crate::harnessver::newest_release (Claude Code's `versions/<semver>`,
/// Devin's `_versions/<semver>/bin/devin`). A bare program (`claude`, the entry shim, which picks the newest release
/// itself) or a path naming no release is left as it is. Every start asks it (crate::duty::build_start), so a cold start,
/// a wake, a restore-launch and a relaunch all resume on the same answer.
pub(super) fn start_release(duty: &SeatsDuty, record: &Map<String, Value>) -> (Map<String, Value>, Option<String>) {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    if !hs.flag("seat.update_on_idle").unwrap_or(true) {
        return (record.clone(), Some("pinned: seat.update_on_idle is off".to_owned()));
    }
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some("claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY));
    let key = if claude { "claude_exe" } else { "agent_cmd" };
    let Some(line) = record.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else { return (record.clone(), None) };
    let line = line.trim_start();
    // The program is the line's first word; the rest of a vendor line is kept byte for byte.
    let (program, rest) = line.split_once(char::is_whitespace).map_or((line, ""), |(p, _)| (p, &line[p.len()..]));
    let Some(release) = crate::harnessver::newest_release(program) else { return (record.clone(), None) };
    if release.path == program {
        return (record.clone(), Some(format!("current: {}", release.running)));
    }
    let mut moved = record.clone();
    moved.insert(key.to_owned(), json!(format!("{}{rest}", release.path)));
    (moved, Some(format!("update: {} -> {}", release.running, release.newest)))
}

/// `fleet seat relaunch` at the request door: answered by its call's deadline ([`RelaunchAnswer::ByDeadline`]).
pub(super) fn seat_relaunch(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    relaunch_seat(duty, call, rest, RelaunchAnswer::ByDeadline(call.deadline))
}

pub(super) fn relaunch_seat(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], answer: RelaunchAnswer) -> CliAnswer {
    relaunch_with(duty, call, rest, answer, Asked::Now)
}

/// Which ask a relaunch runs for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Asked {
    /// A request's or a kernel act's own.
    Now,
    /// A node's receive of the relaunch wire, which already holds the seat's one relaunch ([`SeatsDuty::hold_relaunch`])
    /// across its before and after census (duty/noderelaunch.rs).
    Held,
    /// A kernel move worth making only between turns ([`SeatsDuty::relaunch_between_turns_as_kernel`]): its seat's process is
    /// ended only while its turn reads ended at the stop itself, else nothing is stopped or queued.
    BetweenTurns,
    /// One admitted before, whose own exit ended the seat's process: the queue's fire ([`SeatsDuty::queued_relaunches`])
    /// and the replay of a lost intent ([`SeatsDuty::lost_relaunches`]). Its `--expect-pid` was held before that exit.
    Ended,
}

/// `--expect-pid`'s process id, or the usage refusal of a word that is none (gen3 verbs.py `_relaunch`, rc 2).
fn expect_pid(flags: &BTreeMap<&str, &str>) -> Result<Option<i32>, CliAnswer> {
    flags.get("--expect-pid").map(|word| word.trim().parse::<i32>().ok().filter(|pid| *pid > 0)
        .ok_or_else(|| CliAnswer::refuse(2, format!("fleet seat relaunch: --expect-pid wants a process id, not {word:?}")))).transpose()
}

/// Why `--session asked` is no session `seat` can resume (gen3 verbs.py `_relaunch`'s `--session` checks), before anything
/// is queued or stopped: an id of its family's shape; for a seat whose family names no store of its own, one with a transcript
/// under its home (or the home it is being moved from, whose transcript the relaunch carries) and under the size at which
/// Claude Code refuses every turn. A family's own store is asked by [`crate::recipe::stored_session`].
fn session_refusal(seat: &str, record: &Map<String, Value>, asked: &str) -> Option<CliAnswer> {
    let uuid = super::noderelaunch::session_id(asked);
    let (ported, resumed) = (crate::foldresume::fold_port(record).is_some(), crate::recipe::resume_port(record).is_some());
    let (shaped, word) = if ported { (asked.trim() == asked && !asked.contains('/'), "the family's session id") }
        else if resumed { (uuid, "the family's conversation id (a uuid)") } else { (uuid, "a session id (a uuid)") };
    if !shaped { return Some(CliAnswer::refuse(2, format!("fleet seat relaunch: --session wants {word}, not {asked:?}"))); }
    if ported || resumed { return None; }
    let homes = ["config_home", "launched_home", "rehomed_from"];
    let Some(path) = homes.iter().filter_map(|k| record.get(*k).and_then(Value::as_str).filter(|h| !h.is_empty())).find_map(|home| crate::facts::newest_transcript(home, asked)) else {
        return Some(CliAnswer::refuse(1, format!("fleet seat relaunch: no transcript for session {asked} under {seat}'s config home; nothing was queued")));
    };
    // The window gen3's `sessionfold.resumable` judges a session by when no caller names one.
    match crate::fold::resumable(&path.to_string_lossy(), crate::foldresume::RESUME_TAIL, 1_000_000.0) {
        Ok((Some(size), limit, place)) if size >= limit => Some(CliAnswer::refuse(1, format!("fleet seat relaunch: refused - session {asked} reads {size} tokens on resume ({place}), at or over the {limit} where Claude Code refuses every turn; nothing was queued. `fleet seat fold {seat}` makes one it can resume"))),
        Ok(_) => None,
        Err(why) => Some(CliAnswer::refuse(1, format!("fleet seat relaunch: refused - whether session {asked} can be resumed is UNKNOWN: its transcript did not read ({why}); nothing was queued"))),
    }
}

/// [`relaunch_seat`] for the ask `asked`.
pub(super) fn relaunch_with(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], answer: RelaunchAnswer, asked: Asked) -> CliAnswer {
    if asks_help(rest) { return CliAnswer::refuse(2, RELAUNCH_USAGE.into()); }
    // The one grammar a lost intent is also judged by (crate::wake::relaunch::valid_relaunch_args).
    let (words, flags, bools) = match crate::wake::relaunch::parse_args(rest) {
        Ok(a) => a, Err(Some(o)) => return CliAnswer::refuse(2, format!("fleet seat relaunch: {o} is not a flag it takes")), Err(None) => return CliAnswer::refuse(2, RELAUNCH_USAGE.into()),
    };
    let now_mode = bools.contains("--now");
    if words.is_empty() || words.len() > if now_mode { 2 } else { 1 } { return CliAnswer::refuse(2, RELAUNCH_USAGE.into()); }
    let seat = words[0];
    let expect = match expect_pid(&flags) { Ok(pid) => pid, Err(refused) => return refused };
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat relaunch: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: the register did not read: {err}")),
    };
    if let Err(ans) = require_manage(duty, call, "fleet seat relaunch", Some(seat)) { return ans; }
    // THE NODE WIRE, before any hub session, proxy, recipe, path or harness lookup (gen3 verbs.py:4059-4061): this box is
    // the node a hub forwarded the seat's relaunch to, and its own relaunch owner answers it (gen3 noderelaunch.py `receive`).
    if bools.contains("--node-local") { return super::noderelaunch::receive(duty, call, seat, &words, &flags, &bools); }
    // ONE RELAUNCH OF A SEAT AT A TIME (gen3 `_now_reserve`): held from here to its work's end, which may outlive this
    // request ([`answer_by_deadline`]), so a second ask never reads a process the first one is replacing, nor types into
    // the pane the first one is ending. A plan reads only, and holds nothing.
    let held = if bools.contains("--dry-run") || asked == Asked::Held { None } else {
        match duty.hold_relaunch(seat, call.caller_text("name").unwrap_or("caller")) {
            Ok(held) => Some(held),
            Err(holder) => return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: the relaunch {holder} asked is still running; nothing was typed, queued, stopped or started. Its outcome goes to {}", duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display())),
        }
    };
    // --keep-rest: upkeep of a resting seat (gen3 verbs.py:4062-4068). It waits for the turn end, so it never interrupts.
    let keep = bools.contains("--keep-rest");
    if keep && now_mode {
        return CliAnswer::refuse(2, "fleet seat relaunch: --keep-rest relaunches at the seat's turn end and --now interrupts it; nothing was queued".into());
    }
    // A STANDING REST REFUSES THE RELAUNCH before anything is queued (gen3 `_known_wall` over `_standing_rest`, asked past
    // --dry-run only): a relaunch of a resting seat would bring it back awake. --keep-rest passes a derived rest alone.
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rested = crate::wake::read::rest_record(&duty.global_dir, seat);
    if !bools.contains("--dry-run") {
        if let Some(why) = crate::wake::policy::standing_rest(&rested, seat, now, keep) {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {why}; nothing was queued"));
        }
    }
    // A seat kept resting takes no first turn: a first turn is a wake that spends (gen3 verbs.py:4172-4184).
    let kept_resting = keep && crate::wake::policy::rests(&rested, now);
    if kept_resting && flags.contains_key("--first-turn") {
        return CliAnswer::refuse(2, format!("fleet seat relaunch: {seat} rests, and --keep-rest brings it back with no turn; --first-turn would wake it. `fleet seat rest {seat} --end` ends the rest; nothing was queued"));
    }
    let mut turn = BTreeMap::new();
    if let Some(text) = flags.get("--first-turn").copied() { turn.insert("--first-turn", text); }
    if kept_resting || bools.contains("--no-first-turn") { turn.insert("--no-first-turn", ""); }
    // A NODE SEAT IS RELAUNCHED ON ITS NODE, by that node's own relaunch owner (gen3 verbs.py:4071-4082 over
    // noderelaunch.py `hub`; lead 11-15 CA4: relaunching on the wrong node is a real side effect). The hub never starts it
    // here: it forwards the ask over the node's alias (duty/noderelaunch.rs) and reports the node's answer.
    if super::noderelaunch::WIRE.iter().any(|k| flags.contains_key(k)) {
        return CliAnswer::refuse(1, "fleet seat relaunch: incomplete node binding wire".into());
    }
    let node = crate::census::remote_node(&Value::Object(record.clone()));
    if let (true, Some(node)) = (keep, &node) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: --keep-rest relaunches a seat on this host; {seat} runs on {node}; nothing was queued"));
    }
    if let Some(asked) = flags.get("--node").copied() {
        let canonical = node.clone().or_else(|| record.get("node").and_then(Value::as_str).map(str::to_owned));
        if canonical.as_deref() != Some(asked) {
            return CliAnswer::refuse(1, "fleet seat relaunch: explicit node conflicts with canonical seat record".into());
        }
    }
    if let (Some(node), true) = (&node, flags.contains_key("--session")) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: --session moves a seat onto another session on this host only; {seat} runs on {node}"));
    }
    if let Some(node) = node {
        // The wire carries no such condition, and the node would stop the seat without it.
        if asked == Asked::BetweenTurns { return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} runs on {node}, and a move between its turns is asked on this host only; nothing was stopped or started")); }
        return super::noderelaunch::hub(duty, call, seat, &record, &node, &words, &flags, &bools, held);
    }
    let Some(cwd) = flags.get("--cwd").copied().filter(|s| !s.is_empty()).or_else(|| record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty())).or_else(|| record.get("repo").and_then(Value::as_str).filter(|s| !s.is_empty())).map(PathBuf::from)
    else { return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} has no cwd or worktree")); };
    if let Some(why) = super::start::folder_gone(&cwd) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {why}; nothing was queued, stopped or started"));
    }
    let req_session = flags.get("--session").copied().filter(|s| !s.is_empty());
    if let Some(refused) = req_session.and_then(|asked| session_refusal(seat, &record, asked)) { return refused; }
    // A launcher that keeps its own session file (a pi seat) comes back on the session that file names, whatever its record
    // remembers (gen3 `harnesses.own_session`); one that does not read is no session to resume.
    let own = match crate::recipe::own_session(&record) {
        (_, Some(why)) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} resumes the session its launcher keeps, and {why}; nothing was queued")),
        (own, None) => own,
    };
    let recorded = own.or_else(|| record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned));
    // A Claude Code seat whose record names none comes back on the one its live process holds, carried on its own words so a
    // queued relaunch still names it once that process has ended; with neither, a relaunch would start a fresh session and
    // call it one (gen3 `_live_session`, then its refusal).
    let mut named: Vec<String> = Vec::new();
    if req_session.is_none() && recorded.is_none() && claude_harness(&record) {
        let Some(live) = crate::health_read::own_row(&record, &duty.walk_census(), seat).and_then(|row| row.session.clone()) else {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} has no session on its record and no live process naming one, so a relaunch would start a fresh session; `fleet seat spawn {seat} --replace` starts one on purpose"));
        };
        named = rest.iter().cloned().chain(["--session".to_owned(), live]).collect();
    }
    let rest = if named.is_empty() { rest } else { &named[..] };
    let session = req_session.or(recorded.as_deref()).or(named.last().map(String::as_str));
    // The start reads the proxy's port from its config.yaml: one with no readable port is rendered before the start is built,
    // one that reads is re-rendered only past the refusals below (a refused relaunch never rewrites it); a plan writes nothing;
    // a proxy run outside fleet is never rendered.
    let renders = !bools.contains("--dry-run") && crate::proxy::renders_config(&record);
    let pre_rendered = renders && crate::proxytriple::start_port(&record).is_none();
    let ensure_config = || -> Option<CliAnswer> {
        let err = duty.proxy_ensure.as_ref()?(&record).err()?;
        Some(CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - proxy config: {err}; nothing was stopped or started")))
    };
    if pre_rendered { if let Some(refused) = ensure_config() { return refused; } }
    // gen3 verbs.py:4167 over `_newest_harness` (4506-4526): the start is built on the release `seat.update_on_idle`
    // lets this relaunch resume on, and the note gen3 keeps for the intent doc is carried for the plan to say.
    let (record, harness_note) = start_release(duty, &record);
    let start = match build_relaunch_start(duty, seat, &record, &cwd, session, flags.get("--node").copied(), &turn, bools.contains("--dry-run")) {
        Ok(s) => s, Err(e) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {e}")),
    };
    // A RELAUNCH IS THE SEAT BACK ON ITS OWN CONVERSATION (gen3 verbs.py `_relaunch`): a vendor family whose start carries no
    // resume argv would drop the one it holds for a fresh one, so it refuses before anything is queued or stopped.
    if let (true, Some(held)) = (record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI), session) {
        if published_session(&record, &start).as_deref() != Some(held) {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} holds session {held} and its start would not resume it (its family names no resume argv the start carries), so a relaunch would start a fresh one; nothing was queued"));
        }
    }
    if crate::recipe::resume_port(&record).is_some() && crate::recipe::stored_session(&record, &start) == Some(false) {
        let sid = start.session.as_deref().unwrap_or("");
        return CliAnswer::refuse(1, format!("fleet seat relaunch: refused - {seat}'s store holds no conversation {sid}, and its CLI opens a fresh one under ANOTHER id for an id it does not hold, so this relaunch could never prove it; nothing was queued and no pane was made. To move {seat} onto a fresh conversation: `fleet seat close {seat} --because TEXT` sets it down (and rests it), `fleet seat spawn {seat} --first-turn TEXT` starts it fresh, `fleet seat rest {seat} --end` ends the rest close left, then `fleet seat fold {seat} --from-session` carries the conversation it ran before into the fresh one"));
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    // A family with no exit text cannot be ended from its prompt (gen3 verbs.py:4162-4168, harnesses.py:1094-1099).
    let exit_text = crate::relaunchstop::exit_text(&record, &hs);
    let fold = req_session.is_some_and(|s| record.get("session").and_then(Value::as_str) != Some(s));
    let vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI);
    if bools.contains("--dry-run") {
        let drain = drain_plan(now_mode, bools.contains("--no-drain"), fold, vendor, exit_text.as_deref());
        if bools.contains("--json") {
            // gen3's plan document (verbs.py `_relaunch`), its env by name alone. The fab jobs it lists are fabd's to say.
            let mut env: BTreeSet<&str> = start.env.keys().map(String::as_str).chain(start.prepend.iter().map(|(name, _)| name.as_str())).collect();
            if start.path_prefix.is_some() { env.insert("PATH"); }
            return super::noderelaunch::json_answer(&json!({
                "seat": seat, "session": session, "moved_from": req_session.and(recorded.as_deref()),
                "how": drain, "cwd": start.cwd, "env": env, "seat_env": start.overlay, "first_turn": start.first_turn.is_some() || start.typed_turn.is_some(),
                "drain": !now_mode && !bools.contains("--no-drain"), "now": now_mode, "why": flags.get("--why").copied().or_else(|| words.get(1).copied()), "harness": harness_note,
                "fab_jobs": {"state": "UNKNOWN", "jobs": [], "why": "a plan reads no fab jobs; use fab status and fab gate reconcile"},
            }));
        }
        let line = match start.line(None) {
            Ok(line) => line,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {err}")),
        };
        let mut lines = vec![format!("fleet seat relaunch {seat} - plan (nothing changed): {line}"), format!("  drain: {drain}"), first_turn_plan(&start)];
        // gen3 keeps the note in the intent doc (verbs.py:4218); the plan says it too, where no other line does.
        if let Some(note) = harness_note { lines.push(format!("  harness: {note}")); }
        return CliAnswer::out(0, lines);
    }
    if renders && !pre_rendered { if let Some(refused) = ensure_config() { return refused; } }
    if let Some(why) = duty.proxy_refusal(seat, &record) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - {why}; nothing was stopped or started"));
    }
    // The MCP launch projection, before anything is typed, queued or stopped (gen3 asked `_mcp_refusal` there and
    // `_launch` projected): a queued relaunch projects again when it fires, through this same verb.
    let start = match project_mcp(duty, seat, &record, start, true) {
        Ok(start) => start,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - MCP preparation: {err}; nothing was typed, stopped or started")),
    };
    if now_mode && exit_text.is_none() {
        return CliAnswer::refuse(1, format!("fleet seat relaunch --now: {seat} runs {}, whose family names no exit text, so --now cannot end it from its prompt; nothing was typed, stopped or started. {}", record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, None)));
    }
    // A RELAUNCH NEVER STARTS A SECOND PROCESS FOR A SEAT (gen3 verbs.py:4000-4003, :4476-4480): `--now` and a same-session
    // `--no-drain` end the live one first (crate::relaunchstop); a fold onto another session (`--session`) keeps its
    // prove-first start beside the old one (gen3 `_launch` prove_first, :2585). A drain over a live process waits for its
    // turn end: a claude seat's exit is typed now and Claude Code holds it to the turn end, and the seat waker starts it again
    // once its process is gone (crate::relaunchqueue, the queue gen3 ran on a thread, `_relaunch_run` :4740-4747).
    let census = duty.walk_census();
    let (liveness, unknown) = duty.process_gone(seat, &record, &census);
    let mut drain = !now_mode && !bools.contains("--no-drain");
    let gone = liveness == crate::wake::relaunch::ProcessGone::Gone;
    // THE ASKER'S PROCESS OR NONE (gen3 verbs.py `_expect_held`), on every way past here: the queue, the stop, and a fold's
    // start beside the live one. An ask whose own exit ended that process starts the seat only while nothing else runs it.
    if let Some(pid) = expect {
        let held = if asked != Asked::Ended { crate::relaunchstop::expect_held(seat, &record, &census, &duty.proc_root, pid) }
            else if gone { Ok(()) } else { Err(format!("the process {pid} that was asked about has ended, and {seat} is not proven to run nothing since")) };
        if let Err(why) = held { return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}; nothing was typed, queued, stopped or started")); }
    }
    // Set where this relaunch may end the process only because its turn had ended: the stop asks that again.
    let mut turn_ended = asked == Asked::BetweenTurns && !gone;
    let mut stop = if now_mode { exit_text.as_deref().map(|t| crate::relaunchstop::Stop::Interrupt { exit_text: t }) } else if fold { None } else { Some(crate::relaunchstop::Stop::Close) };
    if liveness == crate::wake::relaunch::ProcessGone::Unknown {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {unknown}, so whether its old process still runs is UNKNOWN; a relaunch never starts a second process beside a live one, so nothing was typed, stopped or started"));
    }
    if stop.is_some() {
        match liveness {
            // A VENDOR CLI IS DRAINED AT ITS TURN END BY ITS FAMILY'S OWN EXIT (12-12 04:18Z, local-ai 57180bf7: a plain
            // relaunch of the pi seat fleet-rebuild-qwen refused, "only Claude Code is measured" to hold a typed exit). No
            // vendor CLI is measured to hold one, so nothing is typed into a turn in flight: between turns it is ended now
            // as `--now` ends it (its family's exit, `Family::exit_text`), or its pane closed when its family names none;
            // mid-turn the relaunch is queued for the seat waker to run at its turn end (queue_turn_end).
            crate::wake::relaunch::ProcessGone::Live if drain && vendor => match between_turns(duty, seat) {
                Ok(()) => {
                    stop = Some(exit_text.as_deref().map_or(crate::relaunchstop::Stop::Close, |t| crate::relaunchstop::Stop::Interrupt { exit_text: t }));
                    (drain, turn_ended) = (false, true);
                }
                Err(why) => return queue_turn_end(duty, call, seat, &record, &census, rest, exit_text.as_deref(), &why),
            },
            crate::wake::relaunch::ProcessGone::Live if drain => return queue_relaunch(duty, call, seat, &record, &census, rest, exit_text.as_deref(), bools.contains("--force")),
            _ => {}
        }
    }
    if gone { drain = false; }
    // THE RELAUNCH PREPARES THE SEAT'S HOME AS EVERY START DOES (gen3 verbs.py `_launch`, the one effect boundary spawn,
    // resume and every relaunch arm passed: prepare_home, render_guide, `_ensure_hooks` fail-closed, idlecompact.apply,
    // retire_compaction_words). gen5 ported the relaunch as its start and pane alone, so a relaunched seat kept whatever its
    // home last held: hook rows of an older release, no idle-compaction render, stale harness keys (12-14). Past every queue
    // and refusal that writes nothing, so a plan and a queued relaunch write nothing and a queued one writes when it fires;
    // before anything is typed or stopped, so a refusal here leaves the old process running (gen3's `--now` arm prepared
    // after its stop; a refused preparation then left the seat down).
    let prep = HomePrep { label: "fleet seat relaunch", seat, record: &record, cwd: &cwd, start: &start, mode: StartMode::Relaunch, no_install: false, model: None, lock_wait: crate::home::CLAUDE_LOCK_WAIT.min(call.left()) };
    if let Err(refused) = prepare_home(duty, prep) { return CliAnswer::refuse(1, refused); }
    let records_dir = duty.state_root.join("seats");
    let intent_path = crate::wake::relaunch::write_intent(&records_dir, seat, rest, call.caller_text("name").unwrap_or("caller"), now_mode, &crate::wake::relaunch::current_resident(&duty.proc_root)).ok();
    // The same stale-tree read every real start takes (gen3 f960b848cd5b: `_launch` covers the
    // relaunch; a tree a move cannot cost anything is fast-forwarded, any other writes its row).
    match read_settings_map(&duty.global_dir) {
        Ok(smap) => { let _ = crate::seattree::at_start(&smap, &duty.global_dir, seat, &cwd); }
        Err(why) => { let _ = crate::seattree::at_start_unread(&duty.global_dir, seat, &cwd, &why); }
    }
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch") {
        Ok(h) => h,
        Err(e) => { if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); } return CliAnswer::refuse(1, e); }
    };
    // THE NEW PANE IS PLACED BEFORE THE OLD ONE IS STOPPED (12-09 07:50Z: `fleet seat relaunch <seat> --now` ended
    // the old process, then Orca refused the create `selector_not_found` and left the seat's pane at a shell). The host's
    // placement walk (`PaneHost::place`, the slot a replace asks before it stops) names where the new pane goes, or
    // refuses here with nothing typed, stopped or started. It is the one placement `fleet seat start` asks too (`placed`).
    let host_start = match placed(host.as_ref(), seat, &record, &start, true) {
        Ok(s) => s,
        Err(err) => {
            if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: no place for the new pane: {err}"));
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s pane host cannot place a new pane ({err}); nothing was typed, stopped or started"));
        }
    };
    let work = Finish {
        seat: seat.to_owned(), record, census, start, host_start, stop: stop.as_ref().map(StopHow::of), liveness, now_mode, turn_ended, gone, drain,
        req_session: req_session.map(str::to_owned), session: session.map(str::to_owned), intent_path,
    };
    let deadline = match answer {
        RelaunchAnswer::AtEnd => return relaunch_finish(duty, host.as_ref(), work),
        RelaunchAnswer::ByDeadline(deadline) => deadline,
    };
    drop(host);
    let pending = relaunch_pending(&work, &records_dir);
    let pane_host = work.record.get("pane_host").and_then(Value::as_str).map(str::to_owned);
    answer_by_deadline(duty, deadline, seat, "fleet seat relaunch", pending, move |duty| {
        let _held = held;
        match resolve_host(duty, pane_host.as_deref(), "relaunch") {
            Ok(host) => relaunch_finish(duty, host.as_ref(), work),
            Err(e) => {
                let records_dir = duty.state_root.join("seats");
                if let Some(p) = &work.intent_path { let _ = std::fs::remove_file(p); }
                crate::wake::relaunch::append_log(&records_dir, &work.seat, &format!("relaunch refused: {e}; nothing was typed, stopped or started"));
                CliAnswer::refuse(1, format!("{e}; nothing was typed, stopped or started"))
            }
        }
    })
}

/// One seat's relaunch underway ([`SeatsDuty::hold_relaunch`]); dropping it frees the seat.
pub(super) struct Underway { held: Arc<std::sync::Mutex<BTreeMap<String, String>>>, seat: String }

impl Drop for Underway {
    fn drop(&mut self) {
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.seat);
    }
}

/// The share of the time left before a call's deadline that a write verb waits on its own work; the rest is the answer's
/// way back to the caller, so it lands before the front answers `handler_deadline`.
const ANSWER_SHARE: f64 = 0.8;

/// A WRITE VERB ANSWERS BEFORE ITS HANDLER DEADLINE (12-12 18:50Z, meta 9443fef4: `fleet seat relaunch fleet-rebuild-qwen
/// --now` answered `handler_deadline`, "its outcome may be unknown", while the seat came back; gen3 cured the same on
/// 11-25 17:56Z by running the relaunch on a `relaunch-<seat>` thread, verbs.py `_queue_relaunch`). `work` runs on its own
/// thread over a sibling of `duty`; the request waits on it for [`ANSWER_SHARE`] of the time left before `deadline` and
/// answers its outcome, else answers `pending` (what was started, where its outcome goes) while the work runs on to its
/// end, its outcome then written to the seat's relaunch log. A thread that will not start runs the work here.
pub(super) fn answer_by_deadline<W>(duty: &SeatsDuty, deadline: std::time::Instant, seat: &str, verb: &str, pending: CliAnswer, work: W) -> CliAnswer
where
    W: FnOnce(&SeatsDuty) -> CliAnswer + Send + 'static,
{
    use std::sync::{Condvar, Mutex, PoisonError};
    enum Ended { Running, Answered(CliAnswer), Abandoned }
    let said = |a: &CliAnswer| a.lines.iter().chain(&a.notes).map(String::as_str).collect::<Vec<_>>().join(" ");
    let records_dir = duty.state_root.join("seats");
    let ended = Arc::new((Mutex::new(Ended::Running), Condvar::new()));
    let work = Arc::new(Mutex::new(Some(work)));
    let (theirs, told, sibling, seat_o, verb_o, dir) = (Arc::clone(&work), Arc::clone(&ended), duty.sibling(), seat.to_owned(), verb.to_owned(), records_dir.clone());
    let spawned = std::thread::Builder::new().name(format!("relaunch-{seat}")).spawn(move || {
        let Some(work) = theirs.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        let answer = work(&sibling);
        let (state, wake) = &*told;
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, Ended::Abandoned) {
            crate::wake::relaunch::append_log(&dir, &seat_o, &format!("{verb_o}: ended after its request was answered: rc {}: {}", answer.rc, said(&answer)));
        } else {
            *state = Ended::Answered(answer);
            wake.notify_all();
        }
    });
    if spawned.is_err() {
        if let Some(work) = work.lock().unwrap_or_else(PoisonError::into_inner).take() { return work(duty); }
    }
    let wait = deadline.saturating_duration_since(std::time::Instant::now()).mul_f64(ANSWER_SHARE);
    let (state, wake) = &*ended;
    let (mut state, _) = wake.wait_timeout_while(state.lock().unwrap_or_else(PoisonError::into_inner), wait, |s| matches!(s, Ended::Running)).unwrap_or_else(PoisonError::into_inner);
    match std::mem::replace(&mut *state, Ended::Abandoned) {
        Ended::Answered(answer) => answer,
        _ => {
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("{verb}: still running when its answer was due, so its request was answered first ({}); its outcome follows here", said(&pending)));
            pending
        }
    }
}

/// When a relaunch answers: at its work's end (a kernel act that reads the outcome: autoswitch's rollback, the seat waker's
/// replay and queue, gen3 `relaunch(wait=True)`), or by its call's deadline (the request door, [`answer_by_deadline`]).
#[derive(Clone, Copy)]
pub(super) enum RelaunchAnswer { AtEnd, ByDeadline(std::time::Instant) }

/// The answer a relaunch gives when its stop and start outlive the time its request may wait: what was started, the
/// process it ends, and where its outcome goes (gen3 `_relaunch_now_admitted`'s "queued --now ... The outcome goes to").
fn relaunch_pending(w: &Finish, records_dir: &Path) -> CliAnswer {
    let seat = w.seat.as_str();
    let live = w.liveness == crate::wake::relaunch::ProcessGone::Live;
    let how = match &w.stop {
        Some(StopHow::Interrupt(x)) if live && w.turn_ended => format!("its turn had ended, so {x} (its family's exit) goes into its pane"),
        Some(StopHow::Interrupt(x)) if live => format!("--now: Escape, then {x}, go into its pane once its input box holds no person's draft (seats.relaunch_draft_wait_s)"),
        Some(StopHow::Close) if live => "its pane's process is ended".to_owned(),
        _ if w.gone => "its process is gone, so nothing is stopped".to_owned(),
        _ => "it starts beside its live process and proves itself first".to_owned(),
    };
    let mut pids: Vec<i32> = w.census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)).map(|r| r.pid).collect();
    pids.extend(w.census.by_seat.get(seat).into_iter().flatten().copied());
    pids.sort_unstable();
    pids.dedup();
    let old = if pids.is_empty() || !live { String::new() } else {
        format!("; its old process ({}) is waited on up to seats.relaunch_now_exit_s before the new one starts", pids.iter().map(|p| format!("pid {p}")).collect::<Vec<_>>().join(", "))
    };
    let log = records_dir.join(format!("{seat}.relaunch.log"));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: relaunch started ({how}{old}), and it was still running when this answer was due, so it runs on in fleetd. Its outcome goes to {}; `fleet seat status {seat}` shows the seat as it comes back", log.display())])
}


/// What a relaunch admitted past every refusal carries into its stop and start ([`relaunch_finish`]), owned so the request
/// door can run them on their own thread ([`answer_by_deadline`]).
struct Finish {
    seat: String,
    record: Map<String, Value>,
    census: crate::census::Census,
    start: crate::recipe::Start,
    host_start: crate::host::Start,
    stop: Option<StopHow>,
    liveness: crate::wake::relaunch::ProcessGone,
    now_mode: bool,
    turn_ended: bool,
    gone: bool,
    drain: bool,
    req_session: Option<String>,
    session: Option<String>,
    intent_path: Option<PathBuf>,
}

/// How [`relaunch_finish`] ends a live process: [`crate::relaunchstop::Stop`], owned.
enum StopHow { Interrupt(String), Close }

impl StopHow {
    fn of(stop: &crate::relaunchstop::Stop<'_>) -> StopHow {
        match stop { crate::relaunchstop::Stop::Interrupt { exit_text } => StopHow::Interrupt((*exit_text).to_owned()), crate::relaunchstop::Stop::Close | crate::relaunchstop::Stop::End => StopHow::Close }
    }
    fn as_stop(&self) -> crate::relaunchstop::Stop<'_> {
        match self { StopHow::Interrupt(exit_text) => crate::relaunchstop::Stop::Interrupt { exit_text }, StopHow::Close => crate::relaunchstop::Stop::Close }
    }
}

/// A relaunch's stop and start, past every refusal [`relaunch`] asks: the old process ended first, the carry topped up,
/// the new pane started, proven and published, its first turn armed. Every outcome is written to the seat's relaunch log,
/// so one that ends after its request was answered ([`answer_by_deadline`]) is still read there.
fn relaunch_finish(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, w: Finish) -> CliAnswer {
    let Finish { seat, record, census, start, mut host_start, stop, liveness, now_mode, turn_ended, gone, drain, req_session, session, intent_path } = w;
    let (seat, req_session, session) = (seat.as_str(), req_session.as_deref(), session.as_deref());
    let stop = stop.as_ref().map(StopHow::as_stop);
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let records_dir = duty.state_root.join("seats");
    let mut stopped: Option<Vec<String>> = None;
    if let (Some(how), crate::wake::relaunch::ProcessGone::Live) = (&stop, liveness) {
        let verb = if now_mode { "fleet seat relaunch --now" } else { "fleet seat relaunch" };
        // The home, the tree and the new pane's place were prepared since the turn was read: one may have started.
        let still = || if turn_ended { check_between_turns(duty.verdict_with_fresh_panes(seat)?.1) } else { Ok(()) };
        let ended = crate::relaunchstop::Bounds::read(&hs).map_err(|e| format!("{verb}: {seat}: {e}; nothing was typed, stopped or started")).and_then(|bounds| {
            let t0 = std::time::Instant::now();
            let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
            let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
            crate::relaunchstop::stop_first(host, seat, &record, &census, &duty.proc_root, how, &still, &bounds, verb, &mut clock)
        });
        match ended {
            Ok(typed) => stopped = Some(typed),
            Err(why) => {
                if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
                return CliAnswer::refuse(1, why);
            }
        }
    }
    // A rehomed seat resumes from its NEW home: top up the carried transcript from the home it left, now that the old
    // process has ended and its transcript is final (carry_session; record `rehomed_from`, written by `rehome`).
    // A carry that did not hold refuses the start: a resume there would open the conversation without the turns written on
    // the home it left (or a fresh one). The old process has ended, so the record keeps its new home for a later start.
    let mut carried = false;
    if let (Some(sid), Some(from), Some(home)) = (session, record.get("rehomed_from").and_then(Value::as_str), record.get("config_home").and_then(Value::as_str)) {
        match carry_session(&record, Some(from), Path::new(home), sid) {
            Ok(line) => { crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch{line}")); carried = true; }
            Err(why) => {
                if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused{why}"));
                return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s session did not reach its new home{why}; nothing was started"));
            }
        }
    }
    let release_commit = super::settings::launch_release_commit(&duty.global_dir, seat);
    into_its_pane(duty, seat, &record, &census, &mut host_start);
    let handle = match host.start(&host_start) {
        Ok(h) => h,
        Err(err) => { if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); } crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch failed: {err}")); return CliAnswer::refuse(1, format!("fleet seat relaunch: host start failed: {err}")); }
    };
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) && req_session.is_some() {
        let settings = start_settings_map(&duty.global_dir).unwrap_or_default();
        let number = |k: &str, d: f64| settings.get(k).and_then(Value::as_f64).unwrap_or(d);
        let t0 = std::time::Instant::now();
        let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        let proved = crate::wake::relaunch::prove_within(number("seats.start_confirm_s", 20.0), number("seats.start_confirm_poll_s", 0.5), &mut clock, || {
            let (fresh_census, panes) = (duty.walk_census(), duty.read_panes().unwrap_or_default());
            crate::wake::relaunch::prove_vendor_fold(seat, &record, &start, &handle, &fresh_census, &panes, &duty.proc_root)
        });
        if let Err(why) = proved {
            let _ = host.stop(&handle);
            if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}"));
        }
    }
    if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
    // The carry is consumed by the start it fed: a later relaunch resumes the new home's own transcript, never tops it up
    // from a home the seat left long ago.
    if carried {
        let register = duty.register();
        let cleared = register.get_map(seat).map_err(|e| e.to_string()).and_then(|r| r.ok_or_else(|| "no record".to_owned())).and_then(|mut r| {
            r.remove("rehomed_from");
            record::put_map(&register, seat, &mut r).map(|_| ()).map_err(|e| e.to_string())
        });
        if let Err(why) = cleared {
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunched, but rehomed_from was not cleared ({why})"));
        }
    }
    // A start made by any path ends the turn-end relaunch it would have been (crate::relaunchqueue).
    crate::relaunchqueue::remove(&records_dir, seat);
    // The record names the pane the start made, the session and the process it proved, by the one publication every start
    // makes (crate::wake::rebind::record_start_with_release), so `seat where`, the verdict, every typer and the next queued
    // relaunch read the new pane and its session, not the closed one.
    let (session, role) = (published_session(&record, &start), start_role(duty, seat, &record));
    let landed = host.landed(&handle);
    let launch = crate::wake::rebind::Launch { handle: &handle, pane_key: landed.pane_key.as_deref(), by: "relaunch", session: session.as_deref(), role: role.as_deref() };
    let proven = confirm_start(duty, seat, &record, &launch);
    if let Err(why) = crate::wake::rebind::record_start_with_release(&duty.register(), seat, &record, &launch, proven, release_commit.as_deref()) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunched onto {handle}, but its record did not take the start: {why}; `fleet seat rebind {seat} --apply` binds it"));
    }
    let ended = stopped.as_ref().map(|typed| format!(" (its old process ended first: {})", typed.join(", "))).unwrap_or_default();
    let typed = start.typed_turn.as_deref().map(|turn| format!("; {}", arm_typed_turn(duty, seat, &handle, turn))).unwrap_or_default();
    let typed = format!("{typed}{}", arm_prompt_answer(duty, seat, &handle).map(|w| format!("; {w}")).unwrap_or_default());
    let note = if turn_ended { format!("its turn had ended, so it was relaunched now onto {handle}{ended}") } else if now_mode { format!("relaunched now onto {handle}{}", if stopped.is_some() { ended.clone() } else { " (its process had already ended)".to_owned() }) }
        else if stopped.is_some() { format!("replaced now (--no-drain, handle={handle}){ended}") } else if gone { format!("its process is gone, so it is replaced now with no wait for a turn end (handle={handle})") } else if !drain { format!("replaced now (--no-drain, handle={handle})") } else { format!("relaunched handle={handle}") };
    let back = landed.said.map(|words| format!("; {words}")).unwrap_or_default();
    let note = format!("{note}{back}{typed}");
    crate::wake::relaunch::append_log(&records_dir, seat, &note);
    let mut lines = vec![format!("fleet seat relaunch: {seat}: {note}")];
    // Read after the home preparation above and before the pane starts: what is still untrusted now is what this start
    // meets, and the off-home move that asked this relaunch (the autoswitch) is told it as a start's caller is.
    lines.extend(duty.start_trust_warning(seat, &record, Path::new(&start.cwd)).map(|words| format!("  {words}")));
    if let Some(line) = pane_quota_line(duty, &record, seat, &handle) { lines.push(line); }
    CliAnswer::out(0, lines)
}

/// Whether `seat`'s turn reads between turns by the one verdict its state reads (`Facts::turn`): Ok, else why not (mid-turn,
/// or a turn that did not read, which is never taken for an ended one).
pub(super) fn between_turns(duty: &SeatsDuty, seat: &str) -> Result<(), String> {
    check_between_turns(duty.verdict(seat)?.1)
}

pub(super) fn check_between_turns(facts: crate::state::Facts) -> Result<(), String> {
    if facts.turn.as_word() == Some(crate::state::TURN_BETWEEN) { return Ok(()); }
    Err(facts.details.get("turn").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| format!("its turn reads {}", facts.turn.as_word().unwrap_or("UNKNOWN"))))
}

/// The plan's drain step: what a relaunch does to a live process before it starts the new one.
fn drain_plan(now_mode: bool, no_drain: bool, fold: bool, vendor: bool, exit: Option<&str>) -> String {
    match (now_mode, no_drain, fold, vendor, exit) {
        (true, _, _, _, Some(x)) => format!("none (--now): Escape, then {x} typed into its pane, and its process waited on (seats.relaunch_now_exit_s)"),
        (true, ..) => "none (--now): its family names no exit text, so --now refuses; --no-drain ends its pane's process".to_owned(),
        (_, true, ..) => "none (--no-drain): its pane's process is ended, and waited on".to_owned(),
        (_, _, true, ..) => "none: a fold onto another session starts beside the live process and proves itself first".to_owned(),
        (_, _, _, false, Some(x)) => format!("{x} typed into its pane now; Claude Code holds it to the turn end, and the seat waker starts it once its process is gone"),
        (_, _, _, false, None) => "refused: seats.relaunch_now_exit_text is empty, so no exit can be typed".to_owned(),
        (_, _, _, true, x) => format!("a live process waits for its turn to end (its turn reads between turns; past seats.relaunch_drain_s its status names the pid still running), then {}, and it starts once its process is gone",
            x.map_or_else(|| "its pane's process is ended (its family names no exit text)".to_owned(), |x| format!("Escape and {x} (its family's exit) are typed"))),
    }
}

/// The plan's first-turn line: on its argv, typed into its new pane, or none.
pub(super) fn first_turn_plan(start: &crate::recipe::Start) -> String {
    match (start.first_turn.as_deref(), start.typed_turn.as_deref()) {
        (Some(t), _) => format!("  first turn: {t}"),
        (None, Some(t)) => format!("  first turn (typed into its new pane once it reads between turns; its CLI takes no first-turn words): {t}"),
        (None, None) => "  first turn: none (an empty prompt: its waiter stays unarmed until a turn runs)".to_owned(),
    }
}

/// A VENDOR CLI'S DRAIN WAITS FOR ITS TURN END (the plain relaunch of a live vendor seat mid-turn; gen3 `_relaunch_run`
/// waited on the turn end too). Nothing is typed into the turn in flight: the queued record (crate::relaunchqueue, its
/// `turn_end` word) waits, and the seat waker's look ([`SeatsDuty::queued_relaunches`]) runs the relaunch again once the
/// seat reads between turns, which ends it by its family's exit and starts it; past `seats.relaunch_drain_s` it stays
/// queued and its status names the pid still running. `why`: why its turn does not read ended now.
#[allow(clippy::too_many_arguments)]
fn queue_turn_end(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], exit_text: Option<&str>, why: &str) -> CliAnswer {
    use crate::host::Settings;
    use crate::relaunchqueue as q;
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch") { Ok(h) => h, Err(e) => return CliAnswer::refuse(1, e) };
    let (handle, pids) = match crate::relaunchstop::custody_pane(host.as_ref(), seat, record, census, &duty.proc_root, "fleet seat relaunch") {
        Ok(found) => found,
        Err(why) => return CliAnswer::refuse(1, format!("{why}; nothing was queued")),
    };
    let records_dir = duty.state_root.join("seats");
    let by = call.caller_text("name").unwrap_or("caller");
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let at = crate::record::epoch_ts(now).unwrap_or_default();
    // Asking again keeps the drain clock the first ask started, so a re-ask never hides an overdue drain.
    let since = q::read(&records_dir, seat).filter(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true))
        .and_then(|d| d.get(q::QUEUED_AT).and_then(Value::as_f64)).unwrap_or(now);
    let exit = exit_text.unwrap_or("");
    let mut doc = q::record(seat, rest, by, &at, &handle, exit, &pids, false);
    doc.insert(q::TURN_END.into(), json!(true));
    doc.insert(q::QUEUED_AT.into(), json!(since));
    if let Err(e) = q::write(&records_dir, seat, &doc) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s turn has not ended ({why}), and its queued record did not write ({e}); nothing was typed or queued"));
    }
    let ends = if exit.is_empty() { "its pane's process is ended (its family names no exit text)".to_owned() } else { format!("Escape and {exit} (its family's exit) are typed into its pane") };
    let bound = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root }.number("seats.relaunch_drain_s").unwrap_or(600.0);
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by} to its turn end in pane {handle}: its turn has not ended ({why}); nothing was typed"));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - its turn has not ended ({why}), and {} is not measured to hold a typed exit to its turn end, so nothing was typed. Once it reads between turns the seat waker relaunches it (within bones.seat_wake.look_s): {ends}, and it starts again once its pid has ended; past seats.relaunch_drain_s ({}s) it stays queued and its status names the pid still running. `fleet seat status {seat}` shows it; {} instead",
        record.get("harness").and_then(Value::as_str).unwrap_or("its CLI"), bound as i64, crate::relaunchstop::cuts_the_turn(seat, exit_text))])
}

/// THE FIRST TURN ITS ARGV CANNOT CARRY IS TYPED INTO THE NEW PANE (12-12 04:18Z, local-ai 57180bf7: `fleet seat relaunch
/// --now` brought the pi seat fleet-rebuild-qwen back "Not listening", its waiter unarmed, until a hand typed its first turn
/// into its pane; gen3 0fae076e5e panewake.py `boot`: a bounded observer types a fresh vendor pane's first turn once it
/// reads ready). A bounded watch on the duty's pane queue (crate::panewake_watches::turn_watch) types `turn` as one line,
/// through the gated typer `fleet seat type` uses, once the seat's process runs and its turn reads between turns. It types
/// nothing once the seat's waiter is armed (the turn is covered) or its record names another pane, and gives up past
/// `beacons.rearm_verify_s` (gen3's bound), looking every `seats.pane_busy_s`. Its outcome goes to the seat's relaunch log.
/// -> what the verb says of it.
pub(super) fn arm_typed_turn(duty: &SeatsDuty, seat: &str, handle: &str, turn: &str) -> String {
    use crate::host::Settings;
    use crate::panewake_watches::{turn_watch, WatchOutcome};
    use std::sync::atomic::{AtomicBool, Ordering};
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let secs = |key: &str, default: f64| hs.number(key).ok().filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default).min(86_400.0 * 365.0);
    let (deadline_s, look_s) = (secs("beacons.rearm_verify_s", 1800.0), secs("seats.pane_busy_s", 10.0).max(0.05));
    let line = turn.split_whitespace().collect::<Vec<_>>().join(" ");
    let owner = Arc::new(duty.sibling());
    let ready = Arc::new(AtomicBool::new(false));
    let still_owed = {
        let (d, s, h, r) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned(), Arc::clone(&ready));
        move || {
            let bound = d.register().get_map(&s).ok().flatten().is_some_and(|rec| rec.get("handle").and_then(Value::as_str) == Some(h.as_str()));
            if !bound { return false; }
            match d.verdict(&s) {
                Ok((_, f)) => {
                    r.store(f.program.as_word() == Some(crate::state::RUNNING) && f.turn.as_word() == Some(crate::state::TURN_BETWEEN), Ordering::SeqCst);
                    f.listener.as_word() != Some(crate::state::LISTENER_ARMED)
                }
                Err(_) => { r.store(false, Ordering::SeqCst); true }
            }
        }
    };
    let first_turn_ready = { let r = Arc::clone(&ready); move || r.load(Ordering::SeqCst) };
    let send = {
        let (d, s) = (Arc::clone(&owner), seat.to_owned());
        move |text: &str, _row: &str| match seat_type_line(&d, &s, text) {
            TypeAs::Sent(_) => Ok(()),
            TypeAs::Held(w) | TypeAs::Refused(w) => Err(w),
            TypeAs::Usage => Err("its first turn is empty".to_owned()),
        }
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let started = turn_watch(duty.watches(), seat, &format!("{handle}:{}", now as i64), line,
        fleetd_infra::time::safe_duration_secs(deadline_s), fleetd_infra::time::safe_duration_secs(look_s), still_owed, first_turn_ready, send);
    let phrase = {
        let handle = handle.to_owned();
        move |out: &WatchOutcome| match out {
            WatchOutcome::Sent => format!("first turn typed into pane {handle}"),
            WatchOutcome::Covered(_) | WatchOutcome::Skipped(_) => format!("first turn not typed into pane {handle}: not owed (its waiter is armed, or its record names another pane)"),
            WatchOutcome::Pending(w) | WatchOutcome::Busy(w) | WatchOutcome::Unknown(w) | WatchOutcome::Refused(w) => format!("first turn NOT typed into pane {handle}: {w}"),
        }
    };
    let records_dir = duty.state_root.join("seats");
    match (started.immediate, started.worker) {
        (Some(out), _) => {
            let said = phrase(&out);
            crate::wake::relaunch::append_log(&records_dir, seat, &said);
            said
        }
        (None, Some(worker)) => {
            let seat_o = seat.to_owned();
            let logged = phrase.clone();
            let joined = std::thread::Builder::new().name(format!("typed-turn-log-{seat}")).spawn(move || {
                let said = worker.join().map_or_else(|_| "first turn: its watch panicked, so delivery is UNKNOWN".to_owned(), |out| logged(&out));
                crate::wake::relaunch::append_log(&records_dir, &seat_o, &said);
            });
            let tail = if joined.is_ok() { "its outcome goes to its relaunch log" } else { "its outcome is not logged (no thread)" };
            format!("first turn: typed into pane {handle} once it reads between turns (within beacons.rearm_verify_s, {}s); {tail}", deadline_s as i64)
        }
        (None, None) => format!("first turn NOT armed: its watch did not start; `fleet seat type {seat} --text TEXT` types it"),
    }
}

/// A START ANSWERS ITS CLI'S OWN QUESTION (crate::cliprompt; 12-12, fleet-rebuild-devin-swe21 sat 3h31m at Devin's
/// "Resume this session from which directory?" after a relaunch into its rehomed worktree). A bounded watch
/// (`seats.blocking_prompt_watch_s`, looking every `seats.pane_busy_s`) reads the new pane and sends the answer of the
/// first `seats.blocking_prompts` row whose question shows, once, while the record names that pane. Its outcome goes to
/// the seat's relaunch log. -> what the verb says of it, or None when no row carries an answer or the window is zero.
pub(super) fn arm_prompt_answer(duty: &SeatsDuty, seat: &str, handle: &str) -> Option<String> {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let rows = crate::cliprompt::table(&hs);
    let secs = |key: &str, default: f64| hs.number(key).ok().filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default).min(86_400.0);
    let (window_s, look_s) = (secs(crate::cliprompt::WATCH_KEY, 120.0), secs("seats.pane_busy_s", 10.0).max(0.05));
    let owner = Arc::new(duty.sibling());
    let host_of = |d: &SeatsDuty, s: &str| {
        let name = d.register().get_map(s).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
        resolve_host(d, name.as_deref(), "start")
    };
    let tail = {
        let (d, s, h) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned());
        move || host_of(&d, &s)?.tail(&h, 40).map_err(|e| e.to_string())
    };
    let send = {
        let (d, s, h) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned());
        move |keys: &str| host_of(&d, &s)?.answer(&h, keys).map_err(|e| e.to_string())
    };
    let bound = {
        let (d, s, h) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned());
        move || d.register().get_map(&s).ok().flatten().is_some_and(|rec| rec.get("handle").and_then(Value::as_str) == Some(h.as_str()))
    };
    let done = {
        let (records_dir, s, h) = (duty.state_root.join("seats"), seat.to_owned(), handle.to_owned());
        move |said: String| crate::wake::relaunch::append_log(&records_dir, &s, &format!("pane {h}: {said}"))
    };
    crate::cliprompt::answer_watch(seat, rows, fleetd_infra::time::safe_duration_secs(window_s), fleetd_infra::time::safe_duration_secs(look_s), tail, send, bound, done)
        .map(|_| format!("CLI prompts: pane {handle} is watched {}s for a seats.blocking_prompts question it answers; its outcome goes to its relaunch log", window_s as i64))
}

/// `fleet seat relaunch <seat>` (no `--now`, no `--no-drain`) over a live seat: its exit is typed into its pane now, Claude
/// Code holds it to the turn end, and the seat waker starts the seat again once its process is gone (crate::relaunchqueue).
/// Refused, with nothing typed, for a family whose CLI is not measured to hold a typed command to its turn end, and for
/// a seat whose background work the exit would end unless `--force`.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_relaunch(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], exit_text: Option<&str>, force: bool) -> CliAnswer {
    use crate::host::Settings;
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some("claude" | "claude-native" | "claude-proxy"));
    let Some(exit) = exit_text.filter(|_| claude) else {
        let pids: Vec<String> = census.by_seat.get(seat).into_iter().flatten().map(|p| format!("pid {p}")).collect();
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} runs ({}); a relaunch at its turn end types its exit into its pane for its CLI to hold until the turn ends, which only Claude Code is measured to do, and {seat} runs {}, so nothing was typed or started beside it. {} and starts it again",
            if pids.is_empty() { "its process is live by its family's proof".to_owned() } else { pids.join(", ") },
            record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, exit_text)));
    };
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch") { Ok(h) => h, Err(e) => return CliAnswer::refuse(1, e) };
    let (handle, pids) = match crate::relaunchstop::custody_pane(host.as_ref(), seat, record, census, &duty.proc_root, "fleet seat relaunch") {
        Ok(found) => found,
        Err(why) => return CliAnswer::refuse(1, format!("{why}; nothing was queued")),
    };
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    if !force {
        let tail = host.tail(&handle, hs.number("seats.pane_tail_lines").unwrap_or(40.0).max(1.0) as usize).ok();
        let own: Vec<i64> = pids.keys().map(|p| i64::from(*p)).collect();
        if let Err(why) = crate::relaunchqueue::live_work(record, tail.as_deref(), &setting_words_of(&hs, crate::relaunchqueue::AGENT_MARKS), duty.background_census(), Some((&duty.proc_root, &own))) {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}; its exit would end that work with its process, so nothing was typed and nothing was queued. Ask again once it has ended; `--force` queues it anyway, and `--now \"WHY\"` interrupts it now"));
        }
    }
    let register = duty.register();
    let holds = DutyHolds { duty, register: &register, waking: None };
    let gated = seat_gate(&hs, host.as_ref(), &holds, record);
    let origin = std::time::Instant::now();
    let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
    let mut now = || origin.elapsed().as_secs_f64();
    let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
    let mut ready = |at: f64| if at <= TYPE_BUDGET_S { Ok(()) } else { Err(format!("past its own {}s deadline, so nothing was typed", TYPE_BUDGET_S as i64)) };
    match gated.type_into_bounded(seat, &handle, exit, Some(TYPE_BUDGET_S * 0.9), &mut clock, Some(&mut ready)) {
        crate::host::Typed::Sent => {}
        crate::host::Typed::Held { why, .. } => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} is held ({why}); nothing was typed and nothing was queued")),
        crate::host::Typed::Refused(err) | crate::host::Typed::Present(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: nothing was typed into {seat}'s pane {handle}: {err}; nothing was queued")),
    }
    let records_dir = duty.state_root.join("seats");
    let by = call.caller_text("name").unwrap_or("caller");
    let at = UtcTimestamp::now().and_then(|t| crate::record::epoch_ts(t.as_unix_f64())).unwrap_or_default();
    let replaced = crate::relaunchqueue::read(&records_dir, seat).and_then(|d| d.get("at").and_then(Value::as_str).map(|a| format!(" (it replaces the relaunch queued at {a})"))).unwrap_or_default();
    let doc = crate::relaunchqueue::record(seat, rest, by, &at, &handle, exit, &pids, force);
    if let Err(why) = crate::relaunchqueue::write(&records_dir, seat, &doc) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queue not written ({why}) after {exit} was typed into pane {handle}"));
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {exit} was typed into {seat}'s pane {handle}, but its queued record did not write ({why}), so nothing starts it again when it exits; `fleet seat relaunch {seat}` once it has exited starts it"));
    }
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by}: {exit} typed into pane {handle}{}{replaced}", if force { " (--force: its background work is not waited on)" } else { "" }));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - {exit} was typed into its pane {handle}, and Claude Code runs it when the turn ends; once its process is gone the seat waker starts it again as `--now` would, within bones.seat_wake.look_s{replaced}. `fleet seat status {seat}` shows it until it fires; {} instead", crate::relaunchstop::cuts_the_turn(seat, exit_text))])
}

impl SeatsDuty {
    /// The relaunch of `seat` that does not wait for its turn to end, as its family takes it ([`crate::relaunchstop::at_once`]).
    pub fn relaunch_at_once(&self, seat: &str, record: Option<&Map<String, Value>>) -> String {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::relaunchstop::at_once(seat, record.and_then(|r| crate::relaunchstop::exit_text(r, &hs)).as_deref())
    }

    /// Hold `seat` for one relaunch asked by `by` -> the hold, released when it drops, or who holds it now.
    pub(super) fn hold_relaunch(&self, seat: &str, by: &str) -> Result<Underway, String> {
        let mut held = self.relaunching.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(holder) = held.get(seat) { return Err(holder.clone()); }
        let at = UtcTimestamp::now().and_then(|t| crate::record::epoch_ts(t.as_unix_f64())).unwrap_or_default();
        held.insert(seat.to_owned(), format!("{by} at {at}"));
        Ok(Underway { held: Arc::clone(&self.relaunching), seat: seat.to_owned() })
    }

    /// `fleet seat relaunch <seat> ARGS` as the kernel itself runs it (gen3's bones call `relaunch` in-process): the
    /// same door as the verb, with the daemon as its actor, so no caller capability is asked. (rc, what it said).
    pub fn relaunch_by_kernel(&self, seat: &str, args: &[String]) -> (Option<i32>, String) {
        let rest: Vec<String> = std::iter::once(seat.to_owned()).chain(args.iter().cloned()).collect();
        let (ans, _) = self.relaunch_as_kernel("fleetd", &rest);
        (Some(ans.rc), ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join("; "))
    }

    /// [`Self::lost_relaunches`] as the kernel's own act: the seat waker's tick, which has no request to answer, replays as
    /// `seat-wake` holding seats.manage (gen3 `seatwake.kernel_caller`, seatwake.py:1525).
    pub fn lost_relaunches_as_kernel(&self) -> Vec<String> {
        as_kernel(crate::waketick::SENDER, |call| self.lost_relaunches(call))
    }

    /// `fleet seat relaunch <args>` as the kernel act of `by` holding seats.manage (duty 10's agy account switch, gen3
    /// agyswitch `_relaunch` through `kernel_caller`) -> its answer and whether the seat's old process still runs after
    /// it: `Some(true)` means a refusal came before any stop, `None` that the census could not say.
    pub fn relaunch_as_kernel(&self, by: &str, args: &[String]) -> (CliAnswer, Option<bool>) {
        self.kernel_relaunch(by, args, Asked::Now)
    }

    /// [`Self::relaunch_as_kernel`] for a move worth making only between turns ([`Asked::BetweenTurns`]): a turn that starts
    /// before the stop is never cut. The refusal then says [`crate::relaunchstop::TURN_STARTED`].
    pub fn relaunch_between_turns_as_kernel(&self, by: &str, args: &[String]) -> (CliAnswer, Option<bool>) {
        self.kernel_relaunch(by, args, Asked::BetweenTurns)
    }

    fn kernel_relaunch(&self, by: &str, args: &[String], asked: Asked) -> (CliAnswer, Option<bool>) {
        let answer = as_kernel(by, |call| relaunch_with(self, call, args, RelaunchAnswer::AtEnd, asked));
        let seat = args.first().map(String::as_str).unwrap_or_default();
        let after = match self.register().get_map(seat) {
            Ok(Some(record)) => match self.process_gone(seat, &record, &self.walk_census()).0 {
                crate::wake::relaunch::ProcessGone::Live => Some(true),
                crate::wake::relaunch::ProcessGone::Gone => Some(false),
                crate::wake::relaunch::ProcessGone::Unknown => None,
            },
            _ => None,
        };
        (answer, after)
    }

    /// Replay lost relaunch intents left by stopped residents (`55c55019`/`565047bc`).
    pub fn lost_relaunches(&self, call: &Call<'_>) -> Vec<String> {
        let (records_dir, reg) = (self.state_root.join("seats"), self.register());
        crate::wake::relaunch::replay_lost(&records_dir, &reg, &self.proc_root, || self.walk_census(), |_s, args| {
            let ans = relaunch_with(self, call, args, RelaunchAnswer::AtEnd, Asked::Ended);
            if ans.rc == 0 { Ok(ans.lines.join("\n")) } else { Err(ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ")) }
        })
    }

    /// The queued turn-end relaunches' look (crate::relaunchqueue), as the seat waker's own act holding seats.manage.
    pub fn queued_relaunches_as_kernel(&self) -> Vec<String> {
        as_kernel(crate::waketick::SENDER, |call| self.queued_relaunches(call))
    }

    /// One look at every queued turn-end relaunch -> what it did, one line a seat that changed. At rest it is one listdir.
    pub fn queued_relaunches(&self, call: &Call<'_>) -> Vec<String> {
        let records_dir = self.state_root.join("seats");
        let seats = crate::relaunchqueue::queued_seats(&records_dir);
        if seats.is_empty() { return Vec::new(); }
        let census = self.walk_census();
        seats.iter().filter_map(|seat| self.queued_step(call, &records_dir, seat, &census)).collect()
    }

    /// crate::relaunchqueue's step for one seat (its module doc): confirm the exit dialog, start the seat once its queued
    /// process is gone, drop a queue another start overtook, or leave it standing and say why once.
    fn queued_step(&self, call: &Call<'_>, records_dir: &Path, seat: &str, census: &crate::census::Census) -> Option<String> {
        use crate::relaunchqueue as q;
        use crate::wake::relaunch::{append_log, valid_relaunch_args, ProcessGone};
        let say = |line: String| { append_log(records_dir, seat, &line); Some(format!("{seat}: {line}")) };
        let Some(doc) = q::read(records_dir, seat) else {
            q::remove(records_dir, seat);
            return say("an unreadable queued relaunch was removed".to_owned());
        };
        let record = match self.register().get_map(seat) {
            Ok(Some(rec)) => rec,
            Ok(None) => { q::remove(records_dir, seat); return say("its queued relaunch was dropped: the seat has no record".to_owned()); }
            Err(_) => return None,
        };
        let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
        if !valid_relaunch_args(seat, &args) {
            q::remove(records_dir, seat);
            return say("its queued relaunch names words that are not a relaunch of this seat, so it was removed".to_owned());
        }
        let queued = q::pids(&doc);
        if queued.is_empty() {
            q::remove(records_dir, seat);
            return say("its queued relaunch named no process, so it was removed".to_owned());
        }
        if queued.iter().any(|(pid, born)| !crate::relaunchstop::ended(&self.proc_root, *pid, *born)) {
            if doc.get(q::TURN_END).and_then(Value::as_bool) == Some(true) {
                return self.queued_turn_end(call, records_dir, seat, doc, &args);
            }
            return self.queued_dialog(records_dir, seat, &doc, &record);
        }
        // The fire reads its process table alone (process_gone), never the seat's state: a chat presence beat that keeps
        // `fleet seat state` from calling a seat dead never holds a queued relaunch whose process is gone (12-12 05:47Z,
        // an OpenCode proxy seat). An unproven absence holds it, and says so on the record instead of waiting silently.
        match crate::wake::relaunch::process_gone(seat, &record, census, &self.proc_root) {
            ProcessGone::Unknown => self.queued_held(records_dir, seat, doc, "its queued process ended, but whether any process of the seat still runs is UNKNOWN (the process census did not read complete, or /proc did not list its session's holders), so nothing was started yet"),
            ProcessGone::Live => {
                q::remove(records_dir, seat);
                say("its queued process ended and it already runs again by another start, so the queued relaunch was dropped and nothing was started".to_owned())
            }
            ProcessGone::Gone => {
                let ans = relaunch_with(self, call, &args, RelaunchAnswer::AtEnd, Asked::Ended);
                if ans.rc == 0 {
                    q::remove(records_dir, seat);
                    return Some(format!("{seat}: queued relaunch fired: {}", ans.lines.join(" ")));
                }
                let why = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
                self.queued_held(records_dir, seat, doc, &format!("its process ended and the start was refused: {why}"))
            }
        }
    }

    /// A vendor CLI's queued drain (crate::relaunchqueue `turn_end`, [`queue_turn_end`]) whose process still runs: between
    /// turns the relaunch runs again, and its own read ends the process by its family's exit and starts it once that pid has
    /// ended; mid-turn it keeps waiting, and past `seats.relaunch_drain_s` it says so naming the pid that still runs. It
    /// never gives up (owner 12-01): a record removed while its pid runs reads as a relaunch done (12-12 14:13Z, qwen).
    fn queued_turn_end(&self, call: &Call<'_>, records_dir: &Path, seat: &str, doc: Map<String, Value>, args: &[String]) -> Option<String> {
        use crate::host::Settings;
        use crate::relaunchqueue as q;
        let drain_s = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }.number("seats.relaunch_drain_s").unwrap_or(600.0);
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let since = doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or(now);
        if between_turns(self, seat).is_err() {
            if now - since <= drain_s {
                return self.queued_held(records_dir, seat, doc, "its turn has not ended");
            }
            let live = q::pids(&doc).into_iter().filter(|(p, born)| !crate::relaunchstop::ended(&self.proc_root, *p, *born)).map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
            let why = format!("its turn has not ended within seats.relaunch_drain_s ({}s) and its pid {live} still runs, so nothing was typed, stopped or started; it stays queued and fires at its next turn end ({})", drain_s as i64, crate::relaunchstop::cuts_the_turn(seat, doc.get("exit").and_then(Value::as_str).filter(|x| !x.is_empty())));
            return self.queued_held(records_dir, seat, doc, &why);
        }
        let ans = relaunch_seat(self, call, args, RelaunchAnswer::AtEnd);
        if ans.rc != 0 {
            let why = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
            return self.queued_held(records_dir, seat, doc, &format!("its turn ended and the relaunch was refused: {why}"));
        }
        // A turn that started again between this read and the relaunch's own queues it again: still waiting, said once.
        if q::read(records_dir, seat).is_some() { return None; }
        Some(format!("{seat}: queued relaunch fired at its turn end: {}", ans.lines.join(" ")))
    }

    /// The queued process still runs: when its pane shows the exit dialog (its turn ended into the queued exit), confirm it
    /// unless background work of its own is live or unproven, and the queue was not `--force`d.
    fn queued_dialog(&self, records_dir: &Path, seat: &str, doc: &Map<String, Value>, record: &Map<String, Value>) -> Option<String> {
        use crate::host::Settings;
        if doc.get("dialog_confirmed").and_then(Value::as_bool) == Some(true) { return None; }
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let dialog = hs.text("seats.relaunch_now_dialog").ok().filter(|t| !t.is_empty())?;
        let handle = doc.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty())?;
        let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch").ok()?;
        let tail = host.tail(handle, hs.number("seats.pane_tail_lines").unwrap_or(40.0).max(1.0) as usize).ok()?;
        if !tail.contains(&dialog) { return None; }
        if doc.get("forced").and_then(Value::as_bool) != Some(true) {
            let own: Vec<i64> = crate::relaunchqueue::pids(doc).into_iter().map(|(p, _)| i64::from(p)).collect();
            if let Err(why) = crate::relaunchqueue::live_work(record, Some(&tail), &setting_words_of(&hs, crate::relaunchqueue::AGENT_MARKS), self.background_census(), Some((&self.proc_root, &own))) {
                return self.queued_held(records_dir, seat, doc.clone(), &format!("its turn ended into the exit dialog, which stays up while {why}"));
            }
        }
        if let Err(e) = host.send(handle, crate::relaunchstop::ENTER, false) {
            return self.queued_held(records_dir, seat, doc.clone(), &format!("its exit dialog was not confirmed: the pane host refused Enter ({e})"));
        }
        let mut doc = doc.clone();
        doc.remove("held");
        doc.insert("dialog_confirmed".into(), Value::Bool(true));
        let _ = crate::relaunchqueue::write(records_dir, seat, &doc);
        let line = format!("its turn ended into the exit dialog \"{dialog}\", confirmed with Enter in pane {handle}");
        crate::wake::relaunch::append_log(records_dir, seat, &line);
        Some(format!("{seat}: {line}"))
    }

    /// Keep the queue standing with `why` on it; said (and logged) only when it changed, so a look each tick is quiet.
    fn queued_held(&self, records_dir: &Path, seat: &str, mut doc: Map<String, Value>, why: &str) -> Option<String> {
        if doc.get("held").and_then(Value::as_str) == Some(why) { return None; }
        doc.insert("held".into(), Value::from(why));
        let _ = crate::relaunchqueue::write(records_dir, seat, &doc);
        let line = format!("its queued relaunch waits: {why}");
        crate::wake::relaunch::append_log(records_dir, seat, &line);
        Some(format!("{seat}: {line}"))
    }
}
