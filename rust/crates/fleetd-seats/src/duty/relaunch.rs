use super::*;

pub(super) const RELAUNCH_USAGE: &str = "usage: fleet seat relaunch <seat> [--now [WHY]] [--no-drain] [--force] [--session ID | --fresh] [--cwd DIR] [--first-turn TEXT | --no-first-turn] [--keep-rest] [--expect-pid PID] [--dry-run] [--json]";

#[allow(clippy::too_many_arguments)] // the seat, its record, its cwd, the session asked, the node, the turn words, and dry
pub(super) fn build_relaunch_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, session: Option<&str>, node: Option<&str>, turn: &BTreeMap<&str, &str>, dry: bool) -> Result<crate::recipe::Start, String> {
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
    /// A relaunch whose own stop ended the seat's process and then applied its pending room move
    /// (crate::duty::seatset::PENDING_MOVE): asked again inside the hold it already has, to build its start on the moved
    /// record. It starts only a seat that runs nothing; it never stops or queues.
    Moved,
}

fn expect_pid(flags: &BTreeMap<&str, &str>) -> Result<Option<i32>, CliAnswer> {
    flags.get("--expect-pid").map(|word| word.trim().parse::<i32>().ok().filter(|pid| *pid > 0)
        .ok_or_else(|| CliAnswer::refuse(2, format!("fleet seat relaunch: --expect-pid wants a process id, not {word:?}")))).transpose()
}

/// Why a relaunch of a Devin seat starts a fresh conversation instead of resuming `session`, or None to resume it.
///
/// At 102,511 nodes (about 1 GB, in a 12 GB store shared with another seat) its CLI logged
/// time_to_first_prompt_ms=143859, and its TUI's main thread ran at a third of a core drawing only a frozen
/// "Thinking · 0s" while its agent worked unseen; the fresh spawn after it logged 766 ms and drew every tool call.
/// Past `seat.devin_resume_max_nodes` (0: off) the relaunch is the spawn's fresh start; the old conversation stays
/// in the store, and its record's `session_prev` names it for `fleet seat fold --from-session`. A store that does
/// not read, or another family, resumes as before.
fn outgrown(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: &str) -> Option<String> {
    if !crate::recipe::program_row(record).is_some_and(|f| f.name == "devin") { return None; }
    let bound = start_settings_map(&duty.global_dir).ok()?.get(DEVIN_RESUME_MAX_NODES).and_then(Value::as_i64).filter(|b| *b > 0)?;
    let nodes = crate::devinstore::session_nodes(record, session).ok()?;
    (nodes > bound).then(|| format!("session {session} holds {nodes} message nodes, past {DEVIN_RESUME_MAX_NODES} {bound}, and a resume loads them all before its first prompt, so {seat} starts a fresh conversation; `fleet seat fold {seat} --from-session` carries the old one"))
}

/// Why a `--fresh` relaunch starts `seat` with no resume. It is [`outgrown`]'s fresh start asked by name: the
/// seat's own record, room, model and worktree, its harness started with no resume and the first turn asked (or the
/// spawn's). The session it leaves is said here, in the relaunch log, and kept by the record as `session_prev` once
/// the new one is published (crate::record).
fn fresh_start(seat: &str, left: Option<&str>, by: &str, why: Option<&str>) -> String {
    let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
    let left = left.map_or_else(|| "; its record names no session to leave".to_owned(), |s| format!(" and leaves session {s}, which its record keeps as session_prev"));
    format!("--fresh asked by {by}{why}: {seat} starts with no resume{left}; `fleet seat fold {seat} --from-session` carries the old one")
}

/// The bound [`outgrown`] reads.
pub(super) const DEVIN_RESUME_MAX_NODES: &str = "seat.devin_resume_max_nodes";

/// How many bytes of a relaunched Claude Code seat's transcript tail [`stopped_timers`] reads for its session
/// timers (0: off). Claude Code writes a `session_cron_carry` at every compaction while it holds a job; the widest
/// gap between two in a lead's 1 GB transcript was 79 MiB, so the default reaches the newest one.
pub(super) const RELAUNCH_TIMERS_TAIL_BYTES: &str = "seats.relaunch_timers_tail_bytes";
const RELAUNCH_TIMERS_TAIL_DEFAULT: u64 = 128 << 20;
/// The line a relaunch's first turn names its stopped session timers under ([`stopped_timers`]); empty names none.
pub(super) const RELAUNCH_TIMERS_LINE: &str = "fleet_wake.relaunch_timers_line";
pub const RELAUNCH_TIMERS_LINE_DEFAULT: &str = "Your session timers did not survive this restart: the exit stopped them (Claude Code ends the CronCreate jobs of a session with its process), and a resume does not arm them again. Run CronList, then arm each one below that it does not list, by CronCreate with exactly this input:";

/// THE SESSION TIMERS A RELAUNCH STOPS, named in its first turn.
pub(super) fn stopped_timers(record: &Map<String, Value>, session: &str, settings: &Map<String, Value>) -> Option<String> {
    let bound = settings.get(RELAUNCH_TIMERS_TAIL_BYTES).and_then(Value::as_u64).unwrap_or(RELAUNCH_TIMERS_TAIL_DEFAULT);
    let head = settings.get(RELAUNCH_TIMERS_LINE).and_then(Value::as_str).unwrap_or(RELAUNCH_TIMERS_LINE_DEFAULT).trim();
    if bound == 0 || head.is_empty() || session.is_empty() { return None; }
    let path = ["config_home", "launched_home"].iter()
        .filter_map(|k| record.get(*k).and_then(Value::as_str).filter(|h| !h.is_empty()))
        .find_map(|home| crate::facts::newest_transcript(home, session))?;
    let hist = timer_records(&path, bound).ok()?; // fail-open-allow: a transcript that does not read names no timer, as before
    let now_ms = UtcTimestamp::now().map_or(0, |t| (t.as_unix_f64() * 1000.0) as i64);
    let timers = crate::fold::armed_timers(&hist, now_ms);
    if timers.is_empty() { return None; }
    let lines: Vec<String> = timers.iter().map(|t| format!("- {}", json!({"cron": t.cron, "prompt": t.prompt, "recurring": t.recurring}))).collect();
    Some(format!("{head}\n{}", lines.join("\n")))
}

/// The records of the last `bound` bytes of `path` that can arm, end or carry a session timer, in order (a cheap byte
/// test first, so a large tail parses only those lines); a cut first line and a torn last one are skipped.
fn timer_records(path: &Path, bound: u64) -> std::io::Result<Vec<(i64, Value)>> {
    use std::io::{BufRead, Read, Seek, SeekFrom};
    const MARKS: [&[u8]; 3] = [b"ron", b"chedul", b"ecurring"];
    // The transcript's final component, never a link it names, and never a FIFO swapped in (no hang).
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() { return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")); }
    let from = meta.len().saturating_sub(bound);
    file.seek(SeekFrom::Start(from))?;
    let mut reader = std::io::BufReader::new(file.take(bound));
    let (mut line, mut out, mut n) = (Vec::new(), Vec::new(), 0i64);
    if from > 0 { reader.read_until(b'\n', &mut line)?; }
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 { break; }
        n += 1;
        if !MARKS.iter().any(|m| line.windows(m.len()).any(|w| w == *m)) { continue; }
        if let Ok(v) = serde_json::from_slice::<Value>(&line) { out.push((n, v)); }
    }
    Ok(out)
}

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
    // --fresh: the seat's own start with no resume ([`fresh_start`]); --session names one to resume, so both is no ask.
    let fresh = bools.contains("--fresh");
    if fresh && flags.contains_key("--session") {
        return CliAnswer::refuse(2, "fleet seat relaunch: --fresh starts with no session to resume and --session names one; ask one of them; nothing was queued".into());
    }
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat relaunch: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: the register did not read: {err}")),
    };
    if let Err(ans) = require_manage(duty, call, "fleet seat relaunch", Some(seat)) { return ans; }
    if let Err(why) = paid_start_refusal(duty, &record, "fleet seat relaunch") { return CliAnswer::refuse(1, why); }
    if bools.contains("--node-local") { return super::noderelaunch::receive(duty, call, seat, &words, &flags, &bools); }
    let held = if bools.contains("--dry-run") || matches!(asked, Asked::Held | Asked::Moved) { None } else {
        match duty.hold_relaunch(seat, call.caller_text("name").unwrap_or("caller")) {
            Ok(held) => Some(held),
            Err(holder) => return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: the relaunch {holder} asked is still running; nothing was typed, queued, stopped or started. Its outcome goes to {}", duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display())),
        }
    };
    let keep = bools.contains("--keep-rest");
    if keep && now_mode {
        return CliAnswer::refuse(2, "fleet seat relaunch: --keep-rest relaunches at the seat's turn end and --now interrupts it; nothing was queued".into());
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rested = crate::wake::read::rest_record(&duty.global_dir, seat);
    if !bools.contains("--dry-run") {
        if let Some(why) = crate::wake::policy::standing_rest(&rested, seat, now, keep) {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {why}; nothing was queued"));
        }
    }
    let kept_resting = keep && crate::wake::policy::rests(&rested, now);
    if kept_resting && flags.contains_key("--first-turn") {
        return CliAnswer::refuse(2, format!("fleet seat relaunch: {seat} rests, and --keep-rest brings it back with no turn; --first-turn would wake it. `fleet seat rest {seat} --end` ends the rest; nothing was queued"));
    }
    let mut turn = BTreeMap::new();
    if let Some(text) = flags.get("--first-turn").copied() { turn.insert("--first-turn", text); }
    if kept_resting || bools.contains("--no-first-turn") { turn.insert("--no-first-turn", ""); }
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
    // A PENDING ROOM MOVE (`fleet seat set --cwd NEW --move` asked while the seat ran) is applied by a relaunch that finds
    // the seat's process already gone, before its cwd is read, so it starts in NEW; one whose process runs moves after its
    // own stop ([`relaunch_finish`]). A plan moves nothing, and an `--expect-pid` ask that requires that live pid to still
    // hold does not mutate the room before `expect_held` refuses.
    let (record, moved) = if bools.contains("--dry-run") || (expect.is_some() && !matches!(asked, Asked::Ended | Asked::Moved)) {
        (record, None)
    } else {
        super::seatset::pending_at_start(duty, seat, record)
    };
    if let Some(line) = &moved { crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, line); }
    let Some(cwd) = flags.get("--cwd").copied().filter(|s| !s.is_empty()).or_else(|| record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty())).or_else(|| record.get("repo").and_then(Value::as_str).filter(|s| !s.is_empty())).map(PathBuf::from)
    else { return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} has no cwd or worktree")); };
    if let Some(why) = super::start::folder_gone(seat, &cwd) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {why}; nothing was queued, stopped or started"));
    }
    // THE SEAT COMES BACK ON THE SESSION IT IS IN NOW, not the one its record last heard: a /clear or a fold's /resume moves
    // its process onto another session in place, and the record took that only at the next live-set pass
    // ([`crate::wake::rebind::moved_session`]). The relaunch writes it as that pass would (a plan only reads it), so a queued
    // relaunch that fires once the process has ended resumes it too. A session the caller names (`--session`, a fold onto
    // it) is that caller's word, and is measured against the record as it stands.
    let req_session = flags.get("--session").copied().filter(|s| !s.is_empty());
    let census = duty.walk_census();
    // `switched`, not `moved`: `moved` is the pending room move's line above, carried to [`relaunch_finish`].
    let switched = if req_session.is_none() { crate::wake::rebind::moved_session(&record, seat, &census, &duty.proc_root) } else { None };
    let record = match switched {
        None => record,
        Some(now) if bools.contains("--dry-run") => { let mut planned = record; planned.insert("session".into(), Value::from(now)); planned }
        Some(now) => match crate::wake::rebind::refresh_process(&duty.register(), seat, &census, &duty.proc_root).and_then(|_| duty.register().get_map(seat).map_err(|e| e.to_string())) {
            Ok(Some(rec)) => rec,
            Ok(None) => return CliAnswer::refuse(1, format!("fleet seat relaunch: unknown seat '{seat}'")),
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s process is in session {now}, and its record did not take it ({err}); nothing was queued, stopped or started")),
        },
    };
    if let Some(refused) = req_session.and_then(|asked| session_refusal(seat, &record, asked)) { return refused; }
    if fresh && !claude_harness(&record) && crate::recipe::program_row(&record).is_some_and(|f| f.own_session.is_some()) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: --fresh cannot start {seat} with no resume: its launcher always resumes the session file it keeps (rotate or fold its run dir's session file instead); nothing was queued"));
    }
    let own = match crate::recipe::own_session(&record) {
        (_, Some(why)) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} resumes the session its launcher keeps, and {why}; nothing was queued")),
        (own, None) => own,
    };
    let recorded = own.or_else(|| record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned));
    let mut named: Vec<String> = Vec::new();
    if req_session.is_none() && recorded.is_none() && !fresh && claude_harness(&record) {
        let Some(live) = crate::health_read::own_row(&record, &census, seat).and_then(|row| row.session.clone()) else {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} has no session on its record and no live process naming one, so a relaunch would start a fresh session; `fleet seat spawn {seat} --replace` starts one on purpose"));
        };
        named = rest.iter().cloned().chain(["--session".to_owned(), live]).collect();
    }
    let rest = if named.is_empty() { rest } else { &named[..] };
    let session = req_session.or(recorded.as_deref()).or(named.last().map(String::as_str));
    // A DEVIN CONVERSATION PAST seat.devin_resume_max_nodes STARTS FRESH ([`outgrown`]), and so does a --fresh ask
    // ([`fresh_start`]); a session the caller names is resumed.
    let outgrown = if fresh {
        Some(fresh_start(seat, session, call.caller_text("name").unwrap_or("caller"), flags.get("--why").copied().or_else(|| words.get(1).copied())))
    } else if req_session.is_none() { session.and_then(|s| outgrown(duty, seat, &record, s)) } else { None };
    let session = if outgrown.is_some() { None } else { session };
    let renders = !bools.contains("--dry-run") && crate::proxy::renders_config(&record);
    let pre_rendered = renders && crate::proxytriple::start_port(&record).is_none();
    let ensure_config = || -> Option<CliAnswer> {
        let err = duty.proxy_ensure.as_ref()?(&record).err()?;
        Some(CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - proxy config: {err}; nothing was stopped or started")))
    };
    if pre_rendered { if let Some(refused) = ensure_config() { return refused; } }
    let (record, harness_note) = start_release(duty, &record);
    let start = match build_relaunch_start(duty, seat, &record, &cwd, session, flags.get("--node").copied(), &turn, bools.contains("--dry-run")) {
        Ok(s) => s, Err(e) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {e}")),
    };
    if let (true, Some(held)) = (record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI), session) {
        if published_session(&record, &start).as_deref() != Some(held) {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} holds session {held} and its start would not resume it (its family names no resume argv the start carries), so a relaunch would start a fresh one; nothing was queued"));
        }
    }
    if session.is_some() && crate::recipe::resume_port(&record).is_some() && crate::recipe::stored_session(&record, &start) == Some(false) {
        let sid = start.session.as_deref().unwrap_or("");
        return CliAnswer::refuse(1, format!("fleet seat relaunch: refused - {seat}'s store holds no conversation {sid}, and its CLI opens a fresh one under ANOTHER id for an id it does not hold, so this relaunch could never prove it; nothing was queued and no pane was made. To move {seat} onto a fresh conversation: `fleet seat close {seat} --because TEXT` sets it down (and rests it), `fleet seat spawn {seat} --first-turn TEXT` starts it fresh, `fleet seat rest {seat} --end` ends the rest close left, then `fleet seat fold {seat} --from-session` carries the conversation it ran before into the fresh one"));
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let exit_text = crate::relaunchstop::exit_text(&record, &hs);
    let fold = req_session.is_some_and(|s| record.get("session").and_then(Value::as_str) != Some(s));
    let vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI);
    let dry = bools.contains("--dry-run");
    if renders && !pre_rendered { if let Some(refused) = ensure_config() { return refused; } }
    if let Some(why) = (!dry).then(|| duty.proxy_refusal(seat, &record)).flatten() {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - {why}; nothing was stopped or started"));
    }
    let start = if dry {
        start
    } else {
        match project_mcp(duty, seat, &record, start, true) {
            Ok(start) => start,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - MCP preparation: {err}; nothing was typed, stopped or started")),
        }
    };
    if now_mode && exit_text.is_none() && !dry {
        return CliAnswer::refuse(1, format!("fleet seat relaunch --now: {seat} runs {}, whose family names no exit text, so --now cannot end it from its prompt; nothing was typed, stopped or started. {}", record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, None)));
    }
    let (liveness, unknown) = duty.process_gone(seat, &record, &census);
    let mut drain = !now_mode && !bools.contains("--no-drain");
    let gone = liveness == crate::wake::relaunch::ProcessGone::Gone;
    let pid_held = match expect {
        Some(pid) if !matches!(asked, Asked::Ended | Asked::Moved) => crate::relaunchstop::expect_held(seat, &record, &census, &duty.proc_root, pid),
        Some(pid) if !gone => Err(format!("the process {pid} that was asked about has ended, and {seat} is not proven to run nothing since")),
        _ => Ok(()),
    };
    // A PLAN READS WHAT THE ASK WOULD. It holds, types, queues, renders and writes nothing, and what would refuse the
    // ask it says as its `now:`.
    if dry {
        let how = drain_plan(now_mode, bools.contains("--no-drain"), fold, vendor, exit_text.as_deref());
        // What would refuse the ask is said, never refused: a plan answers what it read.
        let waits = match (&pid_held, liveness) {
            (Err(why), _) => Some(format!("the ask would be refused: {why}")),
            (Ok(()), crate::wake::relaunch::ProcessGone::Unknown) => Some(format!("the ask would be refused: {unknown}, so whether its old process still runs is UNKNOWN")),
            (Ok(()), _) => drain_waits(duty, seat, &record, &census, liveness, drain && !fold, vendor, exit_text.as_deref(), bools.contains("--force"))
                .unwrap_or_else(|refused| Some(format!("the ask would be refused: {refused}"))),
        };
        if bools.contains("--json") {
            let mut env: BTreeSet<&str> = start.env.keys().map(String::as_str).chain(start.prepend.iter().map(|(name, _)| name.as_str())).collect();
            if start.path_prefix.is_some() { env.insert("PATH"); }
            return super::noderelaunch::json_answer(&json!({
                "seat": seat, "session": session, "moved_from": req_session.and(recorded.as_deref()),
                "how": drain_text_or(&how, waits.as_deref()), "cwd": start.cwd, "env": env, "seat_env": start.overlay, "first_turn": start.first_turn.is_some() || start.typed_turn.is_some(),
                "drain": !now_mode && !bools.contains("--no-drain"), "now": now_mode, "why": flags.get("--why").copied().or_else(|| words.get(1).copied()), "harness": harness_note, "fresh": outgrown,
                "waits": waits,
                "fab_jobs": {"state": "UNKNOWN", "jobs": [], "why": "a plan reads no fab jobs; use fab status and fab gate reconcile"},
            }));
        }
        let line = start.line();
        let mut lines = vec![format!("fleet seat relaunch {seat} - plan (nothing changed): {line}"), format!("  drain: {}", drain_text_or(&how, waits.as_deref())), first_turn_plan(&start)];
        if let Some(why) = &outgrown { lines.push(format!("  fresh: {why}")); }
        if let Some(note) = harness_note { lines.push(format!("  harness: {note}")); }
        return CliAnswer::out(0, lines);
    }
    if let Err(why) = pid_held { return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}; nothing was typed, queued, stopped or started")); }
    // Set where this relaunch may end the process only because its turn had ended: the stop asks that again.
    let mut turn_ended = asked == Asked::BetweenTurns && !gone;
    let mut stop = if now_mode { exit_text.as_deref().map(|t| crate::relaunchstop::Stop::Interrupt { exit_text: t }) } else if fold { None } else { Some(crate::relaunchstop::Stop::Close) };
    if liveness == crate::wake::relaunch::ProcessGone::Unknown {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {unknown}, so whether its old process still runs is UNKNOWN; a relaunch never starts a second process beside a live one, so nothing was typed, stopped or started"));
    }
    if asked == Asked::Moved && !gone {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} was stopped and its room moved, but a process of it reads live again, so nothing was typed, stopped or started"));
    }
    if stop.is_some() {
        match liveness {
            crate::wake::relaunch::ProcessGone::Live if drain && vendor => match between_turns(duty, seat) {
                Ok(()) => {
                    stop = Some(exit_text.as_deref().map_or(crate::relaunchstop::Stop::Close, |t| crate::relaunchstop::Stop::Interrupt { exit_text: t }));
                    (drain, turn_ended) = (false, true);
                }
                Err(why) => return queue_turn_end(duty, call, seat, &record, &census, rest, exit_text.as_deref(), &why),
            },
            crate::wake::relaunch::ProcessGone::Live if drain => return queue_relaunch(duty, call, seat, &record, &census, rest, exit_text.as_deref(), bools.contains("--force"), None),
            _ => {}
        }
    }
    if gone { drain = false; }
    let prep = HomePrep { label: "fleet seat relaunch", seat, record: &record, cwd: &cwd, start: &start, mode: StartMode::Relaunch, no_install: false, model: None, lock_wait: crate::home::CLAUDE_LOCK_WAIT.min(call.left()) };
    if let Err(refused) = prepare_home(duty, prep) { return CliAnswer::refuse(1, refused); }
    let records_dir = duty.state_root.join("seats");
    let intent_path = crate::wake::relaunch::write_intent(&records_dir, seat, rest, call.caller_text("name").unwrap_or("caller"), now_mode, &crate::wake::relaunch::current_resident(&duty.proc_root)).ok();
    match read_settings_map(&duty.global_dir) {
        Ok(smap) => { let _ = crate::seattree::at_start(&smap, &duty.global_dir, seat, &cwd); }
        Err(why) => { let _ = crate::seattree::at_start_unread(&duty.global_dir, seat, &cwd, &why); }
    }
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch") {
        Ok(h) => h,
        Err(e) => { if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); } return CliAnswer::refuse(1, e); }
    };
    // THE NEW PANE IS PLACED BEFORE THE OLD ONE IS STOPPED. The host's placement walk (`PaneHost::place`, the slot a
    // replace asks before it stops) names where the new pane goes, or refuses here with nothing typed, stopped or
    // started. It is the one placement `fleet seat start` asks too (`placed`).
    let host_start = match placed(host.as_ref(), seat, &record, &start, true) {
        Ok(s) => s,
        Err(err) => {
            if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: no place for the new pane: {err}"));
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s pane host cannot place a new pane ({err}); nothing was typed, stopped or started"));
        }
    };
    if let Some(why) = &outgrown { crate::wake::relaunch::append_log(&records_dir, seat, &format!("fresh: {why}")); }
    let work = Finish {
        seat: seat.to_owned(), record, census, start, host_start, stop: stop.as_ref().map(StopHow::of), liveness, now_mode, turn_ended, gone, drain,
        req_session: req_session.map(str::to_owned), session: session.map(str::to_owned), intent_path,
        args: rest.to_vec(), by: call.caller_text("name").unwrap_or("caller").to_owned(), moved,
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

/// A WRITE VERB ANSWERS BEFORE ITS HANDLER DEADLINE.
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

#[derive(Clone, Copy)]
pub(super) enum RelaunchAnswer { AtEnd, ByDeadline(std::time::Instant) }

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
    /// The relaunch's own words and asker, for the ask again a pending move makes after the stop ([`Asked::Moved`]).
    args: Vec<String>,
    by: String,
    /// What a pending room move came to before this relaunch read its cwd ([`super::seatset::pending_at_start`]).
    moved: Option<String>,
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
    let Finish { seat, record, census, start, mut host_start, stop, liveness, now_mode, turn_ended, gone, drain, req_session, session, intent_path, args, by, mut moved } = w;
    let (seat, req_session, session) = (seat.as_str(), req_session.as_deref(), session.as_deref());
    let stop = stop.as_ref().map(StopHow::as_stop);
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let records_dir = duty.state_root.join("seats");
    let mut stopped: Option<Vec<String>> = None;
    let mut carried_before_move = false;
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
        let has_pending = duty.register().get_map(seat).ok().flatten().is_some_and(|r| super::seatset::pending_to(&r).is_some());
        if has_pending {
            let (after_stop, why_unknown) = duty.process_gone(seat, &record, &duty.walk_census());
            if after_stop != crate::wake::relaunch::ProcessGone::Gone {
                if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                let detail = if after_stop == crate::wake::relaunch::ProcessGone::Live {
                    "another process of it reads live".to_owned()
                } else {
                    format!("whether it runs is UNKNOWN ({why_unknown})")
                };
                let why = format!("fleet seat relaunch: {seat}: its old process ended, but {detail}, so its pending room move was not applied and nothing was started");
                crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
                return CliAnswer::refuse(1, why);
            }
            if let (Some(sid), Some(from), Some(home)) = (session, record.get("rehomed_from").and_then(Value::as_str), record.get("config_home").and_then(Value::as_str)) {
                match carry_session(&record, Some(from), Path::new(home), sid) {
                    Ok(line) => {
                        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch{line}"));
                        let register = duty.register();
                        let cleared = register.get_map(seat).map_err(|e| e.to_string()).and_then(|r| r.ok_or_else(|| "no record".to_owned())).and_then(|mut r| {
                            r.remove("rehomed_from");
                            record::put_map(&register, seat, &mut r).map(|_| ()).map_err(|e| e.to_string())
                        });
                        if let Err(why) = cleared {
                            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch carried session, but rehomed_from was not cleared ({why})"));
                        }
                        carried_before_move = true;
                    }
                    Err(why) => {
                        if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused{why}"));
                        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s session did not reach its new home{why}; nothing was started"));
                    }
                }
            }
        }
        // A room that moved is started from the moved record, so the relaunch is asked again inside its own hold;
        // a move that failed starts the seat in its old room, the move still pending.
        match super::seatset::apply_pending_move(duty, seat) {
            Ok(Some((line, true))) => {
                crate::wake::relaunch::append_log(&records_dir, seat, &line);
                if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                let ended = stopped.as_ref().map(|typed| format!("its old process ended first: {}", typed.join(", "))).unwrap_or_default();
                return restart_moved(duty, seat, &args, &by, &census, &record, format!("fleet seat relaunch: {seat}: {ended}; {line}"));
            }
            Ok(Some((line, false))) | Err(line) => { crate::wake::relaunch::append_log(&records_dir, seat, &line); moved = Some(line); }
            Ok(None) => {}
        }
    }
    // A rehomed seat resumes from its NEW home: top up the carried transcript from the home it left, now that the old
    // process has ended and its transcript is final (carry_session; record `rehomed_from`, written by `rehome`).
    // A carry that did not hold refuses the start: a resume there would open the conversation without the turns written on
    // the home it left (or a fresh one). The old process has ended, so the record keeps its new home for a later start.
    let mut carried = false;
    if !carried_before_move {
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
    let typed = format!("{typed}{}", arm_prompt_answer(duty, seat, &handle, &record).map(|w| format!("; {w}")).unwrap_or_default());
    let note = if turn_ended { format!("its turn had ended, so it was relaunched now onto {handle}{ended}") } else if now_mode { format!("relaunched now onto {handle}{}", if stopped.is_some() { ended.clone() } else { " (its process had already ended)".to_owned() }) }
        else if stopped.is_some() { format!("replaced now (--no-drain, handle={handle}){ended}") } else if gone { format!("its process is gone, so it is replaced now with no wait for a turn end (handle={handle})") } else if !drain { format!("replaced now (--no-drain, handle={handle})") } else { format!("relaunched handle={handle}") };
    let back = landed.said.map(|words| format!("; {words}")).unwrap_or_default();
    let note = format!("{note}{back}{typed}");
    crate::wake::relaunch::append_log(&records_dir, seat, &note);
    let mut lines = vec![format!("fleet seat relaunch: {seat}: {note}")];
    lines.extend(moved.map(|line| format!("  {line}")));
    // Read after the home preparation above and before the pane starts: what is still untrusted now is what this start
    // meets, and the off-home move that asked this relaunch (the autoswitch) is told it as a start's caller is.
    lines.extend(duty.start_trust_warning(seat, &record, Path::new(&start.cwd)).map(|words| format!("  {words}")));
    if let Some(line) = pane_quota_line(duty, &record, seat, &handle) { lines.push(line); }
    CliAnswer::out(0, lines)
}

/// A relaunch whose stop ended the seat's process and whose pending room move then applied ([`relaunch_finish`]), asked
/// again as [`Asked::Moved`] so its start is built on the moved record. A refusal there leaves the seat stopped in its new
/// room, so it is queued for the seat waker (crate::relaunchqueue), whose look starts it once the refusal clears and says
/// why until then; no stopped seat is left with nothing coming.
fn restart_moved(duty: &SeatsDuty, seat: &str, args: &[String], by: &str, census: &crate::census::Census, record: &Map<String, Value>, said: String) -> CliAnswer {
    let mut ans = as_kernel(by, |call| relaunch_with(duty, call, args, RelaunchAnswer::AtEnd, Asked::Moved));
    if ans.rc == 0 {
        ans.lines.insert(0, said);
        return ans;
    }
    let records_dir = duty.state_root.join("seats");
    let mut pids: BTreeMap<i32, Option<u64>> = census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)).map(|r| (r.pid, Some(r.starttime))).collect();
    for pid in census.by_seat.get(seat).into_iter().flatten() { pids.entry(*pid).or_insert(None); }
    let handle = record.get("handle").and_then(Value::as_str).unwrap_or("");
    let doc = crate::relaunchqueue::record(seat, args, by, &record::now_ts(), handle, "", &pids, false);
    let why = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join(" ");
    let line = match crate::relaunchqueue::write(&records_dir, seat, &doc) {
        Ok(()) => format!("its start in the moved room was refused ({why}); it is queued for the seat waker, which starts it once that clears (`fleet seat status {seat}` says why until then)"),
        Err(e) => format!("its start in the moved room was refused ({why}), and its queue did not write ({e}); `fleet seat relaunch {seat}` starts it"),
    };
    crate::wake::relaunch::append_log(&records_dir, seat, &line);
    CliAnswer::refuse(1, format!("{said}; {line}"))
}

/// Whether `seat`'s turn reads between turns by the one verdict its state reads (`Facts::turn`): Ok, else why not (mid-turn,
/// or a turn that did not read, which is never taken for an ended one).
pub(super) fn between_turns(duty: &SeatsDuty, seat: &str) -> Result<(), String> {
    check_between_turns(duty.verdict(seat)?.1)
}

/// [`between_turns`] reusing a pass-scoped `census` and [`BeaconFactsPass`] instead of walking `/proc` and computing
/// unrelated facts (`saved`, `settings`, `live_sets`, `archive_live`, `at_dialog`, `reads.line`) per seat.
pub(super) fn between_turns_with(
    duty: &SeatsDuty,
    seat: &str,
    census: &crate::census::Census,
    pass: &mut crate::duty::BeaconFactsPass,
) -> Result<(), String> {
    let facts = duty.beacon_facts_with(seat, census, &duty.proc_root, pass)?;
    if facts.turn.as_word() == Some(crate::state::TURN_BETWEEN) {
        return Ok(());
    }
    Err(facts
        .turn_detail
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| format!("its turn reads {}", facts.turn.as_word().unwrap_or("UNKNOWN"))))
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

/// THE FIRST TURN ITS ARGV CANNOT CARRY IS TYPED INTO THE NEW PANE.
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

/// A START ANSWERS ITS CLI'S OWN QUESTION.
pub(super) fn arm_prompt_answer(duty: &SeatsDuty, seat: &str, handle: &str, record: &Map<String, Value>) -> Option<String> {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let rows = crate::cliprompt::table(&hs);
    let secs = |key: &str, default: f64| hs.number(key).ok().filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default).min(86_400.0);
    let (window_s, look_s) = (secs(crate::cliprompt::WATCH_KEY, 120.0), secs("seats.pane_busy_s", 10.0).max(0.05));
    let account = {
        let (pages, unread) = crate::accountpage::Pages::from_settings(&hs);
        if let Some(why) = unread { crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("pane {handle}: {why}")); }
        let never = hs.words(crate::accountpage::NEVER_KEY).unwrap_or_default();
        let (s, rec) = (seat.to_owned(), record.clone());
        crate::cliprompt::AccountWatch { pages, last_rows: secs("autoswitch.dialog_last_rows", 6.0).max(1.0) as usize,
            may_copy: Box::new(move |q| crate::accountpage::start_may_copy(&s, &rec, &never, q)) }
    };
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
    crate::cliprompt::answer_watch(seat, rows, Some(account), fleetd_infra::time::safe_duration_secs(window_s), fleetd_infra::time::safe_duration_secs(look_s), tail, send, bound, done)
        .map(|_| format!("CLI prompts: pane {handle} is watched {}s for a seats.blocking_prompts question it answers; its outcome goes to its relaunch log", window_s as i64))
}

/// A seat's pane tail, as many lines as `seats.pane_tail_lines`; None when it does not read.
fn pane_tail(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, handle: &str) -> Option<String> {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    host.tail(handle, hs.number("seats.pane_tail_lines").unwrap_or(40.0).max(1.0) as usize).ok()
}

/// THE ONE READER of the seat's own background work a draining relaunch waits on, asked at the ask ([`drain_custody`]),
/// at the queue's look ([`SeatsDuty::queued_turn_end`]) and at the exit dialog ([`SeatsDuty::queued_dialog`]): the agent
/// rows of its pane's `tail`, else its session transcript (crate::relaunchqueue::live_work), `own` its processes. Ok when
/// none runs; Err names it, or why that is UNKNOWN.
fn background_work(duty: &SeatsDuty, record: &Map<String, Value>, tail: Option<&str>, own: &[i64]) -> Result<(), String> {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    crate::relaunchqueue::live_work(record, tail, &setting_words_of(&hs, crate::relaunchqueue::AGENT_MARKS), duty.background_census(), Some((&duty.proc_root, own)))
}

/// A Claude Code drain's custody: the host, the pane its exit goes to, the processes that exit ends, and the seat's own
/// background work that holds the exit ([`background_work`]; None when none runs, or `force`). Err refuses: no host, or
/// no pane in its custody.
#[allow(clippy::type_complexity)] // the four parts the ask and the plan both read
fn drain_custody(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, force: bool) -> Result<(Box<dyn crate::host::PaneHost>, String, BTreeMap<i32, Option<u64>>, Option<String>), String> {
    let host = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch")?;
    let (handle, pids) = crate::relaunchstop::custody_pane(host.as_ref(), seat, record, census, &duty.proc_root, "fleet seat relaunch").map_err(|why| format!("{why}; nothing was queued"))?;
    let waits = if force { None } else {
        let own: Vec<i64> = pids.keys().map(|p| i64::from(*p)).collect();
        background_work(duty, record, pane_tail(duty, host.as_ref(), &handle).as_deref(), &own).err()
    };
    Ok((host, handle, pids, waits))
}

/// What a plan says the drain waits on NOW, read by the ask's own readers: a live vendor seat's turn ([`between_turns`]), a
/// live Claude Code seat's own background work ([`drain_custody`]), or a process already gone. Err: the ask would refuse.
#[allow(clippy::too_many_arguments)] // the ask's own words, read as the ask reads them
fn drain_waits(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, liveness: crate::wake::relaunch::ProcessGone, draining: bool, vendor: bool, exit: Option<&str>, force: bool) -> Result<Option<String>, String> {
    use crate::wake::relaunch::ProcessGone;
    match liveness {
        ProcessGone::Gone => Ok(Some("its process is gone, so nothing is waited on: it would start now".to_owned())),
        ProcessGone::Live if draining && vendor => Ok(between_turns(duty, seat).err().map(|why| format!("its turn has not ended ({why}), so it would be queued to its turn end with nothing typed"))),
        ProcessGone::Live if draining && exit.is_some() && claude_harness(record) => {
            let (_, handle, _, waits) = drain_custody(duty, seat, record, census, force)?;
            Ok(waits.map(|why| format!("{why}, so it would be queued with nothing typed into pane {handle} until a look of the seat waker reads its turn ended with none running")))
        }
        _ => Ok(None),
    }
}

/// The plan's drain line: its step, and what it waits on now.
fn drain_text_or(how: &str, waits: Option<&str>) -> String {
    waits.map_or_else(|| how.to_owned(), |w| format!("{how}; now: {w}"))
}

/// A DRAIN HELD BY THE SEAT'S OWN BACKGROUND WORK IS QUEUED, NOT REFUSED. Nothing is typed: the record
/// (crate::relaunchqueue `turn_end` and `waits`) waits for the seat waker's look ([`SeatsDuty::queued_turn_end`])
/// to read the seat between turns with none of that work running, which asks the relaunch again and types the exit
/// then. No agent of the seat is ended for it. Asking again keeps the first ask's clock.
#[allow(clippy::too_many_arguments)]
fn queue_background_wait(duty: &SeatsDuty, call: &Call<'_>, seat: &str, rest: &[String], handle: &str, exit: &str, pids: &BTreeMap<i32, Option<u64>>, why: &str) -> CliAnswer {
    use crate::relaunchqueue as q;
    let records_dir = duty.state_root.join("seats");
    // If an earlier ask already typed the exit into a still-live process, keep that typed queue intact: replacing it
    // with a `turn_end` record would divert the waker away from `queued_dialog`, leaving the exit dialog unconfirmed.
    let by = call.caller_text("name").unwrap_or("caller");
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let at = crate::record::epoch_ts(now).unwrap_or_default();
    let mut doc = q::record(seat, rest, by, &at, handle, exit, pids, false);
    let mut queued = q::read(&records_dir, seat);
    if let Some(existing) = queued.as_mut() {
        let already_typed = existing.get(q::TURN_END).and_then(Value::as_bool) != Some(true);
        let live = q::pids(existing).into_iter().any(|(p, born)| !crate::relaunchstop::ended(&duty.proc_root, p, born));
        if already_typed && live {
            // Honor updated start arguments only for the same typed exit and exact process generation.
            // Keep the original dialog phase, timestamp and force decision.
            if ["handle", "exit", "pids"].iter().all(|k| existing.get(*k) == doc.get(*k)) && existing.get("args") != doc.get("args") {
                existing.insert("args".into(), json!(rest));
                existing.insert("by".into(), json!(by));
                if let Err(e) = q::write(&records_dir, seat, existing) {
                    return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: the already typed exit's queue did not update ({e})"));
                }
            }
            let at = existing.get("at").and_then(Value::as_str).unwrap_or("?");
            let existing_handle = existing.get("handle").and_then(Value::as_str).unwrap_or(handle);
            let existing_exit = existing.get("exit").and_then(Value::as_str).unwrap_or(exit);
            return CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: already queued at {at} ({existing_exit} was already typed into pane {existing_handle}); while {why}, nothing more was typed and its exit dialog will stay unconfirmed until that work ends. `fleet seat status {seat}` shows it; `--force` confirms over that work, and {} instead", crate::relaunchstop::cuts_the_turn(seat, Some(existing_exit)))]);
        }
    }
    let since = queued.filter(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true))
        .and_then(|d| d.get(q::QUEUED_AT).and_then(Value::as_f64)).unwrap_or(now);
    doc.insert(q::TURN_END.into(), json!(true));
    doc.insert(q::QUEUED_AT.into(), json!(since));
    doc.insert(q::WAITS.into(), json!(why));
    if let Err(e) = q::write(&records_dir, seat, &doc) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}, and its queued record did not write ({e}); nothing was typed or queued"));
    }
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by} with nothing typed into pane {handle}: {why}"));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - {why}, and {exit} would end that work with its process, so nothing was typed. At the first look of the seat waker (bones.seat_wake.look_s) that reads its turn ended with no background work of its own, {exit} is typed into pane {handle}, and it starts again once its process is gone; no agent of it is ended for this. `fleet seat status {seat}` shows what it waits on; `--force` types {exit} now over that work, and {} instead", crate::relaunchstop::cuts_the_turn(seat, Some(exit)))])
}

/// `fleet seat relaunch <seat>` (no `--now`, no `--no-drain`) over a live seat: its exit is typed into its pane now, Claude
/// Code holds it to the turn end, and the seat waker starts the seat again once its process is gone (crate::relaunchqueue).
/// Refused, with nothing typed, for a family whose CLI is not measured to hold a typed command to its turn end. A seat
/// whose own background work the exit would end is queued with nothing typed until that work has ended
/// ([`queue_background_wait`]) unless `--force`; a node's drain is refused for it, as its own look asks again.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_relaunch(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], exit_text: Option<&str>, force: bool, drain_rest: Option<DrainRest<'_>>) -> CliAnswer {
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some("claude" | "claude-native" | "claude-proxy"));
    let Some(exit) = exit_text.filter(|_| claude) else {
        let pids: Vec<String> = census.by_seat.get(seat).into_iter().flatten().map(|p| format!("pid {p}")).collect();
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} runs ({}); a relaunch at its turn end types its exit into its pane for its CLI to hold until the turn ends, which only Claude Code is measured to do, and {seat} runs {}, so nothing was typed or started beside it. {} and starts it again",
            if pids.is_empty() { "its process is live by its family's proof".to_owned() } else { pids.join(", ") },
            record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, exit_text)));
    };
    let (host, handle, pids, waits) = match drain_custody(duty, seat, record, census, force) { Ok(found) => found, Err(why) => return CliAnswer::refuse(1, why) };
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    if let Some(why) = waits {
        // A node's drain asks again at each of its own looks (crate::nodedrain), and its rest is held only while it asks,
        // so it keeps the refusal; every other drain waits in the queue.
        if drain_rest.is_some() {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}; its exit would end that work with its process, so nothing was typed and nothing was queued. Ask again once it has ended; `--force` queues it anyway, and `--now \"WHY\"` interrupts it now"));
        }
        return queue_background_wait(duty, call, seat, rest, &handle, exit, &pids, &why);
    }
    let register = duty.register();
    let duty_holds = DutyHolds { duty, register: &register, waking: None };
    let drain_holds = drain_rest.map(|drain_rest| DrainHolds {
        inner: DutyHolds { duty, register: &register, waking: None },
        drain_rest,
    });
    let holds: &dyn crate::host::Holds = match &drain_holds {
        Some(h) => h,
        None => &duty_holds,
    };
    let gated = seat_gate(&hs, host.as_ref(), holds, record);
    let origin = std::time::Instant::now();
    let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
    let mut now = || origin.elapsed().as_secs_f64();
    let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
    let mut ready = |at: f64| if at <= TYPE_BUDGET_S { Ok(()) } else { Err(format!("past its own {}s deadline, so nothing was typed", TYPE_BUDGET_S as i64)) };
    match gated.type_into_bounded(seat, &handle, exit, &mut clock, Some(&mut ready)) {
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

/// Pass-scoped scratch state for [`SeatsDuty::queued_relaunches`]: shares ONE cached read-only census and ONE
/// [`BeaconFactsPass`] across every waiting `turn_end` seat (instead of walking `/proc` uncached 1+N times), and
/// walks a fresh uncached census lazily only when a queued PID has actually ended.
#[derive(Default)]
struct QueuedPass {
    turn_census: Option<crate::census::Census>,
    facts_pass: Option<crate::duty::BeaconFactsPass>,
    fresh_census: Option<crate::census::Census>,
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

    pub fn relaunch_by_kernel(&self, seat: &str, args: &[String]) -> (Option<i32>, String) {
        let rest: Vec<String> = std::iter::once(seat.to_owned()).chain(args.iter().cloned()).collect();
        let ans = as_kernel("fleetd", |call| relaunch_with(self, call, &rest, RelaunchAnswer::AtEnd, Asked::Now));
        (Some(ans.rc), ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join("; "))
    }

    pub fn lost_relaunches_as_kernel(&self) -> Vec<String> {
        as_kernel(crate::waketick::SENDER, |call| self.lost_relaunches(call))
    }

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
        let mut pass = QueuedPass::default();
        seats.iter().filter_map(|seat| self.queued_step(call, &records_dir, seat, &mut pass)).collect()
    }

    /// crate::relaunchqueue's step for one seat (its module doc): confirm the exit dialog, start the seat once its queued
    /// process is gone, drop a queue another start overtook, or leave it standing and say why once.
    fn queued_step(&self, call: &Call<'_>, records_dir: &Path, seat: &str, pass: &mut QueuedPass) -> Option<String> {
        use crate::relaunchqueue as q;
        use crate::wake::relaunch::{append_log, valid_relaunch_args, ProcessGone};
        let say = |line: String| { append_log(records_dir, seat, &line); Some(format!("{seat}: {line}")) };
        let Some(doc) = q::read(records_dir, seat) else {
            q::remove(records_dir, seat);
            return say("an unreadable queued relaunch was removed".to_owned());
        };
        let record = match self.cached_seat_record(&self.register(), seat) {
            Ok(Some(rec)) => rec,
            Ok(None) => { q::remove(records_dir, seat); return say("its queued relaunch was dropped: the seat has no record".to_owned()); }
            Err(_) => return None,
        };
        // A MARKED-DOWN SEAT'S QUEUED RELAUNCH NEVER FIRES. The down removes the queue (duty/downup.rs), and this look
        // drops one that outlives the removal — queued before the down, or written by a hand in between.
        if let Some(down) = crate::wake::rest::down_of(&record) {
            q::remove(records_dir, seat);
            return say(format!("its queued relaunch was dropped: the seat is marked {} and a marked-down seat is never started; `fleet seat up {seat}` clears the mark", crate::wake::rest::describe_down(&down)));
        }
        let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
        if !valid_relaunch_args(seat, &args) {
            q::remove(records_dir, seat);
            return say("its queued relaunch names words that are not a relaunch of this seat, so it was removed".to_owned());
        }
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let keep = args.iter().any(|a| a == "--keep-rest");
        let rested = crate::wake::read::rest_record(&self.global_dir, seat);
        // A rest record that will not read decides nothing (as an unread census decides nothing below): the queue
        // stays and says why once, never read as no rest.
        if let crate::wake::Reader::Unknown(why) = &rested {
            return self.queued_held(records_dir, seat, doc, &format!("whether the seat rests is UNKNOWN: its rest record will not read ({why}), so nothing was started or dropped"));
        }
        if let Some(why) = crate::wake::policy::standing_rest(&rested, seat, now, keep) {
            q::remove(records_dir, seat);
            return say(format!("its queued relaunch was dropped: {why}"));
        }
        let queued = q::pids(&doc);
        if queued.is_empty() {
            q::remove(records_dir, seat);
            return say("its queued relaunch named no process, so it was removed".to_owned());
        }
        if queued.iter().any(|(pid, born)| !crate::relaunchstop::ended(&self.proc_root, *pid, *born)) {
            if doc.get(q::TURN_END).and_then(Value::as_bool) == Some(true) {
                return self.queued_turn_end(call, records_dir, seat, doc, &args, &record, pass);
            }
            return self.queued_dialog(records_dir, seat, &doc, &record);
        }
        // The fire reads its process table alone (process_gone), never the seat's state: a chat presence beat that keeps
        // `fleet seat state` from calling a seat dead never holds a queued relaunch whose process is gone. An unproven
        // absence holds it, and says so on the record instead of waiting silently.
        let census = pass.fresh_census.get_or_insert_with(|| self.walk_census());
        match crate::wake::relaunch::process_gone(seat, &record, census, &self.proc_root) {
            ProcessGone::Unknown => self.queued_held(records_dir, seat, doc, "its queued process ended, but whether any process of the seat still runs is UNKNOWN (the process census did not read complete, or /proc did not list its session's holders), so nothing was started yet"),
            ProcessGone::Live => {
                q::remove(records_dir, seat);
                say("its queued process ended and it already runs again by another start, so the queued relaunch was dropped and nothing was started".to_owned())
            }
            ProcessGone::Gone => {
                let ans = relaunch_with(self, call, &args, RelaunchAnswer::AtEnd, Asked::Ended);
                pass.fresh_census = None;
                pass.turn_census = None;
                if ans.rc == 0 {
                    q::remove(records_dir, seat);
                    return Some(format!("{seat}: queued relaunch fired: {}", ans.lines.join(" ")));
                }
                let why = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
                self.queued_held(records_dir, seat, doc, &format!("its process ended and the start was refused: {why}"))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn queued_turn_end(&self, call: &Call<'_>, records_dir: &Path, seat: &str, doc: Map<String, Value>, args: &[String], record: &Map<String, Value>, pass: &mut QueuedPass) -> Option<String> {
        use crate::host::Settings;
        use crate::relaunchqueue as q;
        let drain_s = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }.number("seats.relaunch_drain_s").unwrap_or(600.0);
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let since = doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or(now);
        let census = pass.turn_census.get_or_insert_with(|| self.walk_census_cached());
        let facts_pass = pass.facts_pass.get_or_insert_with(|| self.beacon_facts_pass());
        if between_turns_with(self, seat, census, facts_pass).is_err() {
            if now - since <= drain_s {
                return self.queued_held(records_dir, seat, doc, "its turn has not ended");
            }
            let live = q::pids(&doc).into_iter().filter(|(p, born)| !crate::relaunchstop::ended(&self.proc_root, *p, *born)).map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
            let why = format!("its turn has not ended within seats.relaunch_drain_s ({}s) and its pid {live} still runs, so nothing was typed, stopped or started; it stays queued and fires at its next turn end ({})", drain_s as i64, crate::relaunchstop::cuts_the_turn(seat, doc.get("exit").and_then(Value::as_str).filter(|x| !x.is_empty())));
            return self.queued_held(records_dir, seat, doc, &why);
        }
        // Its own background work is read again first, by the one reader: while a row of it shows, a look reads that pane's
        // tail and nothing more.
        if doc.contains_key(q::WAITS) {
            let own: Vec<i64> = q::pids(&doc).into_iter().map(|(p, _)| i64::from(p)).collect();
            let tail = doc.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).and_then(|handle| {
                resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch").ok().and_then(|host| pane_tail(self, host.as_ref(), handle))
            });
            if let Err(why) = background_work(self, record, tail.as_deref(), &own) {
                return self.queued_held(records_dir, seat, doc, &format!("its turn has ended, and {why}, so nothing was typed; its exit is typed at the first look that reads none"));
            }
        }
        let ans = relaunch_seat(self, call, args, RelaunchAnswer::AtEnd);
        pass.turn_census = None;
        pass.fresh_census = None;
        if ans.rc != 0 {
            let why = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
            return self.queued_held(records_dir, seat, doc, &format!("its turn ended and the relaunch was refused: {why}"));
        }
        // A turn (or background work) that started again between this read and the relaunch's own queues it again with
        // nothing typed: still waiting, said once. A Claude Code drain's ask that typed its exit leaves the typed queue.
        if q::read(records_dir, seat).is_some_and(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true)) { return None; }
        Some(format!("{seat}: queued relaunch fired at its turn end: {}", ans.lines.join(" ")))
    }

    /// The queued process still runs: when its pane shows the exit dialog (its turn ended into the queued exit), the
    /// one reader of its own background work ([`background_work`]) decides, and its answer goes through the one gated
    /// key door (`fleet seat type`/`key`'s: hold, presence; [`seat_gate`]). None runs, or the queue was `--force`d: the
    /// dialog is confirmed on its `seats.relaunch_now_dialog` option. Some runs, or its reading is UNKNOWN: Esc backs
    /// the dialog out and the queue becomes a turn-end one with nothing typed, waiting on that work
    /// ([`queue_background_wait`]'s record), so the seat is back at its box and hears its wakes; its exit is typed
    /// again at the first look that reads none running. THE CLASS: the dialog was known by a bare substring of its
    /// tail, and a dialog held for work stayed up, so a pane at it was deaf until a person answered; a pane that did
    /// not read, or that asked another question, said nothing. Each now says why on the record (`fleet seat status`)
    /// and in its relaunch log.
    fn queued_dialog(&self, records_dir: &Path, seat: &str, doc: &Map<String, Value>, record: &Map<String, Value>) -> Option<String> {
        use crate::host::Settings;
        use crate::relaunchqueue as q;
        if doc.get("dialog_confirmed").and_then(Value::as_bool) == Some(true) { return None; }
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let option = hs.text("seats.relaunch_now_dialog").ok().filter(|t| !t.is_empty())?;
        let handle = doc.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty())?;
        let host = match resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch") {
            Ok(host) => host,
            Err(why) => return self.queued_held(records_dir, seat, doc.clone(), &format!("whether its pane shows the exit dialog is UNKNOWN: {why}")),
        };
        let tail = match host.tail(handle, hs.number("seats.pane_tail_lines").unwrap_or(40.0).max(1.0) as usize) {
            Ok(tail) => tail,
            Err(e) => return self.queued_held(records_dir, seat, doc.clone(), &format!("whether its pane {handle} shows the exit dialog is UNKNOWN: its screen did not read ({e})")),
        };
        let rows = crate::cliprompt::guarding(&hs);
        let prompt = match crate::relaunchstop::exit_dialog(&tail, &rows, &option) {
            None => return None,
            Some((asked, false)) => return self.queued_held(records_dir, seat, doc.clone(), &format!("its pane {handle} asks {:?} (seats.blocking_prompts), which is not its exit dialog (no {option:?} option), so nothing was typed; a person answers it in the pane", asked.text)),
            Some((asked, true)) => asked.clone(),
        };
        let work = if doc.get("forced").and_then(Value::as_bool) == Some(true) { Ok(()) } else {
            let own: Vec<i64> = q::pids(doc).into_iter().map(|(p, _)| i64::from(p)).collect();
            background_work(self, record, Some(&tail), &own)
        };
        let register = self.register();
        let holds = DutyHolds { duty: self, register: &register, waking: None };
        let gated = seat_gate(&hs, host.as_ref(), &holds, record);
        let step_s = hs.number("seats.pane_busy_s").unwrap_or(10.0);
        let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
        let answer = match &work {
            Ok(()) => crate::cliprompt::Answer::Option(option.clone()),
            Err(_) => crate::cliprompt::Answer::Keys(crate::relaunchstop::ESCAPE.to_owned()),
        };
        let not_typed = match gated.answer_into(seat, handle, &crate::relaunchstop::exit_dialog_answer(&prompt, answer), step_s, &mut sleep) {
            crate::host::Typed::Sent => None,
            crate::host::Typed::Held { why, .. } => Some(format!("it is held ({why})")),
            crate::host::Typed::Refused(why) | crate::host::Typed::Present(why) => Some(why),
        };
        let mut doc = doc.clone();
        let line = match (work, not_typed) {
            (Ok(()), Some(why)) => return self.queued_held(records_dir, seat, doc, &format!("its turn ended into the exit dialog {:?}, which was not confirmed: {why}", prompt.text)),
            (Err(work), Some(why)) => return self.queued_held(records_dir, seat, doc, &format!("its turn ended into the exit dialog {:?} while {work}, and its Esc was not typed: {why}", prompt.text)),
            (Ok(()), None) => {
                doc.remove("held");
                doc.insert("dialog_confirmed".into(), Value::Bool(true));
                format!("its turn ended into the exit dialog {:?}, confirmed on {option:?} in pane {handle}", prompt.text)
            }
            (Err(work), None) => {
                let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
                doc.remove("held");
                doc.insert(q::TURN_END.into(), json!(true));
                doc.insert(q::QUEUED_AT.into(), json!(now));
                doc.insert(q::WAITS.into(), json!(work));
                format!("its turn ended into the exit dialog {:?} while {work}, so Esc backed it out in pane {handle} and none of that work was ended; it stays queued with nothing typed, and its exit is typed again at the first look that reads its turn ended with none running", prompt.text)
            }
        };
        let _ = q::write(records_dir, seat, &doc);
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

#[cfg(test)]
mod queued_scaling_tests {
    use super::*;
    use crate::census::{Census, Kind, Row};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("seatwake-queued-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_proc_pid(proc_root: &Path, pid: i32, born: u64, seat: Option<&str>) {
        let pdir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(pdir.join("fd")).unwrap();
        let comm = if seat.is_some() { "claude" } else { "sleep" };
        std::fs::write(
            pdir.join("stat"),
            format!("{pid} ({comm}) S 1 {pid} {pid} 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 {born} 100 200\n"),
        )
        .unwrap();
        std::fs::write(pdir.join("comm"), format!("{comm}\n")).unwrap();
        if let Some(s) = seat {
            std::fs::write(pdir.join("cmdline"), b"claude\0--resume\0sess\0").unwrap();
            std::fs::write(pdir.join("environ"), format!("CLAUDE_CONFIG_DIR={}\0FLEET_CHAT_NAME={s}\0", proc_root.display())).unwrap();
            std::fs::write(pdir.join("status"), format!("Uid:\t1000\t1000\t1000\t1000\nNSpid:\t{pid}\n")).unwrap();
            std::os::unix::fs::symlink("/usr/bin/claude", pdir.join("exe")).unwrap();
            std::os::unix::fs::symlink(proc_root, pdir.join("cwd")).unwrap();
            std::os::unix::fs::symlink("/dev/pts/0", pdir.join("fd/0")).unwrap();
        } else {
            std::fs::write(pdir.join("cmdline"), b"sleep\x0060\x00").unwrap();
            std::fs::write(pdir.join("environ"), b"PATH=/usr/bin\0").unwrap();
            std::os::unix::fs::symlink("/bin/sleep", pdir.join("exe")).unwrap();
        }
    }

    fn seed_seat(root: &Path, seat: &str, pid: i32, born: u64, turn_end: bool) {
        let records = root.join("seats");
        std::fs::create_dir_all(&records).unwrap();
        let reg = crate::record::Register::new(records.clone(), records.clone()).with_global_dir(root.to_path_buf());
        let mut rec = Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!(seat));
        rec.insert("harness".into(), json!("claude-native"));
        rec.insert("pane_host".into(), json!("no-such-host"));
        rec.insert("handle".into(), json!(format!("term_{seat}")));
        rec.insert("session".into(), json!(format!("sess-{seat}")));
        rec.insert("session_pid".into(), json!(pid));
        rec.insert("session_pid_identity".into(), json!(format!("proc:{born}")));
        crate::record::put_map(&reg, seat, &mut rec).unwrap();

        let pids = BTreeMap::from([(pid, Some(born))]);
        let args = vec![seat.to_owned(), "--no-first-turn".to_owned()];
        let mut doc = crate::relaunchqueue::record(
            seat,
            &args,
            "fleetd",
            "2026-12-22T05:58:00Z",
            &format!("term_{seat}"),
            "/exit",
            &pids,
            false,
        );
        if turn_end {
            doc.insert(crate::relaunchqueue::TURN_END.into(), json!(true));
            doc.insert(crate::relaunchqueue::QUEUED_AT.into(), json!(1_797_918_000.0));
        }
        crate::relaunchqueue::write(&records, seat, &doc).unwrap();
    }

    fn thread_rchar() -> u64 {
        let raw = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    #[test]
    fn queued_turn_end_reuses_one_census_walk_across_many_seats() {
        let root = unique_dir("many-turn-end");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"seats.relaunch_drain_s": 600}"#).unwrap();

        let mut census_rows = Vec::new();
        let mut by_seat = BTreeMap::new();
        for i in 0..8 {
            let seat = format!("worker-{i}");
            let pid = 40_000 + i;
            let born = 10_000 + i as u64;
            write_proc_pid(&proc_root, pid, born, Some(&seat));
            seed_seat(&root, &seat, pid, born, true);
            census_rows.push(Row {
                pid,
                ppid: 1,
                starttime: born,
                comm: "claude".into(),
                kind: Kind::Anthropic,
                cli: "claude",
                seat: Some(seat.clone()),
                home: None,
                attribution: "env",
                session: Some(format!("sess-{seat}")),
                session_via: Some("harness"),
                family_env: None,
                session_shared: false,
                harness_pid: None,
                cwd: None,
                pane: Some(format!("term_{seat}")),
                leader: Some(pid),
                parent_pid: None,
                headless: false,
                child: false,
            });
            by_seat.insert(seat, vec![pid]);
        }
        let template = Census { rows: census_rows, by_seat, ..Census::default() };
        let walks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&walks);
        let duty = SeatsDuty::new(&root, &root, None).with_runtime(
            proc_root.clone(),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                template.clone()
            }),
            Arc::new(|| Ok(Vec::new())),
        );

        let _ = duty.queued_relaunches_as_kernel();
        let turn_end_walks = walks.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            turn_end_walks, 1,
            "8 queued turn_end seats must share ONE census walk per tick, not 1+N walks; got {turn_end_walks}"
        );

        // Typed-exit queues whose PIDs are still running do not need a census walk at all.
        let root2 = unique_dir("many-dialog");
        let proc_root2 = root2.join("proc");
        std::fs::create_dir_all(&proc_root2).unwrap();
        std::fs::write(root2.join("settings.json"), r#"{"seats.relaunch_now_dialog": ""}"#).unwrap();
        for i in 0..4 {
            let seat = format!("dialog-{i}");
            let pid = 41_000 + i;
            let born = 20_000 + i as u64;
            write_proc_pid(&proc_root2, pid, born, Some(&seat));
            seed_seat(&root2, &seat, pid, born, false);
        }
        let walks2 = Arc::new(AtomicUsize::new(0));
        let counter2 = Arc::clone(&walks2);
        let duty2 = SeatsDuty::new(&root2, &root2, None).with_runtime(
            proc_root2,
            Arc::new(move |_| {
                counter2.fetch_add(1, Ordering::SeqCst);
                Census::default()
            }),
            Arc::new(|| Ok(Vec::new())),
        );
        let _ = duty2.queued_relaunches_as_kernel();
        let dialog_walks = walks2.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&root2);
        assert_eq!(
            dialog_walks, 0,
            "live non-turn_end queued seats should walk /proc zero times; got {dialog_walks}"
        );
    }

    #[test]
    fn queued_turn_end_reuses_census_cache_in_steady_state_and_reads_fresh_when_pid_ends() {
        let root = unique_dir("steady-cache");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(proc_root.join("stat"), "btime 1700000000\n").unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"seats.census_ttl_s": 60, "seats.relaunch_drain_s": 600}"#,
        )
        .unwrap();

        for i in 0..6 {
            let seat = format!("steady-{i}");
            let pid = 50_000 + i;
            let born = 30_000 + i as u64;
            write_proc_pid(&proc_root, pid, born, Some(&seat));
            seed_seat(&root, &seat, pid, born, true);
        }
        // Filler PIDs so a single /proc walk dominates per-seat metadata reads cleanly.
        for i in 0..250 {
            write_proc_pid(&proc_root, 60_000 + i, 40_000 + i as u64, None);
        }

        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.proc_root = proc_root.clone();

        // Pass 1 populates the census cache once and records the initial held message.
        let r0 = thread_rchar();
        let _ = duty.queued_relaunches_as_kernel();
        let pass1 = thread_rchar().saturating_sub(r0);

        // Pass 2 within TTL must reuse the cached census instead of re-walking /proc for every queued seat.
        let r1 = thread_rchar();
        let _ = duty.queued_relaunches_as_kernel();
        let pass2 = thread_rchar().saturating_sub(r1);

        // When steady-0's PID actually ends inside the TTL, process_gone MUST still read a fresh census and fire.
        std::fs::remove_dir_all(proc_root.join("50000")).unwrap();
        let said = duty.queued_relaunches_as_kernel();
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            pass2 * 3 < pass1,
            "steady-state second pass must reuse census cache instead of re-walking /proc (pass1={pass1} B, pass2={pass2} B)"
        );
        assert!(
            said.iter().any(|l| l.contains("steady-0") && l.contains("its process ended and the start was refused:")),
            "ended PID must still trigger a fresh process_gone walk inside census TTL (not stale Live or Unknown): {said:?}"
        );
    }
}
