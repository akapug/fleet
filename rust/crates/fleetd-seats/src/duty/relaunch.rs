use super::*;

pub(super) const RELAUNCH_USAGE: &str = "usage: fleet seat relaunch <seat> [--now [WHY]] [--no-drain] [--force] [--session ID | --fresh] [--cwd DIR] [--first-turn TEXT | --no-first-turn] [--keep-rest] [--expect-pid PID] [--small-copy-over BYTES] [--dry-run] [--json]\n       fleet seat relaunch <seat> --call-off WHY [--asked-at TIME]";

#[allow(clippy::too_many_arguments)] // the seat, its record, its cwd, the session asked, the node, the turn words, dry, and timers
pub(super) fn build_relaunch_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, session: Option<&str>, node: Option<&str>, turn: &BTreeMap<&str, &str>, dry: bool, timers: bool) -> Result<crate::recipe::Start, String> {
    let is_claude = claude_harness(record);
    // A vendor CLI resumes only through its family's own flag; one that names none starts fresh, which a relaunch refuses.
    let resumes = if is_claude { session } else {
        let filled = catalog_record(duty, seat, record, None)?;
        session.filter(|_| crate::recipe::resume_port(&filled).and_then(|p| p.resume_argv).is_some())
    };
    let mut f = turn.clone();
    if let Some(s) = resumes { f.insert("--resume", s); }
    let (mut start, _) = build_start(duty, seat, record, cwd, StartReq { flags: &f, tail: &[], mode: StartMode::Relaunch, inherited: None, exec: false, dry, timers, helper: false, restores: false })?;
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
    /// across its before and after census (duty/noderelaunch.rs). `cut_due` is set when an ordinary node relaunch
    /// waited through the seat's helper door bounds (`seats.restart_helpers_wait_s` + `cut_s`).
    Held { cut_due: bool },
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
pub(super) const DEVIN_RESUME_MAX_NODES: &str = crate::seatmem::NODES_KEY;

/// How many bytes of a relaunched Claude Code seat's transcript tail [`stopped_timers`] reads for its session
/// timers (128 MiB). Claude Code writes a `session_cron_carry` at every compaction while it holds a job; the widest
/// gap between two in a lead's 1 GB transcript was 79 MiB, so the default reaches the newest one.
const RELAUNCH_TIMERS_TAIL_DEFAULT: u64 = 128 << 20;
/// The line a relaunch's first turn names its stopped session timers under ([`stopped_timers`]); empty names none.
pub const RELAUNCH_TIMERS_LINE_DEFAULT: &str = "This restart may have stopped these timers and watches of yours. Run CronList, then set again each CronCreate it does not list and each Monitor or background Bash you still need, with exactly this input:";

/// Past this many bytes the CronCreate lines stand in a file the first turn names, one JSON array a script can set in one
/// loop.
const RELAUNCH_TIMERS_INLINE_DEFAULT: u64 = 4000;

/// THE SESSION TIMERS A RELAUNCH STOPS, named in its first turn.
pub(super) fn stopped_timers(record: &Map<String, Value>, session: &str, spill: Option<(&Path, bool)>) -> Option<String> {
    stopped_timers_with_bound(record, session, RELAUNCH_TIMERS_TAIL_DEFAULT, spill)
}

/// The seat's own transcript's last `bound` bytes as timer records, and whether they show every armed timer: a cut tail
/// with no carry listing a one-shot may miss one armed before it, since the exit's carry lists none.
fn timer_tail(record: &Map<String, Value>, session: &str, bound: u64) -> Result<(Vec<(i64, Value)>, bool), String> {
    let path = ["config_home", "launched_home"].iter()
        .filter_map(|k| record.get(*k).and_then(Value::as_str).filter(|h| !h.is_empty()))
        .find_map(|home| crate::facts::newest_transcript(home, session))
        .ok_or("no transcript of its session was found")?;
    let hist = timer_records(&path, bound).map_err(|err| format!("its transcript did not read: {err}"))?;
    let covered = std::fs::metadata(&path).is_ok_and(|m| m.len() <= bound) || hist.iter().any(|(_, d)| d.pointer("/attachment/tasks").and_then(Value::as_array).is_some_and(|t| t.iter().any(|t| t.get("recurring") == Some(&Value::Bool(false)))));
    Ok((hist, covered))
}

/// Whether a projected transcript record is a scheduled-task fire notice (which can only end a one-shot, never arm one).
fn is_timer_fire(d: &Value) -> bool {
    matches!(
        (d.get("type").and_then(Value::as_str), d.get("subtype").and_then(Value::as_str)),
        (Some("system"), Some("scheduled_task_fire"))
    ) || (d.get("type").and_then(Value::as_str) == Some("user")
        && d.get("turnOrigin").and_then(Value::as_str) == Some("scheduled"))
}

/// The session timers a seat holds armed now, each with its next fire ([`super::OwnReads`]). Only a Claude Code
/// transcript names them; timers armed or carried before `record["started_at"]` were stopped when the prior process
/// exited, so only records at or after `started_at` (plus untimestamped fire notices) count.
pub(super) fn armed_now(record: &Map<String, Value>) -> Result<super::OwnTimers, String> {
    if !super::claude_harness(record) { return Err("its program keeps no timers fleet reads".into()); }
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("its record names no session")?;
    let (hist, covered) = timer_tail(record, session, RELAUNCH_TIMERS_TAIL_DEFAULT)?;
    let hist = match record.get("started_at").and_then(Value::as_f64).filter(|s| s.is_finite() && *s > 0.0) {
        Some(since) => {
            let since_ms = (since * 1000.0) as i64;
            hist.into_iter().filter(|(_, d)| {
                let at = crate::fold::epoch_ms(d.get("timestamp").and_then(Value::as_str));
                if at > 0 { at >= since_ms } else { is_timer_fire(d) }
            }).collect()
        }
        None => hist,
    };
    let now = UtcTimestamp::now().ok_or("the clock did not read")?.as_unix_f64();
    let armed = crate::fold::armed_timers(&hist, (now * 1000.0) as i64).into_iter()
        .map(|t| { let next = (!t.missed).then(|| crate::fold::next_fire(&t.cron, now as i64)).flatten(); (t, next) })
        .collect();
    Ok(super::OwnTimers { armed, covered })
}

// writes: fleet's own
pub(super) fn stopped_timers_with_bound(record: &Map<String, Value>, session: &str, bound: u64, spill: Option<(&Path, bool)>) -> Option<String> {
    let head = RELAUNCH_TIMERS_LINE_DEFAULT.trim();
    if bound == 0 || head.is_empty() || session.is_empty() { return None; }
    let (hist, covered) = timer_tail(record, session, bound).ok()?; // fail-open-allow: a transcript that does not read names no timer, as before
    let now_ms = UtcTimestamp::now().map_or(0, |t| (t.as_unix_f64() * 1000.0) as i64);
    let timers = crate::fold::armed_timers(&hist, now_ms);
    let calls = |missed: bool| timers.iter().filter(|t| t.missed == missed)
        .map(|t| json!({"cron": t.cron, "prompt": t.prompt, "recurring": t.recurring})).collect::<Vec<_>>();
    let lines = |missed: bool| calls(missed).iter().map(|c| format!("\n- CronCreate {c}")).collect::<String>();
    let mut said = Vec::new();
    // A record with no start time (a seat adopted by hand) is read back one day, as its restart door does.
    let since = record.get("started_at").and_then(Value::as_f64).unwrap_or(now_ms as f64 / 1000.0 - 86_400.0);
    let watches = running_watches(&hist, since, now_ms);
    let (mut timed, missed) = (lines(false), lines(true));
    let inline = RELAUNCH_TIMERS_INLINE_DEFAULT;
    if let Some((file, dry)) = spill.filter(|_| inline > 0 && timed.len() as u64 > inline) {
        let held = calls(false);
        // A file that does not write keeps the lines in the turn.
        if dry || crate::wake::write_atomic_json(file, &Value::Array(held.clone())).is_ok() {
            timed = format!("\n- CronCreate, {} timers: their exact inputs are one JSON array in {}. Read it and call CronCreate with each element.", held.len(), file.display());
        }
    }
    let armed = timed + &watches;
    if !armed.is_empty() { said.push(format!("{head}{armed}")); }
    if !missed.is_empty() { said.push(format!("MISSED: the time of each one-shot below passed during this restart, so it will not fire. Do what it says now:{missed}")); }
    if !covered { said.push(format!("Session timers: older timers may exist than the last {bound} bytes of your transcript show; your exit stopped every one. Check your own notes against CronList.")); }
    (!said.is_empty()).then(|| said.join("\n"))
}

/// The Monitors and background Bash commands the process started at `since` (Unix seconds) still ran at `now_ms`, one
/// line each with the call that sets it again. One ended by itself (a `completed` or `failed` notification), by a
/// TaskStop or by its Monitor timeout is not named, nor is the seat's own waiter, which its first turn arms anyway. A
/// `stopped` or `killed` notice ends nothing: the end of the process writes those. An earlier process's are passed over.
fn running_watches(hist: &[(i64, Value)], since: f64, now_ms: i64) -> String {
    let mut asked: BTreeMap<&str, (&str, &Value)> = BTreeMap::new();
    let mut running: Vec<(&str, String)> = Vec::new();
    for (_, d) in hist {
        if let Some(said) = notification(d) {
            if ["<status>completed</status>", "<status>failed</status>"].iter().any(|s| said.contains(s)) {
                running.retain(|(id, _)| !said.contains(&format!("<task-id>{id}</task-id>")));
            }
            continue;
        }
        let at = crate::fold::epoch_ms(d.get("timestamp").and_then(Value::as_str)) as f64 / 1000.0;
        for block in d.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
            let word = |k: &str| block.get(k).and_then(Value::as_str);
            if let (Some("tool_use"), Some(id), Some(name), Some(input)) = (word("type"), word("id"), word("name"), block.get("input")) {
                if watch_call(name, input) { asked.insert(id, (name, input)); }
                continue;
            }
            let Some((name, input)) = word("tool_use_id").and_then(|id| asked.remove(id)) else { continue };
            if block.get("is_error") == Some(&Value::Bool(true)) { continue; }
            if name == "TaskStop" {
                let gone = input.get("task_id").or_else(|| input.get("shell_id")).and_then(Value::as_str);
                running.retain(|(id, _)| Some(*id) != gone);
                continue;
            }
            let result = |k: &str| d.get("toolUseResult").and_then(|r| r.get(k));
            let Some(task) = result(if name == "Monitor" { "taskId" } else { "backgroundTaskId" }).and_then(Value::as_str) else { continue };
            if at < since { continue; }
            let expired = name == "Monitor" && result("persistent") != Some(&Value::Bool(true)) && input.get("persistent") != Some(&Value::Bool(true))
                && result("timeoutMs").and_then(Value::as_f64).is_some_and(|ms| at * 1000.0 + ms <= now_ms as f64);
            let waiter = input.get("command").and_then(Value::as_str).is_some_and(|c| crate::foldswitch::WAITER_WORDS.iter().any(|w| c.contains(w)));
            if !expired && !waiter { running.push((task, format!("\n- {name} {input}"))); }
        }
    }
    running.into_iter().map(|(_, line)| line).collect()
}

/// Whether a call starts or stops a watch [`running_watches`] reads.
fn watch_call(name: &str, input: &Value) -> bool {
    matches!(name, "Monitor" | "TaskStop") || (name == "Bash" && input.get("run_in_background") == Some(&Value::Bool(true)))
}

/// The words of a record that is a task notification of Claude Code's own.
fn notification(d: &Value) -> Option<&str> {
    ["/message/content", "/attachment/prompt", "/content"].iter()
        .filter_map(|at| d.pointer(at).and_then(Value::as_str))
        .find(|said| said.starts_with("<task-notification>"))
}

const WATCH_MARKS: [&str; 4] = ["\"Monitor\"", "run_in_background", "TaskStop", "<task-notification>"];
const TIMER_CACHE_CAP: usize = 32;
const TIMER_CACHE_MAX_BYTES: usize = 16 << 20;
const TIMER_PENDING_CAP: usize = 256;
const TIMER_MARKS: [&str; 5] = ["session_cron_carry", "CronCreate", "CronDelete", "scheduled_task_fire", "scheduledTaskId"];

struct CachedTimerRow {
    offset: u64,
    line_no: i64,
    bytes: usize,
    value: Value,
}

impl CachedTimerRow {
    fn new(offset: u64, line_no: i64, value: Value) -> Self {
        let bytes = usize::try_from(fleetd_infra::heap::bytes_of(&value))
            .unwrap_or(usize::MAX)
            .saturating_add(std::mem::size_of::<Self>());
        Self { offset, line_no, bytes, value }
    }
}

struct CachedTimerScan {
    #[cfg(unix)]
    file_id: (u64, u64),
    start_offset: u64,
    read_to: u64,
    next_line_no: i64,
    pending: Vec<(String, bool)>,
    records: Vec<CachedTimerRow>,
    rows_bytes: usize,
    tick: u64,
}

impl CachedTimerScan {
    fn push_row(&mut self, row: CachedTimerRow) {
        self.rows_bytes = self.rows_bytes.saturating_add(row.bytes);
        self.records.push(row);
    }

    fn prune_before(&mut self, keep_from: u64) {
        if keep_from <= self.start_offset {
            return;
        }
        let drop_n = self.records.partition_point(|r| r.offset < keep_from);
        if drop_n > 0 {
            let mut dropped = 0usize;
            for r in self.records.drain(..drop_n) {
                dropped = dropped.saturating_add(r.bytes);
            }
            self.rows_bytes = self.rows_bytes.saturating_sub(dropped);
            if self.records.capacity() > self.records.len().saturating_mul(2).max(64) {
                self.records.shrink_to_fit();
            }
        }
        self.start_offset = keep_from;
    }

    fn heap_bytes(&self, key: &Path) -> usize {
        let vec_slack = self
            .records
            .capacity()
            .saturating_sub(self.records.len())
            .saturating_mul(std::mem::size_of::<CachedTimerRow>());
        let pend_b: usize = self
            .pending
            .capacity()
            .saturating_mul(std::mem::size_of::<(String, bool)>())
            .saturating_add(self.pending.iter().map(|(s, _)| s.capacity()).sum::<usize>());
        self.rows_bytes
            .saturating_add(vec_slack)
            .saturating_add(pend_b)
            .saturating_add(key.as_os_str().len())
            .saturating_add(std::mem::size_of::<PathBuf>())
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(64)
    }

    fn collect_from(&self, window_start: u64) -> Vec<(i64, Value)> {
        let first = self.records.partition_point(|r| r.offset < window_start);
        self.records[first..]
            .iter()
            .map(|r| (r.line_no, r.value.clone()))
            .collect()
    }
}

#[derive(Default)]
struct TimerCache {
    tick: u64,
    entries: BTreeMap<PathBuf, CachedTimerScan>,
}

impl TimerCache {
    fn total_bytes(&self) -> usize {
        self.entries
            .iter()
            .fold(0usize, |acc, (k, e)| acc.saturating_add(e.heap_bytes(k)))
    }

    fn evict_over_budget(&mut self, protect: Option<&Path>) {
        while self.entries.len() > TIMER_CACHE_CAP || self.total_bytes() > TIMER_CACHE_MAX_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(k, _)| protect.is_none_or(|p| k.as_path() != p))
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn timer_records_cache() -> &'static std::sync::Mutex<TimerCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<TimerCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(TimerCache::default())
    })
}

fn pick_fields(obj: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for &k in keys {
        if let Some(v) = obj.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    out
}

fn compact_terminal_notification(said: &str) -> Option<String> {
    let status = if said.contains("<status>completed</status>") {
        "<status>completed</status>"
    } else if said.contains("<status>failed</status>") {
        "<status>failed</status>"
    } else {
        return None;
    };
    let mut compact = String::from("<task-notification>");
    let mut rest = said;
    let mut found_id = false;
    while let Some(open) = rest.find("<task-id>") {
        let after_open = &rest[open + "<task-id>".len()..];
        let Some(close) = after_open.find("</task-id>") else {
            break;
        };
        compact.push_str("<task-id>");
        compact.push_str(&after_open[..close]);
        compact.push_str("</task-id>");
        found_id = true;
        rest = &after_open[close + "</task-id>".len()..];
    }
    if !found_id {
        return None;
    }
    compact.push_str(status);
    compact.push_str("</task-notification>");
    Some(compact)
}

fn push_pending(pending: &mut Vec<(String, bool)>, id: &str, is_cron_create: bool) {
    if pending.iter().any(|(p, _)| p == id) {
        return;
    }
    if pending.len() >= TIMER_PENDING_CAP {
        pending.remove(0);
    }
    pending.push((id.to_owned(), is_cron_create));
}

fn classify_timer_line(text: &str, pending: &mut Vec<(String, bool)>) -> Option<Value> {
    let mark = TIMER_MARKS.iter().any(|m| text.contains(m));
    let answer = !pending.is_empty()
        && text.contains("\"tool_use_id\"")
        && pending.iter().any(|(id, _)| text.contains(id.as_str()));
    if !mark && !answer && !WATCH_MARKS.iter().any(|m| text.contains(m)) {
        return None;
    }
    let v = serde_json::from_str::<Value>(text).ok()?;
    let mut out = Map::new();
    let mut need_timestamp = false;

    if let Some(said) = notification(&v) {
        if let Some(compact) = compact_terminal_notification(said) {
            out.insert("content".into(), Value::String(compact));
        }
    }

    if v.get("type").and_then(Value::as_str) == Some("attachment") {
        if let Some(att) = v.get("attachment").and_then(Value::as_object) {
            if att.get("type").and_then(Value::as_str) == Some("session_cron_carry") {
                if let Some(tasks) = att.get("tasks").and_then(Value::as_array) {
                    let proj_tasks: Vec<Value> = tasks
                        .iter()
                        .filter_map(|t| {
                            t.as_object().map(|o| {
                                Value::Object(pick_fields(
                                    o,
                                    &["id", "cron", "prompt", "recurring", "durable", "createdAt", "maxAgeMs"],
                                ))
                            })
                        })
                        .collect();
                    let mut proj_att = Map::new();
                    proj_att.insert("type".into(), Value::String("session_cron_carry".into()));
                    proj_att.insert("tasks".into(), Value::Array(proj_tasks));
                    out.insert("type".into(), Value::String("attachment".into()));
                    out.insert("attachment".into(), Value::Object(proj_att));
                    need_timestamp = true;
                }
            }
        }
    }

    match (v.get("type").and_then(Value::as_str), v.get("subtype").and_then(Value::as_str)) {
        (Some("system"), Some("scheduled_task_fire")) => {
            if let Some(tid) = v.get("taskId").and_then(Value::as_str) {
                out.insert("type".into(), Value::String("system".into()));
                out.insert("subtype".into(), Value::String("scheduled_task_fire".into()));
                out.insert("taskId".into(), Value::String(tid.to_owned()));
                need_timestamp = true;
            }
        }
        (Some("user"), _) if v.get("turnOrigin").and_then(Value::as_str) == Some("scheduled") => {
            if let Some(tid) = v.get("scheduledTaskId").and_then(Value::as_str) {
                out.insert("type".into(), Value::String("user".into()));
                out.insert("turnOrigin".into(), Value::String("scheduled".into()));
                out.insert("scheduledTaskId".into(), Value::String(tid.to_owned()));
                need_timestamp = true;
            }
        }
        _ => {}
    }

    let mut kept_blocks: Vec<Value> = Vec::new();
    let mut matched_result = false;
    let has_tur_id = v.pointer("/toolUseResult/id").and_then(Value::as_str).is_some();
    for block in v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
        let word = |k: &str| block.get(k).and_then(Value::as_str);
        match (word("type"), word("name")) {
            (Some("tool_use"), Some(name)) => {
                let is_timer = matches!(name, "CronCreate" | "CronDelete");
                let is_watch = !is_timer && block.get("input").is_some_and(|i| watch_call(name, i));
                if is_timer || is_watch {
                    if let (Some(id), Some(input)) = (word("id").filter(|id| !id.is_empty()), block.get("input")) {
                        push_pending(pending, id, name == "CronCreate");
                        let proj_input = if is_timer {
                            match input.as_object() {
                                Some(o) => Value::Object(pick_fields(o, &["id", "cron", "prompt", "recurring", "durable"])),
                                None => input.clone(),
                            }
                        } else {
                            input.clone()
                        };
                        let mut blk = Map::new();
                        blk.insert("type".into(), Value::String("tool_use".into()));
                        blk.insert("id".into(), Value::String(id.to_owned()));
                        blk.insert("name".into(), Value::String(name.to_owned()));
                        blk.insert("input".into(), proj_input);
                        kept_blocks.push(Value::Object(blk));
                    }
                }
            }
            (Some("tool_result"), _) => {
                if let Some(id) = word("tool_use_id") {
                    if let Some(pos) = pending.iter().position(|(p, _)| p == id) {
                        let (_, is_cron_create) = pending.remove(pos);
                        let is_error = block.get("is_error") == Some(&Value::Bool(true));
                        let mut blk = Map::new();
                        blk.insert("type".into(), Value::String("tool_result".into()));
                        blk.insert("tool_use_id".into(), Value::String(id.to_owned()));
                        if is_error {
                            blk.insert("is_error".into(), Value::Bool(true));
                        } else if is_cron_create && !has_tur_id {
                            if let Some(jid) = block
                                .get("content")
                                .and_then(|c| crate::fold::scheduled_job_id(&crate::fold::text_of(c)))
                            {
                                blk.insert("content".into(), Value::String(format!("Created job {jid}")));
                            }
                        }
                        kept_blocks.push(Value::Object(blk));
                        matched_result = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !kept_blocks.is_empty() {
        let mut msg = Map::new();
        msg.insert("content".into(), Value::Array(kept_blocks));
        out.insert("message".into(), Value::Object(msg));
        need_timestamp = true;
        if matched_result {
            if let Some(tur) = v.get("toolUseResult").and_then(Value::as_object) {
                let proj_tur = pick_fields(
                    tur,
                    &["id", "durable", "recurring", "maxAgeMs", "taskId", "backgroundTaskId", "persistent", "timeoutMs"],
                );
                if !proj_tur.is_empty() {
                    out.insert("toolUseResult".into(), Value::Object(proj_tur));
                }
            }
        }
    }

    if need_timestamp {
        if let Some(ts) = v.get("timestamp").and_then(Value::as_str) {
            out.insert("timestamp".into(), Value::String(ts.to_owned()));
        }
    }

    (!out.is_empty()).then_some(Value::Object(out))
}

/// The records of the last `bound` bytes of `path` that can arm, end, fire or carry a session timer or a watch, in order:
/// a line that names a timer tool, a carry or a fire, a watch call or a terminal task notification, and the line that
/// answers such a call (it names that call's id).
/// Every other line is passed over undecoded; kept records are projected to the minimal fields `armed_timers` and
/// `running_watches` read; a cut first line and a torn last one are skipped.
///
/// Warm calls on an append-only transcript reuse the bounded `TIMER_RECORDS_CACHE` and scan only newly appended delta
/// bytes instead of re-reading up to `128 MiB` per relaunch attempt, resetting cleanly on truncation, inode swap, or a
/// wider requested window while always checking `open_own` first.
pub(super) fn timer_records(path: &Path, bound: u64) -> std::io::Result<Vec<(i64, Value)>> {
    use std::io::{BufRead, Read, Seek, SeekFrom};
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    // The transcript's final component, never a link it names, and never a FIFO swapped in (no hang).
    let mut file = fleetd_infra::transcript::open_own(path)?;
    let meta = file.metadata()?;
    let len = meta.len();
    #[cfg(unix)]
    let file_id = (meta.dev(), meta.ino());
    let window_start = len.saturating_sub(bound);
    let keep_from = len.saturating_sub(bound.max(RELAUNCH_TIMERS_TAIL_DEFAULT));

    for attempt in 0..2 {
        let incremental = if attempt == 0 {
            let mut cache = timer_records_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            let hit = cache.entries.get_mut(path).and_then(|entry| {
                #[cfg(unix)]
                let same_file = entry.file_id == file_id;
                #[cfg(not(unix))]
                let same_file = true;
                if same_file && len >= entry.read_to && entry.start_offset <= window_start {
                    entry.tick = tick;
                    if len == entry.read_to {
                        return Some(Ok(entry.collect_from(window_start)));
                    }
                    return Some(Err((entry.start_offset, entry.read_to, entry.next_line_no, entry.pending.clone())));
                }
                None
            });
            match hit {
                Some(Ok(out)) => return Ok(out),
                Some(Err(cursor)) => Some(cursor),
                None => None,
            }
        } else {
            None
        };

        let is_incremental = incremental.is_some();
        let (start_offset, mut read_to, mut next_line_no, mut pending) = match incremental {
            Some(c) => c,
            None => (window_start, window_start, 0i64, Vec::new()),
        };
        let orig_read_to = read_to;
        let mut pos = read_to;
        let to_read = len.saturating_sub(pos);
        let mut new_rows: Vec<CachedTimerRow> = Vec::new();
        let mut trailing_out: Vec<(i64, Value)> = Vec::new();

        if to_read > 0 {
            file.seek(SeekFrom::Start(pos))?;
            let mut reader = std::io::BufReader::new(file.by_ref().take(to_read));
            let mut line = Vec::new();
            if pos > 0 && next_line_no == 0 && pos == start_offset {
                let cut = reader.read_until(b'\n', &mut line)?;
                pos += cut as u64;
                read_to = pos;
            }
            loop {
                line.clear();
                let got = reader.read_until(b'\n', &mut line)?;
                if got == 0 {
                    break;
                }
                let line_offset = pos;
                pos += got as u64;
                let complete = line.ends_with(b"\n");
                let line_no = next_line_no + 1;
                if complete {
                    next_line_no = line_no;
                    read_to = pos;
                    if let Ok(text) = std::str::from_utf8(&line) {
                        if let Some(v) = classify_timer_line(text, &mut pending) {
                            new_rows.push(CachedTimerRow::new(line_offset, line_no, v));
                        }
                    }
                } else if let Ok(text) = std::str::from_utf8(&line) {
                    let mut tmp_pending = pending.clone();
                    if let Some(v) = classify_timer_line(text, &mut tmp_pending) {
                        trailing_out.push((line_no, v));
                    }
                }
            }
        }

        let mut cache = timer_records_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if is_incremental {
            if let Some(entry) = cache.entries.get_mut(path) {
                #[cfg(unix)]
                let same_file = entry.file_id == file_id;
                #[cfg(not(unix))]
                let same_file = true;
                if same_file && entry.start_offset == start_offset && entry.read_to == orig_read_to {
                    for row in new_rows {
                        entry.push_row(row);
                    }
                    entry.read_to = read_to;
                    entry.next_line_no = next_line_no;
                    entry.pending = pending;
                    entry.tick = tick;
                    entry.prune_before(keep_from);
                    let mut out = entry.collect_from(window_start);
                    out.extend(trailing_out);
                    if entry.heap_bytes(path) > TIMER_CACHE_MAX_BYTES {
                        cache.entries.remove(path);
                    } else {
                        cache.evict_over_budget(Some(path));
                    }
                    return Ok(out);
                }
                if same_file && entry.read_to >= read_to && entry.start_offset <= window_start {
                    entry.tick = tick;
                    let mut out = entry.collect_from(window_start);
                    if entry.read_to == read_to {
                        out.extend(trailing_out);
                    }
                    return Ok(out);
                }
            }
            // Rare: entry was evicted or replaced while scanning delta; retry cold on attempt 1.
            continue;
        }

        let mut scan = CachedTimerScan {
            #[cfg(unix)]
            file_id,
            start_offset,
            read_to,
            next_line_no,
            pending,
            records: Vec::with_capacity(new_rows.len()),
            rows_bytes: 0,
            tick,
        };
        for row in new_rows {
            scan.push_row(row);
        }
        scan.prune_before(keep_from);
        let mut out = scan.collect_from(window_start);
        out.extend(trailing_out);
        if scan.heap_bytes(path) <= TIMER_CACHE_MAX_BYTES {
            cache.entries.insert(path.to_path_buf(), scan);
            cache.evict_over_budget(Some(path));
        } else {
            cache.entries.remove(path);
        }
        return Ok(out);
    }

    unreachable!("second attempt always performs a cold scan and returns")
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
    let mut first = None;
    let mut said = relaunch_asked(duty, call, rest, answer, asked, &mut first);
    // What holds a resting or down seat is a dry run's first line, over its plan or over whatever else refuses it.
    if let Some(why) = first {
        if said.rc == 0 { said.lines.insert(0, why) } else { said.notes.insert(0, why) }
    }
    said
}

/// [`relaunch_with`]'s work. `first`: what a dry run's answer must open with.
// writes: fleet's own
fn relaunch_asked(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], answer: RelaunchAnswer, asked: Asked, first: &mut Option<String>) -> CliAnswer {
    if asks_help(rest) { return CliAnswer::refuse(2, RELAUNCH_USAGE.into()); }
    if rest.get(1).is_some_and(|w| w == "--call-off") { return call_off(duty, call, rest); }
    // The one grammar a lost intent is also judged by (crate::wake::relaunch::valid_relaunch_args).
    let (words, flags, bools) = match crate::wake::relaunch::parse_args(rest) {
        Ok(a) => a, Err(Some(o)) => return CliAnswer::refuse(2, format!("fleet seat relaunch: {o} is not a flag it takes")), Err(None) => return CliAnswer::refuse(2, RELAUNCH_USAGE.into()),
    };
    let now_mode = bools.contains("--now");
    if words.is_empty() || words.len() > if now_mode { 2 } else { 1 } { return CliAnswer::refuse(2, RELAUNCH_USAGE.into()); }
    let seat = words[0];
    let expect = match expect_pid(&flags) { Ok(pid) => pid, Err(refused) => return refused };
    if let Some(word) = flags.get(super::restart_copy::OVER_FLAG).filter(|w| w.parse::<u64>().is_err()) {
        return CliAnswer::refuse(2, format!("fleet seat relaunch: --small-copy-over wants a size in bytes, not {word:?}"));
    }
    // --fresh: the seat's own start with no resume ([`fresh_start`]); --session names one to resume, so both is no ask.
    let fresh = bools.contains("--fresh");
    if fresh && flags.contains_key("--session") {
        return CliAnswer::refuse(2, "fleet seat relaunch: --fresh starts with no session to resume and --session names one; ask one of them; nothing was queued".into());
    }
    if let Some(why) = crate::record::standing_owner_name_refusal(&duty.global_dir, seat) { return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}. Nothing was queued")); }
    let mut record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat relaunch: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat relaunch: the register did not read: {err}")),
    };
    if let Some(why) = super::start::elsewhere(duty, seat) { return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {why}. Nothing was queued")); }
    if let Some(mark) = crate::record::test_mark(&record) {
        if mark.until <= crate::record::now_epoch() {
            let ended = crate::record::epoch_ts(mark.until).unwrap_or_else(|| mark.until.to_string());
            return CliAnswer::refuse(1, format!("fleet seat relaunch: REFUSED - {seat}'s test ended at {ended}; a test seat does not start past its end. `fleet seat start {seat} --test --test-until T` runs it as a test again; `fleet seat set {seat} --test none --because WHY` takes the mark off an agent that stays. Nothing was queued"));
        }
    }
    let beyond = Beyond {
        cwd: flags.get("--cwd").filter(|cwd| !cwd.is_empty() && record.get("worktree").and_then(Value::as_str) != Some(**cwd)).map(PathBuf::from),
        session: flags.get("--session").copied(),
        more: (bools.contains("--node-local") || super::noderelaunch::WIRE.iter().any(|word| flags.contains_key(word))).then_some("a word of the wire between two computers"),
    };
    if let Err(ans) = require_act(duty, call, "fleet seat relaunch", "relaunch", seat, &record, &beyond) { return ans; }
    if let Err(why) = isolated_seat_refusal(duty, seat, "fleet seat relaunch") { return CliAnswer::refuse(1, why); }
    if let Err(why) = paid_start_refusal(duty, &record, "fleet seat relaunch") { return CliAnswer::refuse(1, why); }
    // An ask whose stop is done was let past before that stop: its seat is never left down by the same question.
    let queued_by = (call.caller_text("name") == Some(crate::waketick::SENDER)).then(|| crate::relaunchqueue::read(&duty.state_root.join("seats"), seat)).flatten()
        .and_then(|doc| doc.get("by").and_then(Value::as_str).filter(|by| is_the_owner(duty, by)).map(str::to_owned));
    let asker = match StartAsker::of(duty, call) {
        // The waker fires the owner's own ask in its own name.
        StartAsker::Restore if queued_by.is_some() => StartAsker::Owner(queued_by.as_deref().unwrap_or_default()),
        StartAsker::Fresh if matches!(asked, Asked::Ended | Asked::Moved) => StartAsker::Restore,
        StartAsker::Fresh => StartAsker::Relaunch,
        asker => asker,
    };
    if let Err(why) = account_at_start(duty, seat, &mut record, "fleet seat relaunch", asker, bools.contains("--dry-run")) { return CliAnswer::refuse(1, why); }
    if bools.contains("--node-local") { return super::noderelaunch::receive(duty, call, seat, &words, &flags, &bools); }
    let held = if bools.contains("--dry-run") || matches!(asked, Asked::Held { .. } | Asked::Moved) { None } else {
        match duty.hold_start(seat, call.caller_text("name").unwrap_or("caller")) {
            Ok(held) => Some(held),
            Err(holder) => return CliAnswer::refuse(1, format!("fleet seat relaunch: refusing to relaunch {seat}: {}; nothing was typed, queued, stopped or started. Its outcome goes to {}", super::start::held_by(seat, &holder), duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display())),
        }
    };
    let keep = bools.contains("--keep-rest");
    if keep && now_mode {
        return CliAnswer::refuse(2, "fleet seat relaunch: --keep-rest relaunches at the seat's turn end and --now interrupts it; nothing was queued".into());
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rested = crate::wake::read::rest_record(&duty.global_dir, seat);
    let held_off = crate::wake::policy::marked_down(&record, seat)
        .or_else(|| crate::wake::policy::standing_rest(&rested, seat, now, keep, &crate::wake::rest::owner_names(&duty.global_dir)))
        .map(|why| format!("fleet seat relaunch: refusing to relaunch {seat}: {why}; nothing was queued"));
    if let Some(why) = held_off.as_ref().filter(|_| !bools.contains("--dry-run")) { return CliAnswer::refuse(1, why.clone()); }
    // A --json plan says it in its own `waits`.
    if !bools.contains("--json") { first.clone_from(&held_off); }
    let kept_resting = keep && crate::wake::policy::at_rest(&rested, now);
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
    } else if let Some((sid, home)) = super::rehome::left_session(&record).filter(|(sid, _)| session == Some(sid.as_str())) {
        Some(format!("{seat}'s project has a Claude account of its own, so {seat} begins a new conversation there; session {sid} stays on {home}"))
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
    // Read here, off the census the session read above walked (one walk per ask:
    // relaunch_by_kernel_does_not_walk_census_a_second_time), so the start below knows whether it runs or is only queued.
    let (liveness, unknown) = duty.process_gone(seat, &record, &census);
    let dry = bools.contains("--dry-run");
    let fold = req_session.is_some_and(|s| record.get("session").and_then(Value::as_str) != Some(s));
    let mut drain = !now_mode && !bools.contains("--no-drain");
    // AN ASK THAT ONLY QUEUES READS NO TIMERS. A drain over a live Claude Code seat is queued below; the start the
    // queue fires is built then.
    let queues = drain && !dry && !fold && liveness == crate::wake::relaunch::ProcessGone::Live;
    let skip_timers = queues || (!dry && liveness == crate::wake::relaunch::ProcessGone::Unknown);
    let start = match build_relaunch_start(duty, seat, &record, &cwd, session, flags.get("--node").copied(), &turn, dry, !skip_timers) {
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
    let headless_host = record
        .get("pane_host")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| pane_host_setting(&duty.global_dir) == "headless", |h| h == "headless");
    let vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI);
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
    if now_mode && exit_text.is_none() && !headless_host && !dry {
        return CliAnswer::refuse(1, format!("fleet seat relaunch --now: {seat} runs {}, whose family names no exit text, so --now cannot end it from its prompt; nothing was typed, stopped or started. {}", record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, None)));
    }
    let gone = liveness == crate::wake::relaunch::ProcessGone::Gone;
    let pid_held = match expect {
        Some(pid) if !matches!(asked, Asked::Ended | Asked::Moved) => crate::relaunchstop::expect_held(seat, &record, &census, &duty.proc_root, pid),
        Some(pid) if !gone => Err(format!("the process {pid} that was asked about has ended, and {seat} is not proven to run nothing since")),
        _ => Ok(()),
    };
    let live = liveness == crate::wake::relaunch::ProcessGone::Live;
    let pending_move = (live && !fold && !flags.contains_key("--cwd"))
        .then(|| super::seatset::pending_to(&record).map(PathBuf::from))
        .flatten();
    // A drain types a Claude seat's exit from the queue, before the place walk below runs; every other stop asks it there.
    let look = start_would_refuse(duty, seat, &record, session, &start, pending_move.as_deref(), live.then(|| !fold && drain && claude_harness(&record)));
    if dry {
        let how = if now_mode && headless_host {
            "none (--now, headless): its headless pane's process is ended, and waited on (up to 60s)".to_owned()
        } else {
            drain_plan(now_mode, bools.contains("--no-drain"), fold, vendor, exit_text.as_deref())
        };
        // What would refuse the ask is said, never refused: a plan answers what it read.
        let waits = match (&pid_held, liveness) {
            _ if look.is_err() => look.err().map(|why| format!("the ask would be refused: {why}")),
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
                "waits": held_off.or(waits),
                "fab_jobs": {"state": "UNKNOWN", "jobs": [], "why": "a plan reads no fab jobs; use fab status"},
            }));
        }
        let line = start.line();
        let after = if held_off.is_some() { "after the rest ends, " } else { "" };
        let mut lines = vec![format!("fleet seat relaunch {seat} - {after}plan (nothing changed): {line}"), format!("  drain: {}", drain_text_or(&how, waits.as_deref())), first_turn_plan(&start)];
        if let Some(why) = &outgrown { lines.push(format!("  fresh: {why}")); }
        lines.extend(start.mode_said.as_ref().map(|said| format!("  {said}")));
        if let Some(note) = harness_note { lines.push(format!("  harness: {note}")); }
        return CliAnswer::out(0, lines);
    }
    if let Err(why) = pid_held { return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}; nothing was typed, queued, stopped or started")); }
    if let Err(why) = look {
        // A move asked between turns queues nothing ([`Asked::BetweenTurns`]).
        let kept = if live && !fold && matches!(asked, Asked::Now | Asked::Held { .. }) { hold_refused(duty, call, seat, &record, &census, rest, &why) } else { String::new() };
        tell_refused(duty, call, seat, &record, &why);
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}; nothing was typed, stopped or started{kept}"));
    }
    // Set where this relaunch may end the process only because its turn had ended: the stop asks that again.
    let mut turn_ended = asked == Asked::BetweenTurns && !gone;
    // Set when a seat's helper door has passed its wait+cut bounds (plain vendor drain or ordinary node relaunch) so
    // the stop may cut remaining helpers.
    let mut cut_due = matches!(asked, Asked::Held { cut_due: true });
    // A box that does not read ends a restart nobody asked for by name ([`crate::relaunchstop::Stop::Interrupt`]).
    let kept = duty.state_root.join("seats").join(format!("{seat}.relaunch.screen"));
    let keep = (!fleets_own(duty, call.caller_text("name").unwrap_or("caller"), seat)).then_some(kept.as_path());
    // A headless pane has closed stdin and takes no typed input (`Headless::send` refuses), so `--now` ends its
    // pane's process directly (`Stop::End`, with SIGTERM -> SIGKILL escalation and verified exit).
    let mut stop = if now_mode {
        if headless_host {
            Some(crate::relaunchstop::Stop::End)
        } else {
            exit_text.as_deref().map(|t| crate::relaunchstop::Stop::Interrupt { exit_text: t, keep })
        }
    } else if fold {
        None
    } else {
        Some(crate::relaunchstop::Stop::Close)
    };
    if liveness == crate::wake::relaunch::ProcessGone::Unknown {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {unknown}, so whether its old process still runs is UNKNOWN; a relaunch never starts a second process beside a live one, so nothing was typed, stopped or started"));
    }
    if asked == Asked::Moved && !gone {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} was stopped and its room moved, but a process of it reads live again, so nothing was typed, stopped or started"));
    }
    if stop.is_some() {
        match liveness {
            crate::wake::relaunch::ProcessGone::Live if drain && vendor => {
                let pids = seat_pids(duty, &record, &census, seat);
                let force = bools.contains("--force");
                let turn = between_turns(duty, seat).or_else(|why| if cli_turn_closed(duty, &record, &pids) { Ok(()) } else { Err(why) });
                match turn {
                    Err(why) => return queue_turn_end(duty, call, seat, &record, &census, rest, exit_text.as_deref(), &why, outgrown.is_some(), None, false),
                    Ok(()) => match if force { Ok(()) } else { crate::seatmem::processes_work(duty, &record, &pids) } {
                        Ok(()) => {
                            stop = Some(exit_text.as_deref().map_or(crate::relaunchstop::Stop::Close, |t| crate::relaunchstop::Stop::Interrupt { exit_text: t, keep }));
                            (drain, turn_ended) = (false, true);
                        }
                        Err(work_why) => {
                            let by = call.caller_text("name").unwrap_or("caller");
                            let mut version_held = None;
                            let mut held_why = work_why.clone();
                            let mut due = false;
                            if let Some(at) = door_of_with(duty, &record, None, Some(&census), Some(&pids)) {
                                let asked = crate::relaunchqueue::read(&at.records_dir, seat)
                                    .and_then(|q| q.get(crate::relaunchqueue::QUEUED_AT).and_then(Value::as_f64))
                                    .unwrap_or(at.now);
                                let ask = crate::helperdoor::Ask { by, work: None, at_once: force, drain: false };
                                let looked = open_door(duty, seat, &record, &at, ask, rest, asked, true).and_then(|opening| match opening {
                                    Opening::Opened => step_door(duty, seat, &pids, &at, true, at.knobs.for_exit(force)),
                                    Opening::Version(why) => { version_held = Some(why.clone()); Ok(crate::helperdoor::Step::Waits(why)) }
                                    Opening::Lead(why) => Ok(crate::helperdoor::Step::Waits(why)),
                                });
                                match looked {
                                    Ok(crate::helperdoor::Step::Due) if !vendor_unknown(&work_why) => due = true,
                                    Ok(crate::helperdoor::Step::Due) => {}
                                    Ok(crate::helperdoor::Step::Waits(until) | crate::helperdoor::Step::Unread(until)) => {
                                        held_why = format!("{work_why}; {until}");
                                    }
                                    Err(why) => {
                                        held_why = format!("{}: its restart door did not open ({why})", crate::relaunchqueue::UNKNOWN);
                                    }
                                }
                            }
                            if due {
                                stop = Some(exit_text.as_deref().map_or(crate::relaunchstop::Stop::Close, |t| crate::relaunchstop::Stop::Interrupt { exit_text: t, keep }));
                                (drain, turn_ended, cut_due) = (false, true, true);
                            } else {
                                return queue_turn_end(duty, call, seat, &record, &census, rest, exit_text.as_deref(), &held_why, outgrown.is_some(), version_held.as_deref(), true);
                            }
                        }
                    },
                }
            }
            crate::wake::relaunch::ProcessGone::Live if drain => return queue_relaunch(duty, call, seat, &record, &census, rest, exit_text.as_deref(), bools.contains("--force"), None),
            _ => {}
        }
    }
    if gone { drain = false; }
    let mut cuts = Vec::new();
    if stop.is_some() && liveness == crate::wake::relaunch::ProcessGone::Live {
        let by = call.caller_text("name").unwrap_or("caller");
        let unread_line = match past_unread(duty, seat, &record, by, now_mode) {
            Ok(line) => line,
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}")),
        };
        // The owner passes inside `helpers_at_end`; `--force`, a due helper door (plain vendor drain), and the wall
        // switch (`helperdoor::WALL_SWITCH`, covering Claude `--now` and Gemini wall `--no-drain` moves) pass at once.
        let forced = bools.contains("--force") || cut_due || by == crate::helperdoor::WALL_SWITCH;
        let on = format!("fleet seat relaunch {} --force", crate::recipe::join(rest));
        cuts = match super::lifecycle::helpers_at_end(duty, call, seat, &record, "relaunch", forced, &on) {
            Ok(cuts) => cuts,
            Err(refused) => return CliAnswer::refuse(1, refused),
        };
        if let Some(line) = unread_line {
            crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &line);
        }
    }
    let defer_trust = pending_move.is_some();
    let prep = HomePrep { label: "fleet seat relaunch", seat, record: &record, cwd: &cwd, start: &start, mode: StartMode::Relaunch, no_install: false, model: None, lock_wait: crate::home::CLAUDE_LOCK_WAIT.min(call.left()), left: call.left(), moving_to: pending_move.as_deref(), ask: false };
    if let Err(refused) = prepare_home(duty, prep) { return CliAnswer::refuse(1, refused); }
    let records_dir = duty.state_root.join("seats");
    let intent_path = crate::wake::relaunch::write_intent(&records_dir, seat, rest, call.caller_text("name").unwrap_or("caller"), now_mode, &crate::wake::relaunch::current_resident(&duty.proc_root)).ok();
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
        seat: seat.to_owned(), record, census, start, host_start, stop: stop.as_ref().map(StopHow::of), liveness, now_mode, turn_ended, cut_due, gone, drain,
        req_session: req_session.map(str::to_owned), session: session.map(str::to_owned), intent_path,
        args: rest.to_vec(), by: call.caller_text("name").unwrap_or("caller").to_owned(), moved, defer_trust, cuts,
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

/// What the start of this relaunch would refuse, asked with nothing written: the start's own preparation
/// ([`super::start::prepare_home`], asked), then its carry. `running`: the agent runs; true in it asks the pane host for
/// the new pane's place too (used when a drain will type `/exit` before the place walk runs).
fn start_would_refuse(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: Option<&str>, start: &crate::recipe::Start, pending_move: Option<&Path>, running: Option<bool>) -> Result<(), String> {
    super::start::prepare_home(duty, super::start::HomePrep { label: "the start", seat, record, cwd: Path::new(&start.cwd), start, mode: StartMode::Relaunch,
        no_install: false, model: None, lock_wait: std::time::Duration::ZERO, left: std::time::Duration::ZERO, moving_to: pending_move, ask: true })?;
    if let Some(cwd) = pending_move.map_or(Some(Path::new(&start.cwd)), |to| to.is_dir().then_some(to)).filter(|_| running.is_some()) {
        match duty.start_trust_refusal(seat, record, cwd) {
            Ok(None) => {}
            Ok(Some(why)) => return Err(format!("the start: REFUSED - its folder trust: {why}")),
            Err(err) => return Err(format!("the start: REFUSED - its folder trust: {err}")),
        }
    }
    if let (Some(sid), Some(from), Some(home)) = (session, record.get("rehomed_from").and_then(Value::as_str), record.get("config_home").and_then(Value::as_str)) {
        super::rehome::carry_would_in(Some(&duty.global_dir), record, Some(from), Path::new(home), sid).map_err(|why| format!("{seat}'s session cannot reach its new home{why}"))?;
    }
    if running == Some(true) {
        let host = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch")?;
        placed(host.as_ref(), seat, record, start, true).map_err(|err| format!("{seat}'s pane host cannot place a new pane ({err})"))?;
    }
    Ok(())
}

/// Strip `--now` (and its optional second positional reason, converting it to `--why` when `--why` is absent) so a refused
/// ask queued for the next turn end never interrupts a live turn or cuts running helpers when the refusal clears.
fn without_now(args: &[String]) -> Vec<String> {
    let Ok((words, flags, bools)) = crate::wake::relaunch::parse_args(args) else {
        return args.iter().filter(|a| a.as_str() != "--now").cloned().collect();
    };
    if !bools.contains("--now") {
        return args.to_vec();
    }
    let mut out = Vec::new();
    let now_why = words.get(1).copied();
    let has_why = flags.contains_key("--why");
    let mut pos_seen = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let w = args[i].as_str();
        if w == "--now" {
            i += 1;
            continue;
        }
        if flags.contains_key(w) && i + 1 < args.len() {
            out.push(args[i].clone());
            out.push(args[i + 1].clone());
            i += 2;
            continue;
        }
        if !w.starts_with("--") {
            pos_seen += 1;
            if pos_seen == 2 && now_why == Some(w) {
                if !has_why {
                    out.push("--why".to_owned());
                    out.push(args[i].clone());
                }
                i += 1;
                continue;
            }
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn refused_turn_edge(duty: &SeatsDuty, record: &Map<String, Value>, now: f64) -> Option<f64> {
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    crate::gather::last_edge(&duty.global_dir, session, now).0
}

/// A refused ask over a running seat stays queued with its reason and nothing typed (crate::relaunchqueue `turn_end`): the
/// seat waker asks it again at a new turn end (or after 600 s when hooks date no edges), never spinning
/// on every idle tick, never stalling helper offers (`TAKEN_BACK`), and never carrying `--now` into a turn-end retry.
fn hold_refused(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], why: &str) -> String {
    use crate::relaunchqueue as q;
    let records_dir = duty.state_root.join("seats");
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let edge = refused_turn_edge(duty, record, now);
    let existing = q::read(&records_dir, seat);
    if existing.as_ref().and_then(|d| d.get(q::REFUSED_WHY)).and_then(Value::as_str) != Some(why) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused, and asked again at its next turn end: {why}"));
    }
    if let Some(mut doc) = existing {
        doc.insert("held".into(), json!(why));
        doc.insert(q::REFUSED_WHY.into(), json!(why));
        doc.insert(q::REFUSED_AT.into(), json!(now));
        doc.entry(q::TAKEN_BACK).or_insert_with(|| json!(now));
        if let Some(e) = edge {
            doc.insert(q::REFUSED_EDGE.into(), json!(e));
        }
        let _ = q::write(&records_dir, seat, &doc);
        return "; the relaunch already queued stays".to_owned();
    }
    let pane = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch")
        .and_then(|host| crate::relaunchstop::custody_pane(host.as_ref(), seat, record, census, &duty.proc_root, "fleet seat relaunch"));
    let (handle, pids) = match pane { Ok(found) => found, Err(unread) => return format!("; it was not queued ({unread})") };
    let (whose, at) = press(duty, call.caller_text("name").unwrap_or("caller"), crate::record::epoch_ts(now).unwrap_or_default(), None);
    let queued_args = without_now(rest);
    let mut doc = q::record(seat, &queued_args, &whose, &at, &handle, "", &pids, false);
    doc.insert(q::TURN_END.into(), json!(true));
    doc.insert(q::QUEUED_AT.into(), json!(now));
    doc.insert(q::TAKEN_BACK.into(), json!(now));
    doc.insert(q::REFUSED_AT.into(), json!(now));
    if let Some(e) = edge {
        doc.insert(q::REFUSED_EDGE.into(), json!(e));
    }
    doc.insert("held".into(), json!(why));
    doc.insert(q::REFUSED_WHY.into(), json!(why));
    match q::write(&records_dir, seat, &doc) {
        Ok(()) => format!("; it stays queued and is asked again at its turn end (`fleet seat status {seat}` shows why it waits)"),
        Err(e) => format!("; it was not queued ({e})"),
    }
}

/// The seat and its lead hear why a restart cannot start, once a day, unless they asked and so have the answer.
fn tell_refused(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, why: &str) {
    use crate::relaunchqueue as q;
    let Some(tell) = &duty.seat_tell else { return };
    let records_dir = duty.state_root.join("seats");
    let asker = call.caller_text("name").unwrap_or("");
    let day = (UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0) / 86_400.0) as i64;
    if q::read(&records_dir, seat).and_then(|d| d.get(q::REFUSED_TOLD_DAY).and_then(Value::as_i64)) == Some(day) {
        return;
    }
    let mut told_any = false;
    for who in std::iter::once(seat.to_owned()).chain(lead_to_tell(duty, seat, record)).filter(|who| who != asker) {
        let words = format!("[FYI] @{who} a restart of {seat} was refused before anything was typed: {why}. It runs on as it was.");
        match tell(&who, &words, &format!("seats/restart-refused/{seat}@{day}/{who}")) {
            Ok(()) => told_any = true,
            Err(e) => crate::wake::relaunch::append_log(&records_dir, seat, &format!("{who} was not told of the refused restart ({e})")),
        }
    }
    if told_any {
        if let Some(mut doc) = q::read(&records_dir, seat) {
            doc.insert(q::REFUSED_TOLD_DAY.into(), json!(day));
            let _ = q::write(&records_dir, seat, &doc);
        }
    }
}

/// One seat's relaunch underway ([`SeatsDuty::hold_relaunch`]); dropping it frees the seat.
pub(crate) struct Underway { held: Arc<std::sync::Mutex<BTreeMap<String, String>>>, seat: String }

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
    let duty_name = format!("relaunch-{seat}");
    let spawned = std::thread::Builder::new().name(duty_name.clone()).spawn(move || {
        let Some(work) = theirs.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        let answer = fleetd_infra::dutyio::fold(&duty_name, || work(&sibling));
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
        Some(StopHow::Interrupt(x, _)) if live && w.turn_ended => format!("its turn had ended, so {x} (its family's exit) goes into its pane"),
        Some(StopHow::Interrupt(x, _)) if live => format!("--now: Escape, then {x}, go into its pane once its input box holds no person's draft (up to {}s)", crate::relaunchstop::DRAFT_WAIT_DEFAULT_S as i64),
        Some(StopHow::Close) if live => "its pane's process is ended".to_owned(),
        Some(StopHow::End) if live => "its pane's process is ended and its pane closed".to_owned(),
        _ if w.gone => "its process is gone, so nothing is stopped".to_owned(),
        _ => FOLD_PLAN.to_owned(),
    };
    let mut pids: Vec<i32> = w.census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)).map(|r| r.pid).collect();
    pids.extend(w.census.by_seat.get(seat).into_iter().flatten().copied());
    pids.sort_unstable();
    pids.dedup();
    let old = if pids.is_empty() || !live || w.stop.is_none() { String::new() } else {
        format!("; its old process ({}) is waited on up to {}s before the new one starts", pids.iter().map(|p| format!("pid {p}")).collect::<Vec<_>>().join(", "), crate::relaunchstop::NOW_EXIT_DEFAULT_S as i64)
    };
    let log = records_dir.join(format!("{seat}.relaunch.log"));
    let mut lines = w.cuts.clone();
    lines.push(format!("fleet seat relaunch: {seat}: relaunch started ({how}{old}), and it was still running when this answer was due, so it runs on in fleetd. Its outcome goes to {}; `fleet seat status {seat}` shows the seat as it comes back", log.display()));
    CliAnswer::out(0, lines)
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
    cut_due: bool,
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
    /// True when `prepare_home` deferred folder-trust verification for a pending room move; if the move fails after stop and
    /// we fall back to starting in OLD, verify OLD's trust before starting.
    defer_trust: bool,
    /// Running-helper lines from `lifecycle::helpers_at_end` when a forced, owner, or wall-switch end proceeds.
    cuts: Vec<String>,
}

/// How [`relaunch_finish`] ends a live process: [`crate::relaunchstop::Stop`], owned.
enum StopHow { Interrupt(String, Option<PathBuf>), Close, End }

impl StopHow {
    fn of(stop: &crate::relaunchstop::Stop<'_>) -> StopHow {
        match stop {
            crate::relaunchstop::Stop::Interrupt { exit_text, keep } => StopHow::Interrupt((*exit_text).to_owned(), keep.map(Path::to_owned)),
            crate::relaunchstop::Stop::Close => StopHow::Close,
            crate::relaunchstop::Stop::End => StopHow::End,
        }
    }
    fn as_stop(&self) -> crate::relaunchstop::Stop<'_> {
        match self {
            StopHow::Interrupt(exit_text, keep) => crate::relaunchstop::Stop::Interrupt { exit_text, keep: keep.as_deref() },
            StopHow::Close => crate::relaunchstop::Stop::Close,
            StopHow::End => crate::relaunchstop::Stop::End,
        }
    }
}

#[cfg(test)]
mod stop_how_tests {

    use super::StopHow;
    use crate::relaunchstop::Stop;

    #[test]
    fn every_admitted_stop_round_trips() {
        assert!(matches!(StopHow::of(&Stop::End).as_stop(), Stop::End), "Stop::End must not collapse to Stop::Close");
        assert!(matches!(StopHow::of(&Stop::Close).as_stop(), Stop::Close));
        let keep = Some(std::path::Path::new("me.relaunch.screen"));
        assert!(matches!(StopHow::of(&Stop::Interrupt { exit_text: "/exit", keep }).as_stop(), Stop::Interrupt { exit_text: "/exit", keep: to } if to == keep));
    }
}

/// A relaunch's stop and start, past every refusal [`relaunch`] asks: the old process ended first, the carry topped up,
/// the new pane started, proven and published, its first turn armed. Every outcome is written to the seat's relaunch log,
/// so one that ends after its request was answered ([`answer_by_deadline`]) is still read there.
// writes: fleet's own
fn relaunch_finish(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, w: Finish) -> CliAnswer {
    let Finish { seat, record, census, mut start, mut host_start, stop, liveness, now_mode, turn_ended, cut_due, gone, drain, req_session, session, intent_path, args, by, mut moved, defer_trust, cuts } = w;
    let (seat, req_session, session) = (seat.as_str(), req_session.as_deref(), session.as_deref());
    let stop = stop.as_ref().map(StopHow::as_stop);
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let records_dir = duty.state_root.join("seats");
    let mut stopped: Option<Vec<String>> = None;
    let mut carried_before_move = false;
    // A START REFUSED PAST THE STOP LEAVES THE SEAT QUEUED. A seat this relaunch did not stop was down before it, so
    // its refusal queues nothing.
    let not_started = |stopped: &Option<Vec<String>>, why: String| {
        if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
        let why = match stopped {
            Some(_) => format!("{why}; its old process ended first, and {}", queue_stopped(duty, seat, &args, &by, &census, &record)),
            None => why,
        };
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
        CliAnswer::refuse(1, format!("fleet seat relaunch: {why}"))
    };
    if let (Some(how), crate::wake::relaunch::ProcessGone::Live) = (&stop, liveness) {
        let was = door_ending(duty, seat, &record, &by);
        let verb = if now_mode { "fleet seat relaunch --now" } else { "fleet seat relaunch" };
        // The home, the tree and the new pane's place were prepared since the turn was read: one may have started.
        // A drain asks its helpers and tool calls again too; a caller that said --no-drain or --force, or a helper door
        // whose bounds have passed (`cut_due`), cuts remaining helpers once the seat's own turn is still ended.
        let drained = !args.iter().any(|a| a == "--no-drain" || a == "--force") && !cut_due;
        let still = || {
            if !turn_ended { return Ok(()); }
            vendor_at_rest(duty, &record, check_between_turns(duty.verdict_with_fresh_panes(seat)?.1), &seat_pids(duty, &record, &census, seat), !drained)
        };
        let stop_res = duty.relaunch_bounds(&hs)
            .map_err(|e| format!("{verb}: {seat}: {e}; nothing was typed, stopped or started"))
            .and_then(|bounds| crate::relaunchstop::stop_first_now(host, seat, &record, &census, &duty.proc_root, how, &still, &bounds, verb));
        match stop_res {
            Ok(typed) => stopped = Some(typed),
            Err(why) => {
                door_kept(duty, seat, was);
                if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
                // Fleet's own restart leaves this agent until its next turn end and says so once. The wall switch puts the
                // record back and asks again itself, so nothing of it is queued.
                if why.contains(crate::relaunchstop::BOX_UNREAD) && by != crate::helperdoor::WALL_SWITCH {
                    let kept = as_kernel(&by, |call| hold_refused(duty, call, seat, &record, &census, &args, &why));
                    return CliAnswer::refuse(1, format!("{why}{kept}"));
                }
                crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
                return CliAnswer::refuse(1, why);
            }
        }
        let has_pending = duty.register().get_map(seat).ok().flatten().is_some_and(|r| super::seatset::pending_to(&r).is_some());
        if has_pending {
            let (after_stop, why_unknown) = duty.process_gone(seat, &record, &duty.walk_census());
            if after_stop != crate::wake::relaunch::ProcessGone::Gone {
                let detail = if after_stop == crate::wake::relaunch::ProcessGone::Live {
                    "another process of it reads live".to_owned()
                } else {
                    format!("whether it runs is UNKNOWN ({why_unknown})")
                };
                return not_started(&stopped, format!("{seat}: {detail}, so its pending room move was not applied and nothing was started"));
            }
            if let (Some(sid), Some(from), Some(home)) = (session, record.get("rehomed_from").and_then(Value::as_str), record.get("config_home").and_then(Value::as_str)) {
                match super::rehome::carry_session_in(Some(&duty.global_dir), &record, Some(from), Path::new(home), sid) {
                    Ok(line) => {
                        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch{line}"));
                        carry_consumed(duty, seat);
                        carried_before_move = true;
                    }
                    Err(why) => return not_started(&stopped, format!("{seat}'s session did not reach its new home{why}; nothing was started")),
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
            Ok(Some((line, false))) | Err(line) => {
                crate::wake::relaunch::append_log(&records_dir, seat, &line);
                if defer_trust && claude_harness(&record) {
                    let cwd = Path::new(&start.cwd);
                    if let Err(err) = duty.seed_for_start(seat, cwd, crate::home::CLAUDE_LOCK_WAIT).and_then(|_| duty.verify_start_trust(seat, cwd)) {
                        return not_started(&stopped, format!("{seat}: {line}; its folder trust: {err}; nothing was started"));
                    }
                }
                moved = Some(line);
            }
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
            match super::rehome::carry_session_in(Some(&duty.global_dir), &record, Some(from), Path::new(home), sid) {
                Ok(line) => { crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch{line}")); carried = true; }
                Err(why) => return not_started(&stopped, format!("{seat}'s session did not reach its new home{why}; nothing was started")),
            }
        }
    }
    // The home the seat starts in, once its old process has ended and before the new one runs (crate::desk): fresh main,
    // with what it held saved, or as it was and the first turn says why.
    // A start refused after it leaves its line on the queue: the next one finds the home current and would say nothing.
    let home = super::desk::before_start(duty, seat, &record, Path::new(&start.cwd), None);
    if let Some(line) = &home { crate::wake::relaunch::append_log(&records_dir, seat, line); }
    let home = home.or_else(|| crate::relaunchqueue::home_line(&records_dir, seat));
    if let Some(line) = &home {
        start.add_to_turn(line);
        host_start.line = start.line();
    }
    let keep_home = || if let Some(line) = &home { crate::relaunchqueue::keep_home_line(&records_dir, seat, line); };
    let release_commit = super::settings::launch_release_commit(&duty.global_dir, seat);
    into_its_pane(duty, seat, &record, &census, &mut host_start);
    let final_cut = if gone || stopped.is_some() {
        let unlisted = || (stopped.is_some() && claude_harness(&record) && door_of(duty, &record, session).is_none()).then(|| format!("Your old process was ended, and {UNLISTED}: look yourself for work you had handed out."));
        Some(final_helpers(duty, seat, &record, session).or_else(unlisted))
    } else {
        None
    };
    // A CONVERSATION FILE OVER THE LIMIT GOES ON AS A SMALL COPY (crate::duty::restart_copy), made only now: the old
    // process has ended and `final_helpers` has carried its cut helpers into `old/subagents`, so the file and helpers are final.
    // A `--session` ask names the conversation it wants and gets that one.
    let mut small = None;
    if let (Some(old), None, true, true) = (session, req_session, gone || stopped.is_some(), claude_harness(&record) && start.node.is_none()) {
        let log = |line: String| crate::wake::relaunch::append_log(&records_dir, seat, &line);
        match super::restart_copy::make(seat, &record, old, super::restart_copy::over(&duty.global_dir, &args)) {
            None => {}
            Some(Err(why)) => log(format!("no small copy: {why}; session {old} is resumed whole")),
            Some(Ok(copy)) if super::restart_copy::swap(&mut start, old, &copy.session) => {
                log(copy.said.clone());
                start.add_to_turn(&copy.said);
                host_start.line = start.line();
                small = Some(copy);
            }
            Some(Ok(copy)) => {
                copy.undo();
                log(format!("no small copy: the start line does not name session {old}; it is resumed whole"));
            }
        }
    }
    if let Some(cut) = final_cut {
        start.set_helpers(cut);
        host_start.line = start.line();
    }
    let started = crate::rehome::Started::on(&record);
    // From here a window may come up that only this fleetd knows of: the intent says so to the next one, until the record
    // names it (crate::wake::relaunch::Opening).
    if let Some(p) = &intent_path {
        let before = census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)).map(|r| (r.pid, r.starttime)).collect();
        let opening = crate::wake::relaunch::Opening { at: record::now_epoch(), session: published_session(&record, &start), before, carried, typed_turn: start.typed_turn.clone(), release_commit: release_commit.clone() };
        if let Err(why) = crate::wake::relaunch::stamp_opening(p, &opening) {
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("its intent does not say that its new window opens ({why}); if this fleetd stops now, the next one may open a second"));
        }
    }
    let from = record::now_epoch();
    let handle = match host.start_saying(&host_start, start.first_turn.as_deref()) {
        Ok(h) => h,
        Err(err) => {
            if let Some(copy) = &small { copy.undo(); }
            let refused = not_started(&stopped, format!("host start failed: {err}"));
            keep_home();
            return refused;
        }
    };
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) && req_session.is_some() {
        let t0 = std::time::Instant::now();
        let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        let proved = crate::wake::relaunch::prove_within(duty.timings.start_confirm_s.unwrap_or(super::start::START_CONFIRM_DEFAULT_S), super::start::START_CONFIRM_POLL_S, &mut clock, || {
            let (fresh_census, panes) = (duty.walk_census(), duty.read_panes().unwrap_or_default());
            crate::wake::relaunch::prove_vendor_fold(seat, &record, &start, &handle, &fresh_census, &panes, &duty.proc_root)
        });
        if let Err(why) = proved {
            // The new pane's processes join the queue's pids, so its look waits for them to end too.
            let mut ending = duty.walk_census();
            ending.rows.extend(census.rows.iter().cloned());
            let _ = host.stop(&handle);
            if let Some(p) = &intent_path { let _ = std::fs::remove_file(p); }
            // A MOVE THAT PROVED NOTHING AFTER ITS STOP BRINGS THE SEAT BACK WHERE IT WAS. The queue drops `--session`: asked
            // again each look, the same move would open and close a pane each look.
            let why = match &stopped {
                Some(_) => format!("{why}; its old process ended first and the new pane was closed, so it comes back on the session its record names, not {}: {}",
                    req_session.unwrap_or_default(), queue_stopped(duty, seat, &without_session(&args), &by, &ending, &record)),
                None => why,
            };
            keep_home();
            crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch refused: {why}"));
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {why}"));
        }
    }
    let helpers = if gone || stopped.is_some() { door_started(duty, seat, from) } else { None };
    // The carry is consumed by the start it fed: a later relaunch resumes the new home's own transcript, never tops it up
    // from a home the seat left long ago.
    if carried { carry_consumed(duty, seat); }
    // A start made by any path ends the turn-end relaunch it would have been (crate::relaunchqueue).
    crate::relaunchqueue::remove(&records_dir, seat);
    // The record names the pane the start made, the session and the process it proved, by the one publication every start
    // makes (crate::wake::rebind::record_start_with_release), so `seat where`, the verdict, every typer and the next queued
    // relaunch read the new pane and its session, not the closed one.
    let (session, role) = (published_session(&record, &start), start_role(duty, seat, &record));
    let landed = host.landed(&handle);
    let launch = crate::wake::rebind::Launch { handle: &handle, pane_key: landed.pane_key.as_deref(), by: "relaunch", asked_by: super::start::seat_caller(duty, Some(by.as_str())), session: session.as_deref(), role: role.as_deref(), started: started.as_ref() };
    let (proven, recorded) = confirm_and_record(duty, seat, &record, &launch, release_commit.as_deref());
    // A vendor's move onto another session was proven above; any other start by its process in the new pane.
    let runs = proven.is_some() || (req_session.is_some() && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI));
    if let Err(why) = &recorded {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunched onto {handle}, but its record did not take the start: {why}; `fleet seat rebind {seat} --apply` binds it"));
    } else if let Some(note) = super::start::join_started(duty, seat, &record, &start) {
        crate::wake::relaunch::append_log(&records_dir, seat, &note);
    }
    if let Some(p) = &intent_path {
        if recorded.is_ok() { crate::wake::relaunch::note_restarted(&duty.register(), &records_dir, seat, p); }
        let _ = std::fs::remove_file(p);
    }
    let _ = super::cuts::clear(&super::cuts::dir(&duty.state_root), seat);
    let old_window = if stop.is_none() && liveness == crate::wake::relaunch::ProcessGone::Live {
        let ended = if !runs { Err(format!("the new one in {handle} is not proven to run")) }
            else if let Err(why) = &recorded { Err(format!("the record did not take the new start: {why}")) }
            else {
                let blocked = std::cell::Cell::new(None);
                let still = || {
                    let why = match duty.helpers_running_with_census(&record, &census) {
                        Some(0) => return Ok(()),
                        Some(n) => format!("{n} helper(s) of it run, and ending it cuts them"),
                        None => "its helpers could not be counted, and ending it would cut any that run".to_owned(),
                    };
                    // The stop-first wrapper says nothing started. This start already succeeded.
                    blocked.set(Some(why.clone()));
                    Err(why)
                };
                duty.relaunch_bounds(&hs)
                    .map_err(|e| e.to_string())
                    .and_then(|bounds| crate::relaunchstop::stop_first_now(host, seat, &record, &census, &duty.proc_root, &crate::relaunchstop::Stop::End, &still, &bounds, "fleet seat relaunch"))
                    .map_err(|why| blocked.take().unwrap_or(why))
            };
        match ended {
            Ok(typed) => {
                super::cuts::owed_stop(duty, seat, &record, "relaunch", "fleet seat relaunch --session", &[], &format!("fleet seat relaunch {seat}"), false);
                format!("; its old window was ended: {}", typed.join(", "))
            }
            Err(why) => format!("; ITS OLD WINDOW STILL STANDS ({why}): look at it, and close it yourself once you do not need it"),
        }
    } else { String::new() };
    let ended = stopped.as_ref().map(|typed| format!(" (its old process ended first: {})", typed.join(", "))).unwrap_or_default();
    let typed = start.typed_turn.as_deref().map(|turn| format!("; {}", arm_typed_turn(duty, seat, &handle, turn))).unwrap_or_default();
    let typed = format!("{typed}{}", arm_prompt_answer(duty, seat, &handle, &record).map(|w| format!("; {w}")).unwrap_or_default());
    let note = if turn_ended { format!("its turn had ended, so it was relaunched now onto {handle}{ended}") } else if now_mode { format!("relaunched now onto {handle}{}", if stopped.is_some() { ended.clone() } else { " (its process had already ended)".to_owned() }) }
        else if stopped.is_some() { format!("replaced now (--no-drain, handle={handle}){ended}") } else if gone { format!("its process is gone, so it is replaced now with no wait for a turn end (handle={handle})") } else if !drain { format!("replaced now (--no-drain, handle={handle})") } else { format!("relaunched handle={handle}") };
    let grouped = super::tiergroup::into_tier_group(duty, host, seat, &record, host_start.had.as_ref(), landed.pane_key.as_deref());
    let back: String = landed.said.into_iter().chain(grouped).map(|words| format!("; {words}")).collect();
    let note = format!("{note}{old_window}{back}{typed}{}{}", start.mode_note(), helpers.map(|h| format!("; {h}")).unwrap_or_default());
    // The rc stays 0: the seat was replaced, and its callers queue another start on a refusal.
    let note = super::start::waits_at_page(duty, host, seat, &handle, &record).map(|w| format!("{w}; ")).unwrap_or_default() + &note;
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("{note} (asked by {by})"));
    let mut lines = cuts;
    lines.push(format!("fleet seat relaunch: {seat}: {note}"));
    lines.extend(moved.map(|line| format!("  {line}")));
    lines.extend(small.map(|copy| format!("  {}", copy.said)));
    // Read after the home preparation above and before the pane starts: what is still untrusted now is what this start
    // meets, and the off-home move that asked this relaunch (the autoswitch) is told it as a start's caller is.
    lines.extend(duty.start_trust_warning(seat, &record, Path::new(&start.cwd), true).map(|words| format!("  {words}")));
    if let Some(line) = pane_quota_line(duty, &record, seat, &handle) { lines.push(line); }
    CliAnswer::out(0, lines)
}

/// The transcript carried from the home the seat left is fed to its start: the record names that home no more.
fn carry_consumed(duty: &SeatsDuty, seat: &str) {
    let register = duty.register();
    let cleared = register.update_map(seat, |r| { r.remove("rehomed_from"); true }).map_err(|e| e.to_string()).and_then(|had| had.then_some(()).ok_or_else(|| "no record".to_owned()));
    if let Err(why) = cleared {
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("its transcript was carried, but rehomed_from was not cleared ({why})"));
    }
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
    let why = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join(" ");
    let line = format!("its start in the moved room was refused ({why}); {}", queue_stopped(duty, seat, args, by, census, record));
    crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &line);
    CliAnswer::refuse(1, format!("{said}; {line}"))
}

/// A relaunch's words with no `--session` move among them.
fn without_session(args: &[String]) -> Vec<String> {
    let mut words = args.iter();
    let mut out = Vec::new();
    while let Some(word) = words.next() {
        if word == "--session" { words.next(); } else { out.push(word.clone()); }
    }
    out
}

/// Queue a seat whose relaunch ended its process and could not start it for the seat waker -> what comes next for it, said.
fn queue_stopped(duty: &SeatsDuty, seat: &str, args: &[String], by: &str, census: &crate::census::Census, record: &Map<String, Value>) -> String {
    let mut pids: BTreeMap<i32, Option<u64>> = census.rows.iter().filter(|r| !r.child && !r.headless && r.seat.as_deref() == Some(seat)).map(|r| (r.pid, Some(r.starttime))).collect();
    for pid in census.by_seat.get(seat).into_iter().flatten() { pids.entry(*pid).or_insert(None); }
    let handle = record.get("handle").and_then(Value::as_str).unwrap_or("");
    let doc = crate::relaunchqueue::record(seat, args, by, &record::now_ts(), handle, "", &pids, false);
    match crate::relaunchqueue::write(&duty.state_root.join("seats"), seat, &doc) {
        Ok(()) => format!("it is queued for the seat waker, which starts it once that clears (`fleet seat status {seat}` says why until then)"),
        Err(e) => format!("its queue did not write ({e}); `fleet seat relaunch {seat}` starts it"),
    }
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

/// The turn end a vendor CLI's drain waits for: its turn reads between turns, and no process of `pids` still holds an open tool call or a live helper ([`crate::seatmem::processes_work`]; unread is never none).
fn vendor_at_rest(duty: &SeatsDuty, record: &Map<String, Value>, turn: Result<(), String>, pids: &[i32], force: bool) -> Result<(), String> {
    turn.or_else(|why| if cli_turn_closed(duty, record, pids) { Ok(()) } else { Err(why) })?;
    if force { return Ok(()); }
    crate::seatmem::processes_work(duty, record, pids)
}

/// The first quiet turn of a queued restart (crate::relaunchqueue `QUIET_AT`), written once.
fn stamp_quiet(records_dir: &Path, seat: &str, doc: &mut Map<String, Value>, now: f64) {
    if doc.contains_key(crate::relaunchqueue::QUIET_AT) { return; }
    doc.insert(crate::relaunchqueue::QUIET_AT.into(), json!(now));
    let _ = crate::relaunchqueue::write(records_dir, seat, doc);
}

/// Whether every conversation the processes `pids` hold has ended its turn by its CLI's own store (Devin's, the one CLI
/// whose screen goes on drawing after it). No store, no conversation held or one that does not read: not known, so no.
fn cli_turn_closed(duty: &SeatsDuty, record: &Map<String, Value>, pids: &[i32]) -> bool {
    let Some(store) = crate::devinstore::store_of(record).filter(|_| crate::recipe::program_row(record).is_some_and(|f| f.name == "devin")) else { return false };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    crate::devinstore::held_sessions(&store, duty.proc_dir(), pids)
        .is_ok_and(|held| !held.is_empty() && held.iter().all(|s| crate::devinstore::turn_closed(record, s, now) == Ok(true)))
}

/// The processes a relaunch of `seat` would end ([`crate::relaunchstop::would_end`]): the very ones, so none ends unasked.
fn seat_pids(duty: &SeatsDuty, record: &Map<String, Value>, census: &crate::census::Census, seat: &str) -> Vec<i32> {
    crate::relaunchstop::would_end(seat, record, census, &duty.proc_root)
}

const FOLD_PLAN: &str = "a fold onto another session starts beside the live process and ends the old window only after the new one is proven and the old one has no running helpers";

/// The plan's drain step: what a relaunch does to a live process before it starts the new one.
fn drain_plan(now_mode: bool, no_drain: bool, fold: bool, vendor: bool, exit: Option<&str>) -> String {
    match (now_mode, no_drain, fold, vendor, exit) {
        (true, _, _, _, Some(x)) => format!("none (--now): Escape, then {x} typed into its pane, and its process waited on (up to {}s)", crate::relaunchstop::NOW_EXIT_DEFAULT_S as i64),
        (true, ..) => "none (--now): its family names no exit text, so --now refuses; --no-drain ends its pane's process".to_owned(),
        (_, _, true, ..) => format!("none: {FOLD_PLAN}"),
        (_, true, ..) => "none (--no-drain): its pane's process is ended, and waited on".to_owned(),
        (_, _, _, false, Some(x)) => format!("{x} typed into its pane once its turn has ended, and the seat waker starts it once its process is gone"),
        (_, _, _, false, None) => "refused: seats.relaunch_now_exit_text is empty, so no exit can be typed".to_owned(),
        (_, _, _, true, x) => format!("a live process waits for its turn to end (its turn reads between turns; past 600s its status names the pid still running), then {}, and it starts once its process is gone",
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
fn queue_turn_end(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], exit_text: Option<&str>, why: &str, fresh_start: bool, version_held: Option<&str>, door_tried: bool) -> CliAnswer {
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
    let queued = q::read(&records_dir, seat);
    let first_asked = || first_version_ask(duty, seat, rest, &pids.keys().map(|p| i64::from(*p)).collect::<Vec<_>>());
    let since = queued.as_ref().filter(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true))
        .and_then(|d| d.get(q::QUEUED_AT).and_then(Value::as_f64)).or_else(first_asked).unwrap_or(now);
    let exit = exit_text.unwrap_or("");
    let (whose, at) = press(duty, by, at, queued.as_ref());
    let mut doc = q::record(seat, rest, &whose, &at, &handle, exit, &pids, false);
    doc.insert(q::TURN_END.into(), json!(true));
    doc.insert(q::QUEUED_AT.into(), json!(since));
    if let Some(to) = cwd_arg(rest) {
        if queued.as_ref().and_then(doc_cwd) == Some(to) {
            if let Some(told) = queued.as_ref().and_then(|d| d.get(MOVE_TOLD)) {
                doc.insert(MOVE_TOLD.into(), told.clone());
            }
            if let Some(move_at) = queued.as_ref().and_then(|d| d.get(MOVE_QUEUED_AT)) {
                doc.insert(MOVE_QUEUED_AT.into(), move_at.clone());
            }
        } else if queued.is_some() {
            // Redirected to a new target (or --cwd added to an existing queued restart): start this move's own clock
            // and clear the prior target's notice so the redirected move waits its own bound and uses a fresh tell key.
            doc.insert(MOVE_QUEUED_AT.into(), json!(now));
        }
    }
    if fresh_start {
        doc.insert(q::FRESH_START.into(), json!(true));
    }
    let mut version_held = version_held.map(str::to_owned);
    let pid_list: Vec<i32> = pids.keys().copied().collect();
    if !door_tried {
        if let Some(at_door) = door_of_with(duty, record, None, Some(census), Some(&pid_list)) {
            let ask = crate::helperdoor::Ask { by, work: None, at_once: rest.iter().any(|a| a == "--force"), drain: false };
            match open_door(duty, seat, record, &at_door, ask, rest, since, true) {
                Ok(Opening::Opened) => {}
                Ok(Opening::Version(reason)) => version_held = Some(reason),
                Ok(Opening::Lead(reason)) => { doc.insert(q::DOOR_HELD.into(), json!(reason)); }
                Err(err) => crate::wake::relaunch::append_log(&records_dir, seat, &format!("its restart door did not open ({err})")),
            }
        }
    }
    if let Some(reason) = &version_held {
        doc.insert(q::TAKEN_BACK.into(), json!(now));
        doc.insert(q::DOOR_HELD.into(), json!(reason));
    }
    if let Err(e) = q::write(&records_dir, seat, &doc) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}'s turn has not ended ({why}), and its queued record did not write ({e}); nothing was typed or queued"));
    }
    let ends = if exit.is_empty() { "its pane's process is ended (its family names no exit text)".to_owned() } else { format!("Escape and {exit} (its family's exit) are typed into its pane") };
    let bound = duty.timings.relaunch_drain_s.unwrap_or(crate::relaunchstop::RELAUNCH_DRAIN_DEFAULT_S);
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by} to its turn end in pane {handle}: its turn has not ended ({why}); nothing was typed"));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - its turn has not ended ({why}), and {} is not measured to hold a typed exit to its turn end, so nothing was typed. Once it reads between turns the seat waker relaunches it (within bones.seat_wake.look_s): {ends}, and it starts again once its pid has ended; past {}s it stays queued and its status names the pid still running. `fleet seat status {seat}` shows it; {} instead",
        record.get("harness").and_then(Value::as_str).unwrap_or("its CLI"), bound as i64, crate::relaunchstop::cuts_the_turn(seat, exit_text))])
}

/// THE FIRST TURN ITS ARGV CANNOT CARRY IS TYPED INTO THE NEW PANE.
pub(super) fn arm_typed_turn(duty: &SeatsDuty, seat: &str, handle: &str, turn: &str) -> String {
    arm_typed_turn_for(duty, seat, handle, turn, None)
}

/// The looks at a typed first turn after it went in: soon after it at first, then one each `pane_busy_s`.
const TAKEN_LOOKS: u32 = 18;

/// THE ENTER OF A FIRST TURN CAN BE LOST where the program draws late: the box read right after the line is still
/// empty, reads as taken, and the line then stands there; the next line goes in glued to it, or the agent never
/// begins. Until its turn runs, look again: a box that holds our line and nothing else gets its Enter. The text is
/// never typed twice. The seat's pane queue stays held meanwhile, so what somebody writes to the agent waits: a
/// turn shorter than a look is told by the line standing in the talk, with something under it that was not there
/// `before`.
fn see_it_taken(duty: &SeatsDuty, seat: &str, pane: &str, line: &str, look: std::time::Duration, before: Option<String>) {
    let Some(host) = host_named(duty, seat) else { return };
    let mut wait = look / 10;
    for _ in 0..TAKEN_LOOKS {
        std::thread::sleep(wait);
        wait = (wait * 2).min(look);
        if duty.watches().is_stopping() { return; }
        // The box first: a window that only draws our line reads as a running turn.
        let Ok(screen) = host.tail(pane, crate::host::SUBMIT_TAIL_LINES) else { continue };
        if crate::host::box_is_only(&screen, line) {
            if host.send(pane, "", true).is_err() { return; }
        } else if crate::host::under_line(&screen, line).is_some_and(|under| Some(under) != before)
            || duty.verdict(seat).is_ok_and(|(_, f)| f.turn.as_word().is_some_and(|w| w != crate::state::TURN_BETWEEN)) {
            return;
        }
    }
}

/// The host of the seat's pane, as its record names it.
fn host_named(duty: &SeatsDuty, seat: &str) -> Option<Box<dyn crate::host::PaneHost>> {
    let named = duty.register().get_map(seat).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
    resolve_host(duty, named.as_deref(), "type").ok()
}

/// A recovered opening beside a live old window has two mains. Even a waiter younger than both
/// can belong to the old one. Use the new main's proven (pid, start tick), never wall-clock time.
fn arm_typed_turn_for(duty: &SeatsDuty, seat: &str, handle: &str, turn: &str, recovered: Option<(i32, u64)>) -> String {
    use crate::panewake_watches::turn_watch;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (deadline_s, look_s) = (crate::wake::waiters::REARM_VERIFY_S, duty.timings.pane_busy_s.unwrap_or(crate::gather::PANE_BUSY_DEFAULT_S).max(0.05));
    let line = turn.split_whitespace().collect::<Vec<_>>().join(" ");
    let owner = Arc::new(duty.sibling());
    let ready = Arc::new(AtomicBool::new(false));
    // Capture the published launch, not the time this observer happened to start. A pane may be reused.
    let started_at = duty.register().get_map(seat).ok().flatten().and_then(|rec| rec.get("started_at").and_then(Value::as_f64));
    let Some(at) = started_at else {
        return log_typed_turn(duty, seat, handle, None, Some(&crate::panewake_watches::WatchOutcome::Refused("launch stamp unavailable".into())));
    };
    let still_owed = {
        let (d, s, h, r) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned(), Arc::clone(&ready));
        move || {
            if !launch_still_bound(&d, &s, &h, at) { return false; }
            let census = d.walk_census();
            // No program of the seat seen yet: nothing says whose a waiter is, so it covers nothing.
            let covered = census.by_seat.contains_key(&s) && census.waiters.get(&s).is_some_and(|pids| {
                pids.iter().any(|pid| recovered.is_none_or(|main| census.waiter_lineage.get(pid).and_then(|w| w.main) == Some(main)))
            });
            // The old main alone must not make a vanished new window read ready either.
            let present = recovered.is_none_or(|main| census.rows.iter().any(|row| (row.pid, row.starttime) == main && row.pane.as_deref() == Some(h.as_str())));
            let ready = present && d.verdict_with(&s, &census, &d.proc_root).is_ok_and(|(_, f)| f.program.as_word() == Some(crate::state::RUNNING) && f.turn.as_word() == Some(crate::state::TURN_BETWEEN));
            r.store(ready, Ordering::SeqCst);
            !covered
        }
    };
    let first_turn_ready = { let r = Arc::clone(&ready); move || r.load(Ordering::SeqCst) };
    let send = {
        let (d, s, h) = (Arc::clone(&owner), seat.to_owned(), handle.to_owned());
        // A slow start draws nothing for a while, and a still, empty window reads between turns: a line typed there is
        // lost. The box of a program fleet knows is seen first.
        let known = duty.register().get_map(seat).ok().flatten().is_some_and(|rec| crate::recipe::program_row(&rec).is_some_and(|f| f.name != crate::recipe::VENDOR_CLI));
        let look = fleetd_infra::time::safe_duration_secs(look_s);
        move |text: &str, _row: &str| {
            // The typer resolves the seat again. Exclude another local start between
            // the last identity check and that lookup, including same-handle reuse.
            let before = host_named(&d, &s).and_then(|host| host.tail(&h, crate::host::SUBMIT_TAIL_LINES).ok()).and_then(|screen| crate::host::under_line(&screen, text));
            let typed = {
                let _held = d.hold_relaunch(&s, "first turn")?;
                if !launch_still_bound(&d, &s, &h, at) { return Err("the launch changed".into()); }
                seat_type_line(&d, &s, text, known)
            };
            match typed {
                TypeAs::Sent(pane) => {
                    see_it_taken(&d, &s, &pane, text, look, before);
                    Ok(())
                }
                TypeAs::Held(w) | TypeAs::Refused(w) => Err(w),
                TypeAs::Usage => Err("its first turn is empty".to_owned()),
            }
        }
    };
    let started = turn_watch(duty.watches(), seat, &format!("{handle}:{at}"), line,
        fleetd_infra::time::safe_duration_secs(deadline_s), fleetd_infra::time::safe_duration_secs(look_s), still_owed, first_turn_ready, send);
    match (started.immediate, started.worker) {
        (Some(out), _) => log_typed_turn(duty, seat, handle, None, Some(&out)),
        (None, Some(worker)) => {
            let seat_o = seat.to_owned();
            let pane = handle.to_owned();
            let duty_name = format!("typed-turn-log-{seat}");
            let joined = std::thread::Builder::new().name(duty_name.clone()).spawn(move || {
                fleetd_infra::dutyio::fold(&duty_name, || {
                    log_typed_turn(&owner, &seat_o, &pane, started_at, worker.join().ok().as_ref());
                });
            });
            let tail = if joined.is_ok() { "its outcome goes to its relaunch log" } else { "its outcome is not logged (no thread)" };
            format!("first turn: typed into pane {handle} once it reads between turns (within beacons.rearm_verify_s, {}s); {tail}", deadline_s as i64)
        }
        (None, None) => format!("first turn NOT armed: its watch did not start; `fleet seat type {seat} --text TEXT` types it"),
    }
}

fn log_typed_turn(duty: &SeatsDuty, seat: &str, handle: &str, started_at: Option<f64>, out: Option<&crate::panewake_watches::WatchOutcome>) -> String {
    use crate::panewake_watches::WatchOutcome;
    let said = match out {
        None => "first turn: its watch panicked, so delivery is UNKNOWN".to_owned(),
        Some(out) => match out {
            WatchOutcome::Sent => format!("first turn typed into pane {handle}"),
            WatchOutcome::Covered(_) => format!("first turn not typed into pane {handle}: not owed (a waiter of the new process is armed, or its record names another pane)"),
            WatchOutcome::Pending(w) | WatchOutcome::Unknown(w) | WatchOutcome::Refused(w) => format!("first turn NOT typed into pane {handle}: {w}"),
        },
    };
    crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
    // Only the worker exhausts the window. Immediate refusals have no launch stamp here;
    // a daemon stop also returns Unknown, but is not a timeout.
    if let (Some(at), Some(WatchOutcome::Unknown(_) | WatchOutcome::Refused(_))) = (started_at, out) {
        if !duty.watches().is_stopping() { tell_first_turn_timeout(duty, seat, handle, at); }
    }
    said
}

fn launch_still_bound(duty: &SeatsDuty, seat: &str, handle: &str, at: f64) -> bool {
    duty.register().get_map(seat).ok().flatten().is_some_and(|rec| {
        rec.get("handle").and_then(Value::as_str) == Some(handle) && rec.get("started_at").and_then(Value::as_f64) == Some(at)
    })
}

fn tell_first_turn_timeout(duty: &SeatsDuty, seat: &str, handle: &str, at: f64) {
    let Some(tell) = &duty.seat_tell else { return };
    let Ok(Some(rec)) = duty.register().get_map(seat) else { return };
    if rec.get("handle").and_then(Value::as_str) != Some(handle) || rec.get("started_at").and_then(Value::as_f64) != Some(at) { return; }
    // Unlike lead_to_tell, never fall through to another project's lead or the integrator.
    let Some(project) = ["project", "room"].into_iter().find_map(|k| rec.get(k)?.as_str().map(str::trim).filter(|s| !s.is_empty())) else { return };
    let Some(lead) = crate::lead::room_lead(&duty.global_dir, duty.chat_dir.as_deref(), project, record::now_epoch()) else { return };
    let key = format!("seats/first-turn/{seat}@{at}");
    let body = format!("[ACT] @{lead} {seat}'s first turn was not typed within {} seconds. Check its pane and relaunch log before sending it by hand.", crate::wake::waiters::REARM_VERIFY_S);
    if let Err(why) = tell(&lead, &body, &key) {
        if !why.starts_with(fleetd_bones::bnw::REUSED) {
            crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("first turn: could not tell {lead}: {why}"));
        }
    }
}


/// A START ANSWERS ITS CLI'S OWN QUESTION.
pub(super) fn arm_prompt_answer(duty: &SeatsDuty, seat: &str, handle: &str, record: &Map<String, Value>) -> Option<String> {
    use crate::host::Settings;
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let rows = crate::cliprompt::table(&hs);
    let secs = |key: &str, default: f64| hs.number(key).ok().filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default).min(86_400.0);
    let (window_s, look_s) = (crate::cliprompt::watch_s(duty.timings.blocking_prompt_watch_s), duty.timings.pane_busy_s.unwrap_or(crate::gather::PANE_BUSY_DEFAULT_S).max(0.05));
    let account = {
        let (pages, unread) = crate::accountpage::Pages::from_settings(&hs);
        if let Some(why) = unread { crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("pane {handle}: {why}")); }
        let closed = crate::accountpage::Closed::of(|key| Some(hs.get(key).unwrap_or(Value::Null)));
        let (s, rec) = (seat.to_owned(), record.clone());
        crate::cliprompt::AccountWatch { pages, last_rows: secs("autoswitch.dialog_last_rows", 6.0).max(1.0) as usize,
            may_copy: Box::new(move |q| closed.as_ref().map_err(String::clone).and_then(|closed| crate::accountpage::start_may_copy(&s, &rec, closed, q))) }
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

/// A seat's pane tail, as many lines as `PANE_TAIL_LINES_DEFAULT`; None when it does not read.
fn pane_tail(_duty: &SeatsDuty, host: &dyn crate::host::PaneHost, handle: &str) -> Option<String> {
    host.tail(handle, crate::gather::PANE_TAIL_LINES_DEFAULT).ok()
}

pub(super) enum DoorSource {
    Claude {
        dirs: Vec<PathBuf>,
        census: Option<crate::helperdoor::SubagentCensus>,
    },
    Counted {
        reading: crate::helperdoor::Reading,
        /// Whether this vendor's CLI can refuse a new helper by PreToolUse hook.
        can_refuse_spawn: bool,
    },
}

/// A seat of this host at its restart door (crate::helperdoor): where its record stands, its helper source (Claude
/// transcripts or Devin/agy `helper_census`), when the process that ran them started, and the door's bounds.
pub(super) struct DoorOf {
    pub records_dir: PathBuf,
    pub session: String,
    pub since: f64,
    pub knobs: crate::helperdoor::Knobs,
    pub now: f64,
    pub source: DoorSource,
}

impl DoorOf {
    pub(super) fn reading_summary(&self) -> crate::helperdoor::Reading {
        match &self.source {
            DoorSource::Claude { dirs, census } => crate::helperdoor::living_summary(dirs, self.since, census.as_ref()),
            DoorSource::Counted { reading, .. } => reading.clone(),
        }
    }

    pub(super) fn open(&self, seat: &str, ask: crate::helperdoor::Ask<'_>) -> Result<crate::helperdoor::Door, String> {
        match &self.source {
            DoorSource::Claude { dirs, census } => crate::helperdoor::open(&self.records_dir, seat, &self.session, dirs, self.since, ask, self.knobs, self.now, census.as_ref()),
            DoorSource::Counted { reading, .. } => crate::helperdoor::open_counted(&self.records_dir, seat, &self.session, reading.clone(), self.since, ask, self.knobs, self.now),
        }
    }

    /// `jobs`: no tool shell of a Claude Code seat does more than wait on a fab job (a counted family's reading says so itself).
    fn step(&self, seat: &str, busy: bool, knobs: crate::helperdoor::Knobs, jobs: bool) -> Result<crate::helperdoor::Step, String> {
        match &self.source {
            DoorSource::Claude { dirs, census } if jobs => crate::helperdoor::step_over_job_waits(&self.records_dir, seat, dirs, busy, knobs, self.now, census.as_ref()),
            DoorSource::Claude { dirs, census } => crate::helperdoor::step(&self.records_dir, seat, dirs, busy, knobs, self.now, census.as_ref()),
            DoorSource::Counted { reading, .. } => crate::helperdoor::step_counted(&self.records_dir, seat, reading.clone(), busy, knobs, self.now),
        }
    }

    fn ending(&self, was: Option<crate::helperdoor::Door>, seat: &str) -> crate::helperdoor::Door {
        match &self.source {
            DoorSource::Claude { dirs, .. } => crate::helperdoor::ending(was, seat, &self.session, dirs, self.since, self.now),
            DoorSource::Counted { .. } => crate::helperdoor::ending_counted(was, seat, &self.session, self.since, self.now),
        }
    }

    fn stopped(&self, seat: &str) -> Result<crate::helperdoor::Door, String> {
        match &self.source {
            DoorSource::Claude { dirs, .. } => crate::helperdoor::stopped(&self.records_dir, seat, &self.session, dirs, self.since, self.now),
            DoorSource::Counted { .. } => crate::helperdoor::stopped_counted(&self.records_dir, seat, &self.session, self.since, self.now),
        }
    }

    fn is_counted(&self) -> bool {
        matches!(self.source, DoorSource::Counted { .. })
    }

    fn can_refuse_spawn(&self) -> bool {
        match self.source {
            DoorSource::Claude { .. } => true,
            DoorSource::Counted { can_refuse_spawn, .. } => can_refuse_spawn,
        }
    }

    fn fallback_dir_note(&self) -> String {
        match &self.source {
            DoorSource::Claude { dirs, .. } => format!("its helpers' own files under {} stand", dirs[0].display()),
            DoorSource::Counted { .. } => "its helper count was read from its family's census".to_owned(),
        }
    }
}

/// Whether `why` from `seatmem::processes_work` / `helperdoor` names an unreadable (UNKNOWN) state.
fn vendor_unknown(why: &str) -> bool {
    crate::relaunchqueue::unknown(why) || why.contains("UNKNOWN")
}

pub(super) fn door_of(duty: &SeatsDuty, record: &Map<String, Value>, session: Option<&str>) -> Option<DoorOf> {
    door_of_with(duty, record, session, None, None)
}

fn door_of_with(duty: &SeatsDuty, record: &Map<String, Value>, session: Option<&str>, census: Option<&crate::census::Census>, pids: Option<&[i32]>) -> Option<DoorOf> {
    if crate::census::remote_node(&Value::Object(record.clone())).is_some() { return None; }
    let now = record::now_epoch();
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    // A record with no start time (a seat adopted by hand) is read back one day.
    let since = record.get("started_at").and_then(Value::as_f64).unwrap_or(now - 86_400.0);
    let knobs = crate::helperdoor::Knobs::read(&hs);
    if claude_harness(record) {
        let session = session.or_else(|| record.get("session").and_then(Value::as_str)).filter(|s| !s.is_empty())?;
        return Some(DoorOf {
            records_dir: duty.state_root.join("seats"),
            session: session.to_owned(),
            since,
            knobs,
            now,
            source: DoorSource::Claude {
                dirs: crate::helperdoor::folders(record, session, since)?,
                census: duty.helper_census().map(|c| Arc::clone(&c.claude_rows)),
            },
        });
    }
    let family = crate::recipe::program_row(record).filter(|f| matches!(f.name, "devin" | "agy"))?;
    if family.name == "devin" && crate::devinstore::store_of(record).is_none() {
        return None;
    }
    let session = session.or_else(|| record.get("session").and_then(Value::as_str)).unwrap_or("");
    let mut reading = match duty.vendor_lines(record, census, pids) {
        Some(lines) => crate::helperdoor::named_reading(family.name, lines),
        None => crate::helperdoor::counted_reading(family.name, duty.vendor_helper_count(record, family.name, census, pids)),
    };
    // A helper's own wait lets it be ended now only while nothing else runs under the seat's processes: a call that does
    // more than wait, whoever's it is, has each of them waited for.
    if reading.helpers.iter().any(|h| h.runs == crate::helperdoor::Runs::Job) {
        let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
        let held = match (pids, census) {
            (Some(pids), _) => pids.to_vec(),
            (None, Some(census)) => seat_pids(duty, record, census, seat),
            (None, None) => duty.live_seat_pids(record, seat),
        };
        if crate::seatmem::job_calls(duty, &held).is_none() {
            for helper in &mut reading.helpers { helper.runs = crate::helperdoor::Runs::Working; }
        }
    }
    Some(DoorOf {
        records_dir: duty.state_root.join("seats"),
        session: session.to_owned(),
        since,
        knobs,
        now,
        source: DoorSource::Counted {
            reading,
            can_refuse_spawn: family.hooks.is_some(),
        },
    })
}

/// Like [`door_of`] when finalizing an already-ended process: skips the live PID census for counted vendor seats whose
/// process is gone (their door record already holds the helpers read while the process lived).
fn door_of_ended(duty: &SeatsDuty, record: &Map<String, Value>, session: Option<&str>) -> Option<DoorOf> {
    if claude_harness(record) {
        return door_of(duty, record, session);
    }
    if crate::census::remote_node(&Value::Object(record.clone())).is_some() { return None; }
    let family = crate::recipe::program_row(record).filter(|f| matches!(f.name, "devin" | "agy"))?;
    let now = record::now_epoch();
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let since = record.get("started_at").and_then(Value::as_f64).unwrap_or(now - 86_400.0);
    let session = session.or_else(|| record.get("session").and_then(Value::as_str)).unwrap_or("");
    Some(DoorOf {
        records_dir: duty.state_root.join("seats"),
        session: session.to_owned(),
        since,
        knobs: crate::helperdoor::Knobs::read(&hs),
        now,
        source: DoorSource::Counted {
            reading: crate::helperdoor::Reading::default(),
            can_refuse_spawn: family.hooks.is_some(),
        },
    })
}

/// Step the door and, when a counted vendor door transitions `Wait -> Cut` with running helpers, tell the seat once
/// beside the per-helper hook notice (`helperdoor::tell`) so helpers in long calls or silent parents also hear it.
/// `pids`: the seat's processes as the caller's own census names them; a look walks no census of its own.
pub(super) fn step_door(duty: &SeatsDuty, seat: &str, pids: &[i32], at: &DoorOf, busy: bool, knobs: crate::helperdoor::Knobs) -> Result<crate::helperdoor::Step, String> {
    let was_wait = at.is_counted()
        && crate::helperdoor::read(&at.records_dir, seat).is_some_and(|d| d.counted && d.phase == crate::helperdoor::Phase::Wait);
    // A Claude Code helper's own transcript is read for its wait only once the seat's tool shells all wait: at least one, as
    // one that waits on a job has its shell there.
    let jobs = !at.is_counted() && crate::seatmem::job_calls(duty, pids).is_some_and(|n| n > 0);
    let res = at.step(seat, busy, knobs, jobs)?;
    if was_wait {
        if let Some(d) = crate::helperdoor::read(&at.records_dir, seat).filter(|d| d.counted && d.phase == crate::helperdoor::Phase::Cut) {
            let left = d.helpers.iter().filter(|h| h.fate == crate::helperdoor::Fate::Running).count();
            if left > 0 {
                if let Some(tell) = &duty.seat_tell {
                    let words = format!(
                        "[ACT] @{seat} your restart's helper wait ended with {left} helper(s) still running; each is told to commit, and the restart fires at {}.",
                        crate::helperdoor::clock(d.until),
                    );
                    let _ = tell(seat, &words, &format!("seats/restart-door-cut/{seat}@{}", d.asked_at as i64));
                }
            }
        }
    }
    Ok(res)
}

impl SeatsDuty {
    /// Live pids of `seat` as the cached process census reads them (for callers passing pids into `HelperCensus::seat_helpers`).
    pub fn live_seat_pids(&self, record: &Map<String, Value>, seat: &str) -> Vec<i32> {
        let census = self.walk_census_cached();
        seat_pids(self, record, &census, seat)
    }

    /// Count running helpers of a counted vendor family (`agy` or `devin`) through the ONE bound `helper_census`
    /// (falling back to `seatmem` in crate-local unit tests). `Err(why)` is UNKNOWN, never 0.
    fn vendor_helper_count(&self, record: &Map<String, Value>, family: &str, census: Option<&crate::census::Census>, pids: Option<&[i32]>) -> Result<usize, String> {
        let owned_pids;
        let pids: &[i32] = match pids {
            Some(p) => p,
            None => {
                let seat = record.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("its record names no seat")?;
                let owned_census;
                let census = match census {
                    Some(c) => c,
                    None => {
                        owned_census = self.walk_census_cached();
                        &owned_census
                    }
                };
                owned_pids = seat_pids(self, record, census, seat);
                &owned_pids
            }
        };
        if let Some(hc) = self.helper_census() {
            return (hc.seat_helpers)(record, pids, &self.proc_root);
        }
        match family {
            "agy" => crate::seatmem::agy_subagents(self, pids),
            "devin" => crate::seatmem::devin_helpers(self, record, pids),
            other => Err(format!("family {other} has no helper census")),
        }
    }

    /// Devin's live IDs are the count itself. Never skip the list on a cached zero or apply agy's age filter to it.
    fn vendor_lines(&self, record: &Map<String, Value>, census: Option<&crate::census::Census>, pids: Option<&[i32]>) -> Option<Result<Vec<Value>, String>> {
        let family = crate::recipe::program_row(record)?.name;
        let Some(lines) = self.helper_lines() else {
            // A count-only front may maintain its own count-only door, never replace known identities with slots.
            let seat = record.get("seat")?.as_str()?;
            return (family == "devin" && crate::helperdoor::read(&self.state_root.join("seats"), seat)
                .is_some_and(|d| d.coming() && d.helpers.iter().any(crate::helperdoor::Helper::named_devin)))
                .then(|| Err("the Devin helper list reader is missing".into()));
        };
        if family == "agy" && self.vendor_helper_count(record, "agy", census, pids) == Ok(0) {
            return Some(Ok(Vec::new()));
        }
        let owned;
        let pids = match pids {
            Some(pids) => pids,
            None => {
                let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
                owned = match census { Some(c) => seat_pids(self, record, c, seat), None => self.live_seat_pids(record, seat) };
                &owned
            }
        };
        Some(lines(record, pids, &self.proc_root).and_then(|rows| {
            // A partial list must not finish a previously observed helper. A later tick can reconcile a race.
            if family == "devin" && self.vendor_helper_count(record, family, census, Some(pids))? > rows.len() {
                return Err("the Devin helper list is shorter than its live count".into());
            }
            Ok(rows)
        }))
    }

    /// How many helpers of the seat run now: asks the ONE bound `census.rs` reader (`helper_census`) across Claude, agy,
    /// and Devin; `None` is UNKNOWN (another family, a remote node, unreadable or missing state, or an unbound census).
    /// A row never advises a relaunch on `None`.
    pub fn helpers_running(&self, record: &Map<String, Value>) -> Option<usize> {
        self.helpers_running_over(record, None)
    }

    pub(crate) fn helpers_running_with_census(&self, record: &Map<String, Value>, census: &crate::census::Census) -> Option<usize> {
        self.helpers_running_over(record, Some(census))
    }

    fn helpers_running_over(&self, record: &Map<String, Value>, census: Option<&crate::census::Census>) -> Option<usize> {
        if crate::census::remote_node(&Value::Object(record.clone())).is_some() {
            return None;
        }
        if claude_harness(record) {
            if let Some(hc) = self.helper_census() {
                return (hc.seat_helpers)(record, &[], &self.proc_root).ok();
            }
            let at = door_of(self, record, None)?;
            let reading = at.reading_summary();
            return reading.unknown().is_none().then_some(reading.helpers.len());
        }
        let family = crate::recipe::program_row(record).map(|f| f.name)?;
        if !matches!(family, "agy" | "devin" | "pi") {
            return None;
        }
        self.vendor_helper_count(record, family, census, None).ok()
    }
}

/// What an ask for a restart meets at the door.
enum Opening {
    /// It is open: no new helper starts, and its bounds run.
    Opened,
    /// Asked for its version alone, it waits for a turn without helpers, and the door stays shut until its days are over.
    Version(String),
    /// Another lead's or expert's restart goes first.
    Lead(String),
}

/// Shipped age (days) before a stale-binary-only restart opens its helper door (1 day).
const VERSION_RESTART_DAYS_DEFAULT: f64 = 1.0;

/// How long a typed exit has to end its process, or show its dialog, before it is taken for declined.
const EXIT_TAKES_S: f64 = 60.0;

/// The switch of the rule that asked this restart, when one did: a newer program on disk, or a newer Orca. Neither is a reason to
/// cut a seat's work.
fn rule_asked(args: &[String]) -> Option<&'static str> {
    if crate::harnessver::asked(args) { return Some(crate::harnessver::ENABLED_KEY); }
    crate::orcaroll::asked(args).then_some(crate::orcaroll::ENABLED_KEY)
}

/// An ask whose only reason is the seat's version or Orca's, not forced by who asked it.
fn version_only(args: &[String]) -> bool { rule_asked(args).is_some() && !args.iter().any(|a| a == "--force") }

/// A stale-binary request can predate this queue if a rest dropped the previous one.
fn first_version_ask(duty: &SeatsDuty, seat: &str, args: &[String], pids: &[i64]) -> Option<f64> {
    if !crate::harnessver::asked(args) { return None; }
    crate::harnessver::asked_since(duty.fleet_global(), seat, pids)
}

fn version_days(duty: &SeatsDuty) -> f64 {
    duty.timings.version_restart_days.unwrap_or(VERSION_RESTART_DAYS_DEFAULT)
}

/// Whether an ask made at `asked` still waits for a moment without helpers, and cuts none. Orca's always does. A
/// newer version's does until it is older than [`VERSION_RESTART_DAYS_DEFAULT`] (1 day; 0 in tests: for ever): a
/// busy lead has no such moment, so from then it takes the ordinary door.
fn holds_for_version(duty: &SeatsDuty, args: &[String], asked: f64, now: f64) -> bool {
    if !version_only(args) { return false; }
    let days = version_days(duty);
    !crate::harnessver::asked(args) || days <= 0.0 || now - asked <= days * 86_400.0
}

// Independent of LONG_TURN_TOLD: the seat's turn may already be old when the move is requested.
const MOVE_TOLD: &str = "move_lead_told";
// When the current `--cwd` target was requested if redirected on top of an already-queued restart.
const MOVE_QUEUED_AT: &str = "move_queued_at";

fn cwd_arg(args: &[String]) -> Option<&str> {
    args.windows(2).find(|p| p[0] == "--cwd").map(|p| p[1].as_str()).filter(|to| !to.is_empty())
}

fn doc_cwd(doc: &Map<String, Value>) -> Option<&str> {
    doc.get("args")
        .and_then(Value::as_array)
        .and_then(|args| args.windows(2).find(|p| p[0].as_str() == Some("--cwd")).and_then(|p| p[1].as_str()))
        .filter(|to| !to.is_empty())
}

/// The first seat that leads `seat` and is not itself.
fn lead_to_tell(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let settings = read_settings_map(&duty.global_dir).unwrap_or_default();
    duty.lead_candidates(record, &|key| settings.get(key).cloned()).into_iter().find(|lead| lead != seat)
}

/// Whether a turn of the seat runs, as its own hooks date it (opened, no end after it): an exit typed now would wait in it.
pub(super) fn turn_runs(duty: &SeatsDuty, record: &Map<String, Value>, now: f64) -> bool {
    let edges = record.get("session").and_then(Value::as_str).and_then(|session| crate::gather::hook_edges(&duty.global_dir, session, now));
    edges.is_some_and(|(_, opened, ended)| opened.is_some_and(|o| ended.is_none_or(|e| e < o)))
}

/// Whether its own hooks date the end of the seat's last turn. An unread record says neither this nor [`turn_runs`].
pub(super) fn turn_over(duty: &SeatsDuty, record: &Map<String, Value>, now: f64) -> bool {
    let edges = record.get("session").and_then(Value::as_str).and_then(|session| crate::gather::hook_edges(&duty.global_dir, session, now));
    edges.is_some_and(|(_, opened, ended)| ended.is_some_and(|e| opened.is_none_or(|o| e >= o)))
}

/// Whether a typed exit did not end its seat: its process lives (the caller's proof), [`EXIT_TAKES_S`] have passed, and the
/// pane, read, asks no exit question. It was answered Stay, or dropped. An asked restart whose question no look ever read
/// ([`crate::relaunchqueue::QUESTION_SEEN`]) is taken for dropped and typed once more
/// ([`crate::relaunchqueue::TYPED_AGAIN`]), only once its turn is over. A version alone types it at each later quiet moment.
fn exit_declined(duty: &SeatsDuty, record: &Map<String, Value>, args: &[String], doc: &Map<String, Value>, screen: &str, now: f64) -> bool {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    (version_only(args) || !doc.contains_key(crate::relaunchqueue::TYPED_AGAIN) && !doc.contains_key(crate::relaunchqueue::QUESTION_SEEN) && turn_over(duty, record, now))
        && now - doc.get(crate::relaunchqueue::TYPED_AT).and_then(Value::as_f64).unwrap_or(0.0) >= EXIT_TAKES_S
        && crate::relaunchstop::exit_dialog(screen, &crate::cliprompt::guarding(&hs), crate::relaunchstop::RELAUNCH_NOW_DIALOG).is_none()
}

/// THE ONE PLACE A WAITING RESTART'S DOOR OPENS, for a fresh ask and for a queued one that has none.
///
/// A SEAT THAT WORKS IS NOT ENDED FOR ITS VERSION ALONE: its door opens only at a moment its turn has ended with no
/// helper and no background work. A newer version's ask older than [`VERSION_RESTART_DAYS_DEFAULT`] (1 day) opens
/// it as any restart does, and its lead is told once; with 0, and for Orca's, it waits however long, and past that
/// many days after the ask (`asked`) its lead is told daily. Leads and experts go one at a time. `busy`: its
/// background work runs. Any other door that is open stays open, `--force` waits for nobody, and a node's drain,
/// which has bounds of its own, for no other lead.
#[allow(clippy::too_many_arguments)] // the seat, its door, who asks in which words, and what the look read
fn open_door(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, at: &DoorOf, ask: crate::helperdoor::Ask<'_>, args: &[String], asked: f64, busy: bool) -> Result<Opening, String> {
    use crate::helperdoor as door;
    let version = holds_for_version(duty, args, asked, at.now);
    let shut = !ask.at_once && (version || door::waiting(&at.records_dir, seat, at.now).is_none());
    if version && (busy || !at.reading_summary().idle() || turn_runs(duty, record, at.now)) {
        let days = version_days(duty);
        let held = ((at.now - asked) / 86_400.0).max(0.0) as i64;
        let (ever, then) = if crate::harnessver::asked(args) && days > 0.0 {
            ("yet", format!("{held} day(s) so far; once the ask is older than {days} day(s), its restart door opens: no new helper starts, and those still running past the door's bounds are cut and continued after it"))
        } else {
            ("ever", format!("{held} day(s) so far; its lead is told from day {days}"))
        };
        return Ok(Opening::Version(format!("asked for its version alone, no helper of it is {ever} cut for that: it restarts at the first moment its turn has ended with no helper and no background work ({then})")));
    }
    let lead = |seat: &str, record: &Map<String, Value>| record.get("role").and_then(Value::as_str) == Some("expert") || super::leads(&duty.global_dir, seat, record);
    let _turn = if shut && !ask.drain && lead(seat, record) {
        let lock = door::leads_lock(&at.records_dir)?;
        let register = duty.register();
        let other = |name: &str| duty.cached_seat_record(&register, name).ok().flatten().is_some_and(|r| lead(name, &r));
        if let Some(first) = door::lead_ahead(&at.records_dir, seat, &other, at.knobs.back_s, at.now)? {
            return Ok(Opening::Lead(format!("the restart of {first} goes first: leads and experts restart one at a time")));
        }
        Some(lock)
    } else {
        None
    };
    let opened = at.open(seat, ask)?;
    // If this vendor cannot refuse a new helper by hook, tell the seat in one line and still count it.
    if shut && !at.can_refuse_spawn() {
        if let Some(tell) = &duty.seat_tell {
            let words = format!(
                "[ACT] @{seat} a restart of this seat was asked by {} (your CLI cannot refuse a new helper by hook): start no new helper; those that run are waited for until {}, then told to commit before the restart fires.",
                ask.by,
                door::clock(opened.until),
            );
            let _ = tell(seat, &words, &format!("seats/restart-door-no-hook/{seat}@{}", opened.asked_at as i64));
        }
    }
    // Its version's ask just outlived its days: whoever leads it hears that helpers may be cut now.
    if shut && !version && version_only(args) {
        if let (Some(tell), Some(lead)) = (&duty.seat_tell, lead_to_tell(duty, seat, record)) {
            let held = ((at.now - asked) / 86_400.0).max(0.0) as i64;
            let words = format!("[FYI] @{lead} {seat} still ran its old version {held} day(s) after the ask, so its restart door is open now: its helpers are waited for, then told to commit, cut and continued after it. `fleet seat status {seat}` shows it.");
            let _ = tell(&lead, &words, &format!("seats/restart-version-open/{seat}@{}", asked as i64));
        }
    }
    Ok(Opening::Opened)
}

/// What the helpers' own files or family census say holds the seat: who runs, or why that is UNKNOWN; None when none runs.
fn helpers_hold(at: &DoorOf) -> Option<String> {
    let found = at.reading_summary();
    (!found.idle()).then(|| found.unknown().unwrap_or_else(|| format!("{} helper(s) of it run", found.helpers.len())))
}

/// Aging permits a version ask to start the ordinary wait, not to skip it. A helper
/// first seen in the exit dialog was not part of the cut that allowed typing the exit.
fn version_dialog_helpers(at: &DoorOf, seat: &str, still_waiting: bool) -> Result<(), String> {
    use crate::helperdoor as door;
    let found = at.reading_summary();
    if let Some(why) = found.unknown() { return Err(why); }
    if found.helpers.is_empty() { return Ok(()); }
    if !still_waiting && door::read(&at.records_dir, seat).is_some_and(|d| {
        if d.session != at.session || d.phase != door::Phase::Cut || at.now < d.until { return false; }
        let waited: std::collections::HashSet<_> = d.helpers.iter().filter(|h| h.fate == door::Fate::Running).map(|h| &h.id).collect();
        found.helpers.iter().all(|h| waited.contains(&h.id))
    }) { return Ok(()); }
    Err(format!("{} helper(s) of it run and their restart wait has not ended", found.helpers.len()))
}

/// What a start's first turn says of the helpers its seat's last process cut ([`crate::helperdoor::first_turn`]); reads only.
pub(super) fn cut_helpers(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: Option<&str>) -> Option<String> {
    let at = door_of_ended(duty, record, session)?;
    // A fold's start beside its live process cuts none of them: they run on there.
    if record.get("session").and_then(Value::as_str).is_some_and(|own| own != at.session) && duty.process_gone(seat, record, &duty.walk_census()).0 == crate::wake::relaunch::ProcessGone::Live { return None; }
    let door = at.ending(crate::helperdoor::read(&at.records_dir, seat), seat);
    crate::helperdoor::first_turn(&door, &at.records_dir)
}

/// The list made final, its seat's process ended and the next not started; a failure is said in the relaunch log.
pub(super) fn door_stopped(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: Option<&str>) -> Option<crate::helperdoor::Door> {
    let at = door_of_ended(duty, record, session)?;
    match at.stopped(seat) {
        Ok(mut door) => {
            if let Some(Err(why)) = duty.program_path.as_deref().map(|path| crate::helperdoor::name_jobs(&at.records_dir, &mut door, path, at.now)) {
                crate::wake::relaunch::append_log(&at.records_dir, seat, &format!("its helpers are not told their lanes' fab jobs: {why}"));
            }
            Some(door)
        }
        Err(why) => { crate::wake::relaunch::append_log(&at.records_dir, seat, &format!("its helper list was not written ({why}); {}", at.fallback_dir_note())); None }
    }
}

/// [`door_stopped`], in the words of the first turn that follows it; from the files alone when the record did not take it.
pub(super) fn final_helpers(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: Option<&str>) -> Option<String> {
    match door_stopped(duty, seat, record, session) {
        Some(door) => crate::helperdoor::first_turn(&door, &duty.state_root.join("seats")),
        None => cut_helpers(duty, seat, record, session),
    }
}

/// Ok when the files or census of `seat`'s helpers read, whoever they name; Err in the words of a count that is UNKNOWN.
fn helpers_read(duty: &SeatsDuty, record: &Map<String, Value>) -> Result<(), String> {
    door_of(duty, record, None).and_then(|at| at.reading_summary().unknown()).map_or(Ok(()), Err)
}

fn past_unread(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, by: &str, now_mode: bool) -> Result<Option<String>, String> {
    let Err(why) = helpers_read(duty, record) else { return Ok(None) };
    let settings = read_settings_map(&duty.global_dir).unwrap_or_default();
    let mut may = owner_names(&settings);
    may.extend(duty.lead_authority(record, &|key| settings.get(key).cloned()));
    // The switch off an account at its wall: that seat's helpers are stopped at the wall whatever is done.
    may.push(crate::helperdoor::WALL_SWITCH.to_owned());
    if !now_mode || !is_one_of(&may, by) {
        return Err(format!("{why}; ending its process could cut a helper nobody listed, so nothing was typed, stopped or started. `fleet seat relaunch {seat}` waits for a reading; only `--now` from the owner or the seat's lead goes past it"));
    }
    Ok(Some(format!("--now by {by} goes past a count of its helpers that did not read: {why}")))
}

/// THE DOOR AT AN END THAT WAITS FOR NOBODY (`--now`, `--no-drain`, a stop, a close, a park, a drain): who runs is listed
/// before the end, so that the next first turn says what became of each, also of one that finished while the process ended.
/// It holds nothing up and refuses nothing: a list that does not write is said in the relaunch log, and the end makes its own.
/// -> the record that stood before, for [`door_kept`].
/// Also called from outside `duty` by the one end no queue holds (crate::healthtick's hung remedy): it waits for nobody
/// and refuses nobody either, but its start still owes a list of what the end cut.
pub(crate) fn door_ending(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, by: &str) -> Option<crate::helperdoor::Door> {
    let records_dir = duty.state_root.join("seats");
    let was = crate::helperdoor::read(&records_dir, seat);
    let Some(at) = door_of(duty, record, None) else { return was };
    // Other background work an ask that still stands had read is not lost by this one, which reads none.
    let work = was.as_ref().filter(|d| d.coming()).and_then(|d| d.work.clone());
    let ask = crate::helperdoor::Ask { by, work: work.as_deref(), at_once: true, drain: false };
    if let Err(why) = at.open(seat, ask) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("its helpers were not listed before its end ({why}); the list is made as it ends"));
    }
    was
}

/// The end [`door_ending`] was opened for did not come: its process runs on, and the record that stood before stands again.
pub(crate) fn door_kept(duty: &SeatsDuty, seat: &str, was: Option<crate::helperdoor::Door>) {
    let records_dir = duty.state_root.join("seats");
    if let Err(why) = crate::helperdoor::kept(&records_dir, seat, was) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("its list of helpers was not put back ({why}); it holds nothing without a queue"));
    }
}

/// The helpers of `seat` that its end would cut, by name, and why it is UNKNOWN whether there are more; both None for one
/// that runs none, or has no helper door.
pub(super) fn would_cut(duty: &SeatsDuty, record: &Map<String, Value>) -> (Option<String>, Option<String>) {
    let Some(at) = door_of(duty, record, None) else {
        return (None, claude_harness(record).then(|| UNLISTED.to_owned()));
    };
    let found = at.reading_summary();
    let named = found.helpers.iter().map(|h| format!("{} ({})", h.what, h.id)).collect::<Vec<_>>().join(", ");
    ((!found.helpers.is_empty()).then(|| format!("{} helper(s) of it run{}: {named}", found.helpers.len(), crate::helperdoor::silent(&found.helpers))), found.unknown())
}

/// What is said of a Claude Code seat that has no door here: on another node, or with no transcript of its session.
const UNLISTED: &str = "whether helpers of it run is UNKNOWN: no transcript of its session is found on this box, so fleet cannot list them";

pub(super) fn door_started(duty: &SeatsDuty, seat: &str, from: f64) -> Option<String> {
    let records_dir = duty.state_root.join("seats");
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    match crate::helperdoor::started(&records_dir, seat, crate::helperdoor::Knobs::read(&hs), from) {
        Ok(door) => door.filter(|d| d.phase == crate::helperdoor::Phase::Started && d.speaks()).map(|d| crate::helperdoor::tally(&d)),
        Err(why) => { crate::wake::relaunch::append_log(&records_dir, seat, &format!("its helpers are not counted: {why}")); None }
    }
}

fn promise_since(hs: &DutyHostSettings<'_>, records_dir: &Path, seat: &str, quiet: f64) -> f64 {
    let knobs = crate::helperdoor::Knobs::read(hs);
    let door_end = crate::helperdoor::read(records_dir, seat)
        .filter(crate::helperdoor::Door::coming)
        .map(|d| d.end(knobs));
    door_end.map_or(quiet, |end| quiet.max(end))
}

/// THE ONE READER of the seat's own background work a draining relaunch waits on, asked at the ask ([`drain_custody`]),
/// at the queue's look ([`SeatsDuty::queued_turn_end`]) and at the exit dialog ([`SeatsDuty::queued_dialog`]): the agent
/// rows of its pane's `tail`, else its session transcript (crate::relaunchqueue::live_work), `own` its processes. Ok when
/// none runs; Err names it, or why that is UNKNOWN.
pub(super) fn background_work(duty: &SeatsDuty, record: &Map<String, Value>, tail: Option<&str>, own: &[i64]) -> Result<(), String> {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    use crate::relaunchqueue as q;
    let records_dir = duty.state_root.join("seats");
    let promise = q::PROMISE_DEFAULT_S;
    let over = promise > 0.0
        && record.get("seat").and_then(Value::as_str).is_some_and(|seat| {
            let Some(doc) = q::read(&records_dir, seat) else { return false };
            if doc.contains_key(q::TAKEN_BACK) { return false; }
            let Some(quiet) = doc.get(q::QUIET_AT).and_then(Value::as_f64) else { return false };
            record::now_epoch() - promise_since(&hs, &records_dir, seat, quiet) >= promise
        });
    let marks: Vec<String> = q::AGENT_MARKS.iter().map(|s| (*s).to_owned()).collect();
    q::live_work(record, tail, &marks, duty.background_census(), Some((&duty.proc_root, own)), over)
}

/// A Claude Code drain's custody, read by the ask and the plan both.
struct Custody {
    host: Box<dyn crate::host::PaneHost>,
    /// The pane its exit goes to.
    handle: String,
    /// The processes that exit ends.
    pids: BTreeMap<i32, Option<u64>>,
    /// What holds the exit: a pane too narrow to read, else the seat's own background work ([`background_work`]; `force`
    /// goes past work that is named, never past a reading that is UNKNOWN); None when nothing does.
    waits: Option<String>,
    /// Whether it is the pane that holds it: neither `force` nor a time that is up goes past that.
    narrow: bool,
    /// What was done to make the pane readable, in words.
    fitted: Option<String>,
}

/// A Claude Code drain's [`Custody`]. Err refuses: no host, or no pane in its custody. NO EXIT GOES WHERE ITS
/// ANSWER CANNOT BE READ: the ask (`fit`) has the host make the pane readable before anything is typed, and one
/// that stays too narrow holds the exit, over `force` too. A plan sizes no pane.
fn drain_custody(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, force: bool, fit: bool) -> Result<Custody, String> {
    let host = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch")?;
    let (handle, pids) = crate::relaunchstop::custody_pane(host.as_ref(), seat, record, census, &duty.proc_root, "fleet seat relaunch").map_err(|why| format!("{why}; nothing was queued"))?;
    let read = if fit { host.tail_readable(&handle, crate::gather::PANE_TAIL_LINES_DEFAULT).ok() } else { pane_tail(duty, host.as_ref(), &handle).map(crate::host::Readable::as_is) };
    let (tail, fitted, narrow) = read.map_or((None, None, None), |r| (Some(r.screen), r.fitted, r.narrow));
    let (own, too_narrow) = (pids.keys().map(|p| i64::from(*p)).collect::<Vec<i64>>(), narrow.is_some());
    let waits = narrow.or_else(|| background_work(duty, record, tail.as_deref(), &own).err().filter(|why| !force || crate::relaunchqueue::unknown(why)));
    Ok(Custody { host, handle, pids, waits, narrow: too_narrow, fitted })
}

/// What a plan says the drain waits on NOW, read by the ask's own readers: a live vendor seat's turn ([`between_turns`]), a
/// live Claude Code seat's own background work ([`drain_custody`]), or a process already gone. Err: the ask would refuse.
#[allow(clippy::too_many_arguments)] // the ask's own words, read as the ask reads them
fn drain_waits(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, liveness: crate::wake::relaunch::ProcessGone, draining: bool, vendor: bool, exit: Option<&str>, force: bool) -> Result<Option<String>, String> {
    use crate::wake::relaunch::ProcessGone;
    match liveness {
        ProcessGone::Gone => Ok(Some("its process is gone, so nothing is waited on: it would start now".to_owned())),
        ProcessGone::Live if draining && vendor => {
            let pids = seat_pids(duty, record, census, seat);
            Ok(vendor_at_rest(duty, record, between_turns(duty, seat), &pids, force).err().map(|why| {
                let at = door_of_with(duty, record, None, Some(census), Some(&pids));
                match at.filter(|_| !force && !vendor_unknown(&why)) {
                    Some(at) => format!("its turn has not ended ({why}), so it would be queued to its turn end with nothing typed: once its restart door is open helpers get {} s to end by themselves (seats.restart_helpers_wait_s), then {} s to commit (seats.restart_helpers_cut_s), then the restart fires", at.knobs.wait_s, at.knobs.cut_s),
                    None => format!("its turn has not ended ({why}), so it would be queued to its turn end with nothing typed"),
                }
            }))
        }
        ProcessGone::Live if draining && exit.is_some() && claude_harness(record) => {
            let Custody { handle, waits, narrow, .. } = drain_custody(duty, seat, record, census, force, false)?;
            let at = door_of(duty, record, None);
            // Its helpers' own files name one the pane and the transcript did not.
            let waits = waits.or_else(|| at.as_ref().filter(|_| !force).and_then(helpers_hold));
            Ok(waits.map(|why| {
                let bounds = match &at {
                    Some(at) if !narrow && !crate::relaunchqueue::unknown(&why) => format!("once its restart door is open they get {} s to end by themselves (seats.restart_helpers_wait_s), then {} s to commit and note where they are (seats.restart_helpers_cut_s), then its exit is typed over them; it is typed sooner once its turn has ended with none running", at.knobs.wait_s, at.knobs.cut_s),
                    _ => "it waits until that reads".to_owned(),
                };
                format!("{why}, so it would be queued with nothing typed into pane {handle}: {bounds}")
            }))
        }
        _ => Ok(None),
    }
}

/// The plan's drain line: its step, and what it waits on now.
fn drain_text_or(how: &str, waits: Option<&str>) -> String {
    waits.map_or_else(|| how.to_owned(), |w| format!("{how}; now: {w}"))
}

#[allow(clippy::too_many_arguments)]
fn join_typed(duty: &SeatsDuty, by: &str, seat: &str, rest: &[String], handle: &str, exit: &str, pids: &BTreeMap<i32, Option<u64>>, force: bool, waits: Option<&str>) -> Option<CliAnswer> {
    use crate::relaunchqueue as q;
    let records_dir = duty.state_root.join("seats");
    let mut typed = q::read(&records_dir, seat).filter(|d| d.get(q::TURN_END).and_then(Value::as_bool) != Some(true))?;
    if q::pids(&typed).into_iter().all(|(p, born)| crate::relaunchstop::ended(&duty.proc_root, p, born)) { return None; }
    let now = q::record(seat, rest, by, "", handle, exit, pids, force);
    let forces = force && typed.get("forced").and_then(Value::as_bool) != Some(true);
    if ["handle", "exit", "pids"].iter().all(|k| typed.get(*k) == now.get(*k)) && (forces || typed.get("args") != now.get("args")) {
        typed.insert("args".into(), json!(rest));
        typed.insert("by".into(), json!(press(duty, by, String::new(), Some(&typed)).0));
        if forces { typed.insert("forced".into(), json!(true)); }
        if let Err(e) = q::write(&records_dir, seat, &typed) {
            return Some(CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: the already typed exit's queue did not update ({e})")));
        }
    }
    let text = |k: &str, or: &str| typed.get(k).and_then(Value::as_str).unwrap_or(or).to_owned();
    let (at, pane, exit) = (text("at", "?"), text("handle", handle), text("exit", exit));
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("a relaunch asked by {by} joins the one queued at {at}: {exit} is already typed into pane {pane}, so nothing more was typed"));
    let until = waits.filter(|_| !force).map(|why| format!("; while {why}, its exit dialog stays unconfirmed until that ends, and `--force` confirms over work that is named")).unwrap_or_default();
    Some(CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: already queued at {at} ({exit} was already typed into pane {pane}), and this ask joins it: nothing more was typed{until}. `fleet seat status {seat}` shows it; {} instead", crate::relaunchstop::cuts_the_turn(seat, Some(&exit)))]))
}

/// A DRAIN HELD BY THE SEAT'S OWN BACKGROUND WORK IS QUEUED, NOT REFUSED.
#[allow(clippy::too_many_arguments)]
fn queue_background_wait(duty: &SeatsDuty, call: &Call<'_>, seat: &str, rest: &[String], handle: &str, exit: &str, pids: &BTreeMap<i32, Option<u64>>, why: &str, version_held: Option<&str>) -> CliAnswer {
    use crate::relaunchqueue as q;
    let records_dir = duty.state_root.join("seats");
    let by = call.caller_text("name").unwrap_or("caller");
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let at = crate::record::epoch_ts(now).unwrap_or_default();
    let queued = q::read(&records_dir, seat).filter(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true)).unwrap_or_default();
    let (whose, at) = press(duty, by, at, Some(&queued));
    let mut doc = q::record(seat, rest, &whose, &at, handle, exit, pids, false);
    let first_asked = || first_version_ask(duty, seat, rest, &pids.keys().map(|p| i64::from(*p)).collect::<Vec<_>>());
    let since = queued.get(q::QUEUED_AT).and_then(Value::as_f64).or_else(first_asked).unwrap_or(now);
    if let Some(told) = queued.get(q::LEAD_TOLD) { doc.insert(q::LEAD_TOLD.into(), told.clone()); }
    doc.insert(q::TURN_END.into(), json!(true));
    doc.insert(q::QUEUED_AT.into(), json!(since));
    doc.insert(q::WAITS.into(), json!(why));
    if let Some(reason) = version_held {
        doc.insert(q::TAKEN_BACK.into(), json!(now));
        doc.insert(q::DOOR_HELD.into(), json!(reason));
    }
    if let Err(e) = q::write(&records_dir, seat, &doc) {
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}, and its queued record did not write ({e}); nothing was typed or queued"));
    }
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by} with nothing typed into pane {handle}: {why}"));
    let ends = if version_held.is_none() && has_an_end(duty, &doc) { " Till its end the seat works on and may start helpers; one that cannot come then is called off, and fleet says so." } else { "" };
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - {why}, so nothing was typed: {exit} would end live background work with its process, or ask what nobody can read. At the first look of the seat waker (bones.seat_wake.look_s) that reads its turn ended, its pane readable and no background work of its own, or, with its restart door open, the door's bounds past (seats.restart_helpers_wait_s, then seats.restart_helpers_cut_s), {exit} is typed into pane {handle}, and it starts again once its process is gone; its first turn then continues each helper that was cut.{ends} `fleet seat status {seat}` shows what it waits on; `--force` types {exit} over background work, never over a reading that is UNKNOWN nor into a pane too narrow to read, and {} instead", crate::relaunchstop::cuts_the_turn(seat, Some(exit)))])
}

/// `fleet seat relaunch <seat>` (no `--now`, no `--no-drain`) over a live seat between turns: its exit is typed into its pane
/// now, and the seat waker starts the seat again once its process is gone (crate::relaunchqueue). Refused, with nothing
/// typed, for a family that is not Claude Code. A seat whose turn runs, `--force` or not (a typed exit cuts it), or whose own
/// background work the exit would end, unless `--force`, is queued with nothing typed ([`queue_background_wait`]); a node's
/// drain, which asks again at its own look, is refused for the work and does not ask for the turn.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_relaunch(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, rest: &[String], exit_text: Option<&str>, force: bool, drain_rest: Option<DrainRest<'_>>) -> CliAnswer {
    let claude = matches!(record.get("harness").and_then(Value::as_str), Some("claude" | "claude-native" | "claude-proxy"));
    let Some(exit) = exit_text.filter(|_| claude) else {
        let pids: Vec<String> = census.by_seat.get(seat).into_iter().flatten().map(|p| format!("pid {p}")).collect();
        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} runs ({}); a relaunch at its turn end types its exit into its pane for its CLI to hold until the turn ends, which only Claude Code is measured to do, and {seat} runs {}, so nothing was typed or started beside it. {} and starts it again",
            if pids.is_empty() { "its process is live by its family's proof".to_owned() } else { pids.join(", ") },
            record.get("harness").and_then(Value::as_str).unwrap_or("an unnamed harness"), crate::relaunchstop::cuts_the_turn(seat, exit_text)));
    };
    let Custody { host, handle, pids, waits, narrow, fitted } = match drain_custody(duty, seat, record, census, force, true) { Ok(found) => found, Err(why) => return CliAnswer::refuse(1, why) };
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    if let Some(said) = &fitted {
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("{said}, before its queued relaunch types"));
    }
    let fitted = fitted.map(|said| format!(" ({said})")).unwrap_or_default();
    let by = call.caller_text("name").unwrap_or("caller");
    // Fleet's own line may be going into this pane (a wake): this press waits it out before it reads whether a turn runs.
    let pane = crate::host::pane_turn(&handle);
    if let Some(joined) = join_typed(duty, by, seat, rest, &handle, exit, &pids, force, waits.as_deref()) { return joined; }
    // Even --force cannot share the box. A node drain asks again itself; the seat waker retries every other press.
    let Some(pane) = pane else {
        let why = crate::host::PANE_BUSY;
        if drain_rest.is_some() {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}; nothing was typed or queued"));
        }
        return queue_background_wait(duty, call, seat, rest, &handle, exit, &pids, why, None);
    };
    let turn = drain_rest.is_none() && turn_runs(duty, record, record::now_epoch()) && between_turns(duty, seat).is_err();
    let waits = waits.or_else(|| turn.then(|| "its turn runs".to_owned()));
    // THE DOOR (crate::helperdoor): from this ask no new helper starts, and work that runs is waited for within its bounds,
    // then told, then cut and continued. A count that does not read, or a record that does not write, is no "none" and no
    // time that is up: the restart stays queued with nothing typed. Nor does either end the hold of a pane too narrow to
    // read: they end the wait for helpers, never the check that what the exit opens can be read.
    let door = door_of(duty, record, None);
    let mut force = force;
    let mut held = None;
    let mut version_held = None;
    let shells = waits.as_deref().and_then(crate::relaunchqueue::shells_in);
    let ask = crate::helperdoor::Ask { by, work: shells.as_deref(), at_once: force, drain: drain_rest.is_some() };
    if let Some(at) = &door {
        let asked = crate::relaunchqueue::read(&at.records_dir, seat).and_then(|q| q.get(crate::relaunchqueue::QUEUED_AT).and_then(Value::as_f64)).unwrap_or(at.now);
        let looked = open_door(duty, seat, record, at, ask, rest, asked, waits.is_some()).and_then(|opening| match opening {
            Opening::Opened => step_door(duty, seat, &seat_pids(duty, record, census, seat), at, waits.is_some() && !narrow, at.knobs.for_exit(force)),
            Opening::Version(why) => { version_held = Some(why.clone()); Ok(crate::helperdoor::Step::Waits(why)) }
            Opening::Lead(why) => Ok(crate::helperdoor::Step::Waits(why)),
        });
        match looked {
            Ok(crate::helperdoor::Step::Due) => force = force || waits.is_some(),
            Ok(crate::helperdoor::Step::Waits(until) | crate::helperdoor::Step::Unread(until)) => held = Some(until),
            Err(why) => held = Some(format!("{}: its restart door did not open ({why})", crate::relaunchqueue::UNKNOWN)),
        }
    }
    if narrow || held.is_some() || waits.as_deref().is_some_and(crate::relaunchqueue::unknown) { force = false; }
    // Its helpers' own files name one the pane and the transcript did not.
    let waits = match (waits, held) { (Some(why), Some(until)) => Some(format!("{why}; {until}")), (None, held) => held, (waits, None) => waits };
    if let Some(why) = waits.filter(|_| !force || turn) {
        // A node's drain asks again at each of its own looks (crate::nodedrain), and its rest is held only while it asks,
        // so it keeps the refusal; every other drain waits in the queue.
        if drain_rest.is_some() {
            return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {why}; its exit would end live background work with its process, or ask what nobody can read, so nothing was typed and nothing was queued. Ask again once that has ended; `--force` queues it over background work that is named, and `--now \"WHY\"` interrupts it now"));
        }
        return queue_background_wait(duty, call, seat, rest, &handle, exit, &pids, &format!("{why}{fitted}"), version_held.as_deref());
    }
    let register = duty.register();
    let duty_holds = DutyHolds { duty, register: &register, now: None, asking: None };
    let drain_holds = drain_rest.map(|drain_rest| DrainHolds {
        inner: DutyHolds { duty, register: &register, now: None, asking: None },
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
    let records_dir = duty.state_root.join("seats");
    let at = UtcTimestamp::now().and_then(|t| crate::record::epoch_ts(t.as_unix_f64())).unwrap_or_default();
    let queued = crate::relaunchqueue::read(&records_dir, seat);
    let replaced = queued.as_ref().and_then(|d| d.get("at").and_then(Value::as_str).map(|a| format!(" (it replaces the relaunch queued at {a})"))).unwrap_or_default();
    let (whose, at) = press(duty, by, at, queued.as_ref());
    let mut doc = crate::relaunchqueue::record(seat, rest, &whose, &at, &handle, exit, &pids, force);
    // Publish at the last gate before the send: after /exit this record is the only way back. A failed
    // write must never leave a still-expirable TURN_END record behind an exit that already went in.
    let mut armed = false;
    let mut ready = |elapsed: f64| {
        if elapsed > TYPE_BUDGET_S { return Err(format!("past its own {}s deadline, so nothing was typed", TYPE_BUDGET_S as i64)); }
        doc.insert(crate::relaunchqueue::TYPED_AT.into(), json!(record::now_epoch()));
        crate::relaunchqueue::write(&records_dir, seat, &doc).map_err(|why| format!("its queued record did not write ({why})"))?;
        armed = true;
        Ok(())
    };
    match gated.type_in_turn(&pane, seat, exit, &mut clock, Some(&mut ready)) {
        crate::host::Typed::Sent => {}
        crate::host::Typed::Held { why, .. } => return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat} is held ({why}); nothing was typed and nothing was queued")),
        crate::host::Typed::Refused(err) | crate::host::Typed::Present(err) => {
            if armed {
                if let Some(old) = &queued {
                    if let Err(why) = crate::relaunchqueue::write(&records_dir, seat, old) {
                        return CliAnswer::refuse(1, format!("fleet seat relaunch: {seat}: {err}; restoring the previous queue failed ({why})"));
                    }
                } else {
                    crate::relaunchqueue::remove(&records_dir, seat);
                }
            }
            return CliAnswer::refuse(1, format!("fleet seat relaunch: nothing was typed into {seat}'s pane {handle}: {err}; nothing was queued"));
        }
    }
    crate::wake::relaunch::append_log(&records_dir, seat, &format!("relaunch queued by {by}: {exit} typed into pane {handle}{}{replaced}", if force { " (--force: its background work is not waited on)" } else { "" }));
    CliAnswer::out(0, vec![format!("fleet seat relaunch: {seat}: queued - {exit} was typed into its pane {handle}{fitted}, and Claude Code takes it at once, mid-turn too: with no background work it ends the process, else it asks its exit question; once its process is gone the seat waker starts it again as `--now` would, within bones.seat_wake.look_s{replaced}. `fleet seat status {seat}` shows it until it fires; {} instead", crate::relaunchstop::cuts_the_turn(seat, exit_text))])
}

/// The names the owner goes by.
fn owner_names(settings: &Map<String, Value>) -> Vec<String> { fleetd_infra::owner_wait::owner_names(settings.get("chat.owner_names")) }

/// Whether `who` is the owner, by any of his names.
pub(super) fn is_the_owner(duty: &SeatsDuty, who: &str) -> bool { is_one_of(&owner_names(&read_settings_map(&duty.global_dir).unwrap_or_default()), who) }

fn is_one_of(names: &[String], who: &str) -> bool { names.iter().any(|name| name.trim().eq_ignore_ascii_case(who)) }

/// Whose press a queue written now is, and when it was made: the asker's, now; but the waker's look that asks a queued one
/// again carries it on, and a press of the owner stays his whoever asks after him.
fn press(duty: &SeatsDuty, by: &str, at: String, queued: Option<&Map<String, Value>>) -> (String, String) {
    let word = |key: &str| queued.and_then(|d| d.get(key)).and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_owned);
    match (word("by"), word("at")) {
        (Some(whose), Some(when)) if by == crate::waketick::SENDER || is_one_of(&owner_names(&read_settings_map(&duty.global_dir).unwrap_or_default()), &whose) => (whose, when),
        _ => (by.to_owned(), at),
    }
}

/// Who a kernel pass's own ask is by ([`SeatsDuty::relaunch_by_kernel`]).
const KERNEL: &str = "fleetd";

/// Whether nobody asked for this restart of `seat` by name: fleet's own passes (its version, its memory, its health) and its
/// move off a walled account ask it, or the seat waker fires what one of those queued. Every other asker reads the answer:
/// a person, an agent, and a node's hold or drain in the name it is given.
fn fleets_own(duty: &SeatsDuty, by: &str, seat: &str) -> bool {
    let own = |who: &str| [KERNEL, crate::helperdoor::WALL_SWITCH].contains(&who);
    own(by) || by == crate::waketick::SENDER
        && crate::relaunchqueue::read(&duty.state_root.join("seats"), seat).is_some_and(|doc| doc.get("by").and_then(Value::as_str).is_some_and(own))
}

/// The name a look at the seat's queue holds beside the seat's own relaunch hold, so that a look and a call-off never cross.
fn queue_hold(seat: &str) -> String { format!("{seat}{}", crate::relaunchqueue::QUEUED) }

/// `fleet seat relaunch <seat> --call-off WHY`: a queued relaunch is taken back, as a rest or a down drops one
/// ([`SeatsDuty::queued_step`]), and with it its restart door, so new helpers may start again. The seat itself, its
/// lead and a seats.manage holder may; the owner's own press is taken back by him alone. One takes back its own
/// press by asking, and another's only by naming when it was made (`--asked-at`), so a press made after the caller
/// last looked is never dropped unseen. Once an exit is typed or the process has ended there is nothing left to
/// take back: the seat would go down with nobody to start it.
fn call_off(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    use crate::relaunchqueue as q;
    let label = "fleet seat relaunch --call-off";
    let (seat, why, named) = match rest {
        [seat, _, why] => (seat.as_str(), why.trim(), None),
        [seat, _, why, flag, at] if flag == "--asked-at" => (seat.as_str(), why.trim(), Some(at.as_str())),
        _ => return CliAnswer::refuse(2, RELAUNCH_USAGE.into()),
    };
    if why.is_empty() || why.starts_with("--") { return CliAnswer::refuse(2, format!("{label}: say why in one line\n{RELAUNCH_USAGE}")); }
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("{label}: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("{label}: the register did not read: {err}")),
    };
    let by = call.caller_text("name").unwrap_or("caller");
    let settings = read_settings_map(&duty.global_dir).unwrap_or_default();
    if let Err(refused) = require_manage(duty, call, label, Some(seat)) {
        if !is_one_of(&duty.lead_authority(&record, &|key| settings.get(key).cloned()), by) { return refused; }
    }
    if let Some(node) = crate::census::remote_node(&Value::Object(record.clone())) {
        return CliAnswer::refuse(1, format!("{label}: {seat} runs on {node}, and its relaunch is queued there: ask this on {node}; nothing was changed"));
    }
    // The queue first, then the seat, as the waker's look takes them.
    let held = duty.hold_relaunch(&queue_hold(seat), by).and_then(|look| Ok((look, duty.hold_relaunch(seat, by)?)));
    let _held = match held {
        Ok(held) => held,
        Err(holder) => return CliAnswer::refuse(1, format!("{label}: the relaunch of {seat} is being worked on now ({holder}), so it was not called off; ask again in a few seconds, `fleet seat status {seat}` shows where it stands")),
    };
    let records_dir = duty.state_root.join("seats");
    let Some(doc) = q::read(&records_dir, seat) else {
        if q::path(&records_dir, seat).try_exists().unwrap_or(true) { return CliAnswer::refuse(1, format!("{label}: the queued relaunch of {seat} did not read, so whose it is is UNKNOWN; nothing was changed")); }
        return CliAnswer::out(0, vec![format!("{label}: no relaunch of {seat} is queued; nothing was changed")]);
    };
    let text = |key: &str| doc.get(key).and_then(Value::as_str).unwrap_or("?");
    let (whose, at) = (text("by"), text("at"));
    let owners = owner_names(&settings);
    if is_one_of(&owners, whose) && !is_one_of(&owners, by) {
        return CliAnswer::refuse(1, format!("{label}: the relaunch of {seat} queued at {at} is {whose}'s own press, and only {whose} takes it back; nothing was changed"));
    }
    let phrase = q::phrase(&doc);
    // Only a process proved to run lets its queue go: once it has ended, the queue is all that brings the seat back.
    let runs: Vec<Result<bool, String>> = q::pids(&doc).into_iter().map(|(pid, born)| crate::relaunchstop::runs(&duty.proc_root, pid, born)).collect();
    if !runs.contains(&Ok(true)) {
        if let Some(why) = runs.into_iter().find_map(Result::err) {
            return CliAnswer::refuse(1, format!("{label}: whether {seat}'s process still runs is UNKNOWN: {why}. If it has ended, this queue is what starts it again, so nothing was changed. {phrase}"));
        }
        return CliAnswer::refuse(1, format!("{label}: too late: {seat}'s process has ended, and this queue is what starts it again; nothing was changed. {phrase}"));
    }
    // A version-only ask whose typed exit was not taken has nothing on its way any more.
    let declined = || {
        let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
        let read = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "relaunch").ok()
            .and_then(|host| host.tail_readable(doc.get("handle").and_then(Value::as_str)?, crate::gather::PANE_TAIL_LINES_DEFAULT).ok())
            .filter(|read| read.narrow.is_none());
        read.is_some_and(|read| exit_declined(duty, &record, &args, &doc, &read.screen, record::now_epoch()))
    };
    if doc.get(q::TURN_END).and_then(Value::as_bool) != Some(true) && !declined() {
        return CliAnswer::refuse(1, format!("{label}: too late: {} is typed into {seat}'s pane, and this queue is what starts it again; nothing was changed. {phrase}", text("exit")));
    }
    match named {
        Some(named) if named != at => return CliAnswer::refuse(1, format!("{label}: the relaunch of {seat} asked at {named} no longer stands: a newer one does, so nothing was changed. {phrase}")),
        None if whose != by => return CliAnswer::refuse(1, format!("{label}: this is {whose}'s press, not yours, so nothing was changed. {phrase}. To take that one back: fleet seat relaunch {seat} --call-off \"WHY\" --asked-at {at}")),
        _ => {}
    }
    let mut line = match take_back(&records_dir, seat, &doc, by, why) { Ok(line) => line, Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")) };
    crate::wake::relaunch::append_log(&records_dir, seat, &line);
    if let (Some(tell), true) = (&duty.seat_tell, by != seat) {
        if let Err(why) = tell(seat, &format!("[FYI] @{seat} {line}"), &format!("seats/relaunch-called-off/{seat}@{at}")) { line.push_str(&format!(". {seat} was not told ({why})")); }
    }
    CliAnswer::out(0, vec![format!("{label}: {seat}: {line}")])
}

/// Drop the seat's queue and its restart door, so that new helpers may start again. -> the line that says so.
fn take_back(records_dir: &Path, seat: &str, doc: &Map<String, Value>, by: &str, why: &str) -> Result<String, String> {
    use crate::relaunchqueue as q;
    q::remove(records_dir, seat);
    if q::path(records_dir, seat).try_exists().unwrap_or(true) { return Err(format!("the queued relaunch of {seat} would not remove, so it still stands: {}", q::path(records_dir, seat).display())); }
    let text = |key: &str| doc.get(key).and_then(Value::as_str).unwrap_or("?");
    let waited = [q::WAITS, "held"].iter().filter_map(|k| doc.get(*k).and_then(Value::as_str)).collect::<Vec<_>>().join("; ");
    let waited = if waited.is_empty() { "its turn to end".to_owned() } else { waited };
    let mut line = format!("its queued relaunch was called off by {by}: {why}. {} asked it at {}, and it still waited for: {waited}. Nothing was ended, and new helpers may start again", text("by"), text("at"));
    match crate::helperdoor::called_off(records_dir, seat, record::now_epoch()) {
        Ok(told) if told.is_empty() => {}
        Ok(told) => line.push_str(&format!(". Helper(s) that were told to stop for it, to be continued by a message to their id: {}", told.join(", "))),
        Err(why) => line.push_str(&format!(". Its list of helpers was not cleared ({why}); it holds nothing without the queue")),
    }
    Ok(line)
}

/// Whether a queued restart of a Claude Code seat is called off once it did not come by its end
/// ([`SeatsDuty::past_its_end`]): one an agent asked, for itself or for a seat it leads. The owner's press and what fleet's
/// own passes ask stay queued.
fn has_an_end(duty: &SeatsDuty, doc: &Map<String, Value>) -> bool {
    let by = doc.get("by").and_then(Value::as_str).unwrap_or("?");
    let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
    ![KERNEL, crate::helperdoor::WALL_SWITCH, crate::waketick::SENDER].contains(&by) && !is_the_owner(duty, by) && rule_asked(&args).is_none() && !crate::relaunchqueue::is_fresh_start(doc)
}

/// Pass-scoped scratch state for [`SeatsDuty::queued_relaunches`]: shares ONE cached read-only census, ONE
/// [`BeaconFactsPass`], and ONE redraw-wait budget (`fit_wait_left`, [`crate::host::READABLE_WAIT`]) across every
/// waiting seat (so N stuck narrow panes never stall a waker tick for 2*N seconds), and walks a fresh uncached census
/// lazily only when a queued PID has actually ended.
struct QueuedPass {
    turn_census: Option<crate::census::Census>,
    facts_pass: Option<crate::duty::BeaconFactsPass>,
    fresh_census: Option<crate::census::Census>,
    fit_wait_left: std::time::Duration,
}

impl Default for QueuedPass {
    fn default() -> Self {
        Self { turn_census: None, facts_pass: None, fresh_census: None, fit_wait_left: crate::host::READABLE_WAIT }
    }
}

/// Read `handle` for the waker pass, spending from `pass.fit_wait_left` only when a fit or narrow hold occurred.
fn tail_readable_in_pass(host: &dyn crate::host::PaneHost, handle: &str, lines: usize, pass: &mut QueuedPass) -> Result<crate::host::Readable, crate::host::HostError> {
    let started = std::time::Instant::now();
    let res = host.tail_readable_within(handle, lines, pass.fit_wait_left);
    if let Ok(read) = &res {
        if read.fitted.is_some() || read.narrow.is_some() {
            pass.fit_wait_left = pass.fit_wait_left.saturating_sub(started.elapsed());
        }
    }
    res
}

pub(super) fn own_turn_over_for(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, now: f64) -> bool {
    if !claude_harness(record) || crate::census::remote_node(&Value::Object(record.clone())).is_some() {
        return false;
    }
    let session = census.rows.iter().find(|r| r.seat.as_deref() == Some(seat) && !r.child)
        .and_then(|r| r.session.as_deref())
        .or_else(|| record.get("session").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let Some(session) = session else { return false };
    let tail_bytes = crate::gather::TRANSCRIPT_TAIL_BYTES_DEFAULT;
    let write_s = crate::working::WORKING_WRITE_DEFAULT_S;
    crate::gather::own_turn_over(&duty.global_dir, session, now, record, crate::working::Bars { write_s, tail_bytes })
}

fn helpers_wait_phrase(n: usize, until: &str, shells: Option<&str>) -> String {
    let word = if n == 1 { "helper" } else { "helpers" };
    let shells_note = shells.map(|s| format!("; shell {s}")).unwrap_or_default();
    let count_prefix = format!("{n} helper(s) of it run");
    if let Some(rest) = until.strip_prefix(&count_prefix) {
        format!("its turn has ended; waits for {n} {word}{rest}{shells_note}, so nothing was typed; its exit is typed at the first look that reads none, or past that")
    } else if until.is_empty() {
        format!("its turn has ended; waits for {n} {word}{shells_note}, so nothing was typed; its exit is typed at the first look that reads none, or past that")
    } else {
        format!("its turn has ended; waits for {n} {word}; {until}{shells_note}, so nothing was typed; its exit is typed at the first look that reads none, or past that")
    }
}

impl SeatsDuty {
    /// The relaunch of `seat` that does not wait for its turn to end, as its family takes it ([`crate::relaunchstop::at_once`]).
    pub fn relaunch_at_once(&self, seat: &str, record: Option<&Map<String, Value>>) -> String {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        crate::relaunchstop::at_once(seat, record.and_then(|r| crate::relaunchstop::exit_text(r, &hs)).as_deref())
    }

    /// Hold `seat` for one relaunch asked by `by` -> the hold, released when it drops, or who holds it now.
    pub(crate) fn hold_relaunch(&self, seat: &str, by: &str) -> Result<Underway, String> {
        let mut held = self.relaunching.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(holder) = held.get(seat) { return Err(holder.clone()); }
        let at = UtcTimestamp::now().and_then(|t| crate::record::epoch_ts(t.as_unix_f64())).unwrap_or_default();
        held.insert(seat.to_owned(), format!("{by} at {at}"));
        Ok(Underway { held: Arc::clone(&self.relaunching), seat: seat.to_owned() })
    }

    /// [`Self::hold_relaunch`] for one that starts the seat: refused too while another fleetd's relaunch of it is under way
    /// ([`crate::wake::relaunch::begun_elsewhere`]), which this one's memory does not know.
    pub(super) fn hold_start(&self, seat: &str, by: &str) -> Result<Underway, String> {
        let held = self.hold_relaunch(seat, by)?;
        crate::wake::relaunch::begun_elsewhere(&self.state_root.join("seats"), seat, &self.proc_root).map_or(Ok(held), Err)
    }

    /// Whether a start, stop or relaunch of `seat` is already underway in this fleetd or another one.
    pub(crate) fn start_held(&self, seat: &str) -> bool {
        self.relaunching.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(seat)
            || crate::wake::relaunch::begun_elsewhere(&self.state_root.join("seats"), seat, &self.proc_root).is_some()
    }

    /// The window a relaunch had asked for when its fleetd was replaced, put on the record as that relaunch's own end would
    /// have -> its line; None while no process of it stands. Its helpers are counted from the record
    /// ([`Self::count_helpers`]).
    fn adopt_opened(&self, seat: &str, record: &Map<String, Value>, opening: &crate::wake::relaunch::Opening, census: &crate::census::Census) -> Option<String> {
        let (handle, proven) = crate::wake::rebind::opened_window(census, &self.proc_root, seat, opening)?;
        let pid = proven.pid;
        let role = start_role(self, seat, record);
        let started = crate::rehome::Started::on(record);
        // No caller proved this start: a fleetd that died mid-relaunch left no attestation to carry, so the record keeps
        // the `opened_by` its last proven start wrote.
        let launch = crate::wake::rebind::Launch { handle: &handle, pane_key: None, by: "relaunch", asked_by: None, session: opening.session.as_deref(), role: role.as_deref(), started: started.as_ref() };
        let recorded = crate::wake::rebind::record_start_with_release(&self.register(), seat, record, &launch, Some(proven), opening.release_commit.as_deref());
        if opening.carried { carry_consumed(self, seat); }
        crate::relaunchqueue::remove(&self.state_root.join("seats"), seat);
        let mut line = format!("its new window had opened (handle={handle}, pid {pid}), so nothing more was started");
        if let Err(why) = recorded {
            line += &format!("; its record did not take it: {why}; `fleet seat rebind {seat} --apply` binds it");
        } else {
            let cwd = census.rows.iter().find(|row| row.pid == pid).and_then(|row| row.cwd.as_deref());
            if let Some(note) = super::start::join_opened(self, seat, record, opening.session.as_deref(), cwd) {
                line += &format!("; {note}");
            }
        }
        let overlap = opening.before.iter().any(|(pid, born)| !crate::relaunchstop::ended(&self.proc_root, *pid, Some(*born)));
        if overlap {
            line += "; ITS OLD WINDOW STILL STANDS: look at it, and close it yourself once you do not need it";
        }
        if let Some(turn) = &opening.typed_turn {
            // opened_window proved this row against the process's current birth in this very census.
            let recovered = census.rows.iter().find(|row| row.pid == pid).filter(|_| overlap).map(|row| (pid, row.starttime));
            line += &format!("; {}", arm_typed_turn_for(self, seat, &handle, turn, recovered));
        }
        if let Some(watch) = arm_prompt_answer(self, seat, &handle, record) { line += &format!("; {watch}"); }
        Some(line)
    }

    pub fn relaunch_by_kernel(&self, seat: &str, args: &[String]) -> (Option<i32>, String) {
        let rest: Vec<String> = std::iter::once(seat.to_owned()).chain(args.iter().cloned()).collect();
        let ans = as_kernel(KERNEL, |call| relaunch_with(self, call, &rest, RelaunchAnswer::AtEnd, Asked::Now));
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
        crate::wake::relaunch::replay_lost(&records_dir, &reg, &self.proc_root, || self.walk_census(), |seat, record, opening, census| self.adopt_opened(seat, record, opening, census), |_s, args| {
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
        let mut said = self.count_helpers(&records_dir);
        let seats = crate::relaunchqueue::queued_seats(&records_dir);
        if seats.is_empty() { return said; }
        let mut pass = QueuedPass::default();
        said.extend(seats.iter().filter_map(|seat| self.queued_step(call, &records_dir, seat, &mut pass)));
        said
    }

    /// Who came back after each restart (crate::helperdoor::count), said once in the seat's relaunch log when it is settled.
    fn count_helpers(&self, records_dir: &Path) -> Vec<String> {
        crate::helperdoor::counting(records_dir).into_iter().filter_map(|seat| {
            let record = self.cached_seat_record(&self.register(), &seat).ok().flatten()?;
            let mut door = crate::helperdoor::read(records_dir, &seat)?;
            // The start went in and fleetd ended before it said so: the seat's record names a start after the stop, and it runs.
            if door.phase == crate::helperdoor::Phase::Stopped {
                let at = record.get("started_at").and_then(Value::as_f64).filter(|at| *at > door.until)?;
                if self.process_gone(&seat, &record, &self.walk_census_cached()).0 != crate::wake::relaunch::ProcessGone::Live { return None; }
                let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
                door = crate::helperdoor::started(records_dir, &seat, crate::helperdoor::Knobs::read(&hs), at).ok().flatten()?;
            }
            if door.counted {
                let census = self.walk_census_cached();
                if self.process_gone(&seat, &record, &census).0 != crate::wake::relaunch::ProcessGone::Live {
                    return None;
                }
                let family = crate::recipe::program_row(&record).map(|f| f.name).unwrap_or("vendor");
                // An agy helper counts as running after the start only by a record of its own written since: what the old process
                // left unfinished is not running.
                let after = match (family == "agy").then(|| self.vendor_lines(&record, Some(&census), None)).flatten() {
                    Some(lines) => {
                        let (since, now) = (door.started_at.unwrap_or(door.until).floor(), record::now_epoch());
                        lines.map(|lines| lines.iter().filter(|h| h["age_s"].as_f64().is_some_and(|age| now - age >= since)).count())
                    }
                    None => self.vendor_helper_count(&record, family, Some(&census), None),
                };
                let line = match crate::helperdoor::count_counted(records_dir, &seat, after, record::now_epoch()) {
                    Ok(line) => line?,
                    Err(why) => format!("its helpers were not counted: {why}"),
                };
                crate::wake::relaunch::append_log(records_dir, &seat, &line);
                return Some(format!("{seat}: {line}"));
            }
            // A `--fresh` start goes on in another conversation: a helper begun again stands there.
            let own = record.get("session").and_then(Value::as_str).filter(|s| *s != door.session);
            let dirs: Vec<PathBuf> = [Some(door.session.as_str()), own].into_iter().flatten().filter_map(|s| crate::helperdoor::helpers_dir(&record, s)).collect();
            if dirs.is_empty() { return None; }
            let line = match crate::helperdoor::count(records_dir, &seat, &dirs, record::now_epoch()) { Ok(line) => line?, Err(why) => format!("its helpers were not counted: {why}") };
            crate::wake::relaunch::append_log(records_dir, &seat, &line);
            Some(format!("{seat}: {line}"))
        }).collect()
    }

    /// crate::relaunchqueue's step for one seat (its module doc): confirm the exit dialog, start the seat once its queued
    /// process is gone, drop a queue another start overtook, or leave it standing and say why once.
    fn queued_step(&self, call: &Call<'_>, records_dir: &Path, seat: &str, pass: &mut QueuedPass) -> Option<String> {
        use crate::relaunchqueue as q;
        use crate::wake::relaunch::{append_log, valid_relaunch_args, ProcessGone};
        let say = |line: String| { append_log(records_dir, seat, &line); Some(format!("{seat}: {line}")) };
        // Held for the whole look: what it read is what it writes back or fires, never a relaunch called off meanwhile.
        let Ok(_look) = self.hold_relaunch(&queue_hold(seat), crate::waketick::SENDER) else { return None };
        let Some(doc) = q::read(records_dir, seat) else {
            // Its exit may already be typed, so a queue whose file did not read is kept: dropped, the seat goes down and stays
            // down. One that is gone was fired or dropped by another hand. Only one that reads and is no queue is removed.
            match fleetd_infra::fs::read_regular(&q::path(records_dir, seat)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => return Some(format!("{seat}: its queued relaunch did not read ({e}), so it stays queued and nothing was done")),
                Ok(_) => {}
            }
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
        // THE SAME FOR A SEAT STOPPED ON PURPOSE: `fleet seat stop` leaves its mark and removes the queue itself
        // (duty/lifecycle.rs `seat_stop`); this look drops one that outlives the removal — queued before the stop,
        // or written by a hand in between — since firing it would bring the seat back the stop put down.
        if crate::wake::rest::stop_words(&record).is_some() {
            q::remove(records_dir, seat);
            return say(format!("its queued relaunch was dropped: the seat was stopped on purpose after it was queued; `fleet seat resume {seat}` starts it again on purpose"));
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
        if let Some(why) = crate::wake::policy::standing_rest(&rested, seat, now, keep, &crate::wake::rest::owner_names(&self.global_dir)) {
            q::remove(records_dir, seat);
            return say(format!("its queued relaunch was dropped: {why}"));
        }
        let queued = q::pids(&doc);
        if queued.is_empty() {
            q::remove(records_dir, seat);
            return say("its queued relaunch named no process, so it was removed".to_owned());
        }
        if queued.iter().any(|(pid, born)| !crate::relaunchstop::ended(&self.proc_root, *pid, *born)) {
            let mut doc = doc;
            // An exit typed on the first, quiet look has no waiting record. Date it before either
            // kind of Stay can turn it into one. This also repairs queues already left waiting.
            if version_only(&args) && doc.get(q::QUEUED_AT).and_then(Value::as_f64).is_none() {
                let typed = doc.get(q::TYPED_AT).and_then(Value::as_f64).unwrap_or(now);
                let since = first_version_ask(self, seat, &args, &queued.iter().map(|(p, _)| i64::from(*p)).collect::<Vec<_>>());
                doc.insert(q::QUEUED_AT.into(), json!(since.map_or(typed, |t| t.min(typed))));
                if let Err(why) = q::write(records_dir, seat, &doc) {
                    return say(format!("its version restart stays queued: the time it was asked did not write ({why})"));
                }
            }
            if doc.get(q::TURN_END).and_then(Value::as_bool) == Some(true) {
                // A RESTART ASKED BY A RULE ASKS ITS RULE AGAIN. Only while nothing is typed: past that the queue is what starts
                // the seat again.
                if let Some(key) = rule_asked(&args).filter(|_| doc.get("by").and_then(Value::as_str) == Some(KERNEL)) {
                    use crate::host::Settings;
                    match (DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).flag(key) {
                        Ok(true) => {}
                        Ok(false) => {
                            q::remove(records_dir, seat);
                            let told = crate::helperdoor::called_off(records_dir, seat, now).unwrap_or_default();
                            let mut line = format!("its queued relaunch was dropped: {key}, the rule that asked it, is off");
                            if !told.is_empty() {
                                line.push_str(&format!(". Helper(s) that were told to stop for it, to be continued by a message to their id: {}", told.join(", ")));
                                let at = doc.get("at").and_then(Value::as_str).unwrap_or("?");
                                if let Some(tell) = &self.seat_tell {
                                    if let Err(why) = tell(seat, &format!("[FYI] @{seat} {line}"), &format!("seats/relaunch-called-off/{seat}@{at}")) { line.push_str(&format!(". {seat} was not told ({why})")); }
                                }
                            }
                            return say(line);
                        }
                        Err(why) => return self.queued_held(records_dir, seat, doc, &format!("whether {key}, the rule that asked it, still asks is UNKNOWN: {why}, so nothing was typed or dropped")),
                    }
                }
            }
            // Before the promise's clock: a door opened by this look holds the word for as long as its bounds run.
            let shut = match self.queued_door(records_dir, seat, &record, &mut doc, &args, now) {
                Ok(shut) => shut,
                Err(why) => return self.queued_held(records_dir, seat, doc, &format!("its restart door did not open ({why})")),
            };
            if let Some(line) = self.promise_step(records_dir, seat, &record, &mut doc, pass, now) { return say(line); }
            // One held behind the door is not told to end its turn: nothing comes of it yet.
            if shut.is_none() { if let Some(line) = self.tell_long_turn(records_dir, seat, &record, &mut doc, now) { return say(line); } }
            if doc.get(q::TURN_END).and_then(Value::as_bool) == Some(true) {
                let bounded = claude_harness(&record) && has_an_end(self, &doc);
                let went = match shut {
                    Some(Opening::Lead(why)) => self.queued_held(records_dir, seat, doc, &why),
                    Some(Opening::Version(why)) => self.queued_turn_end(call, records_dir, seat, doc, &args, &record, pass, Some(why)),
                    _ => self.queued_turn_end(call, records_dir, seat, doc, &args, &record, pass, None),
                };
                let left = bounded.then(|| q::read(records_dir, seat)).flatten();
                return left.and_then(|doc| self.past_its_end(records_dir, seat, &doc, now)).map_or(went, say);
            }
            return self.queued_dialog(records_dir, seat, &doc, &record, pass);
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
                // The refused start may have written on the queue (`keep_home_line`).
                let doc = q::read(records_dir, seat).unwrap_or(doc);
                self.queued_held(records_dir, seat, doc, &format!("its process ended and the start was refused: {why}"))
            }
        }
    }

    /// A queued ask that waits with nothing typed and has no open door gets one at this look, its bounds counted from here: one
    /// asked before the door was built, or one held shut until now, whose word is then given anew. A word taken back after its
    /// door's bounds stays taken back. -> what holds the door shut, if anything does.
    fn queued_door(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, args: &[String], now: f64) -> Result<Option<Opening>, String> {
        use crate::relaunchqueue as q;
        let turn_end = doc.get(q::TURN_END).and_then(Value::as_bool) == Some(true);
        let waits = if claude_harness(record) {
            turn_end && doc.contains_key(q::WAITS)
        } else {
            turn_end && !doc.contains_key(q::REFUSED_AT)
        };
        let asked = doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or(now);
        let version = holds_for_version(self, args, asked, now);
        if !waits || !version && doc.contains_key(q::TAKEN_BACK) && !doc.contains_key(q::DOOR_HELD) { return Ok(None); }
        let pids: Vec<i32> = q::pids(doc).into_iter().map(|(p, _)| p).collect();
        let Some(at) = door_of_with(self, record, None, None, (!pids.is_empty()).then_some(pids.as_slice()))
            .filter(|at| version || crate::helperdoor::waiting(&at.records_dir, seat, at.now).is_none())
        else { return Ok(None) };
        let shells = doc.get(q::WAITS).and_then(Value::as_str).and_then(q::shells_in);
        let ask = crate::helperdoor::Ask { by: doc.get("by").and_then(Value::as_str).unwrap_or("?"), work: shells.as_deref(), at_once: args.iter().any(|a| a == "--force"), drain: false };
        match open_door(self, seat, record, &at, ask, args, asked, true)? {
            Opening::Opened => {
                q::give_word_anew(records_dir, seat, doc)?;
                crate::wake::relaunch::append_log(records_dir, seat, "its restart door opened: its helpers are waited for (seats.restart_helpers_wait_s), then told to commit while no new one starts (seats.restart_helpers_cut_s)");
                Ok(None)
            }
            Opening::Version(why) => { self.hold_version(records_dir, seat, record, doc, &why, asked, now)?; Ok(Some(Opening::Version(why))) }
            Opening::Lead(why) => { self.hold_door(records_dir, seat, doc, &why)?; Ok(Some(Opening::Lead(why))) }
        }
    }

    /// A version-only ask held behind a seat's work promises nothing, so its word is taken back at once and nothing pauses for
    /// it; a door an earlier look left open goes. The seat hears once a day that it waits, and past
    /// [`VERSION_RESTART_DAYS_DEFAULT`] (1 day) its lead does.
    #[allow(clippy::too_many_arguments)] // the queue, its seat and the look's reading
    fn hold_version(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, why: &str, asked: f64, now: f64) -> Result<(), String> {
        use crate::relaunchqueue as q;
        let mut dirty = false;
        if !doc.contains_key(q::TAKEN_BACK) {
            doc.insert(q::TAKEN_BACK.into(), json!(now));
            dirty = true;
        }
        if doc.get(q::DOOR_HELD).and_then(Value::as_str) != Some(why) {
            doc.insert(q::DOOR_HELD.into(), json!(why));
            dirty = true;
        }
        if dirty { q::write(records_dir, seat, doc)?; }
        crate::helperdoor::called_off(records_dir, seat, now)?;
        if now - doc.get(q::SAID_AT).and_then(Value::as_f64).unwrap_or(0.0) < 86_400.0 { return Ok(()); }
        let Some(tell) = &self.seat_tell else { return Ok(()) };
        let day = (now / 86_400.0) as i64;
        if tell(seat, &format!("[FYI] @{seat} a restart of this seat for a newer version waits: {why}. Nothing is owed."), &format!("seats/restart-version-held/{seat}@{day}")).is_err() { return Ok(()); }
        if now >= asked + version_days(self) * 86_400.0 {
            if let Some(lead) = lead_to_tell(self, seat, record) {
                let _ = tell(&lead, &format!("[FYI] @{lead} {seat} still runs its old version: {why}. `fleet seat status {seat}` shows the queue."), &format!("seats/restart-version-held/{seat}@{day}/lead"));
            }
        }
        doc.insert(q::SAID_AT.into(), json!(now));
        q::write(records_dir, seat, doc)
    }

    fn hold_door(&self, records_dir: &Path, seat: &str, doc: &mut Map<String, Value>, why: &str) -> Result<(), String> {
        use crate::relaunchqueue as q;
        if doc.get(q::DOOR_HELD).and_then(Value::as_str) == Some(why) { return Ok(()); }
        doc.insert(q::DOOR_HELD.into(), json!(why));
        q::write(records_dir, seat, doc)
    }

    #[allow(clippy::too_many_arguments)]
    fn queued_turn_end(&self, call: &Call<'_>, records_dir: &Path, seat: &str, mut doc: Map<String, Value>, args: &[String], record: &Map<String, Value>, pass: &mut QueuedPass, shut: Option<String>) -> Option<String> {
        use crate::relaunchqueue as q;
        let drain_s = self.timings.relaunch_drain_s.unwrap_or(crate::relaunchstop::RELAUNCH_DRAIN_DEFAULT_S);
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let since = doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or(now);
        let census = pass.turn_census.get_or_insert_with(|| self.walk_census_cached());
        let facts_pass = pass.facts_pass.get_or_insert_with(|| self.beacon_facts_pass());
        let own: Vec<i32> = q::pids(&doc).into_iter().map(|(p, _)| p).collect();
        let is_claude = claude_harness(record);
        let door_active = if is_claude { doc.contains_key(q::WAITS) } else { !doc.contains_key(q::REFUSED_AT) };
        // The door's bounds run whatever the turn does (a lead's helpers read as its turn): past them a Claude turn that
        // still runs is ended by its hook and the exit typed after it, and a vendor CLI fires at its own turn end.
        let door_slot = door_active
            .then(|| door_of_with(self, record, None, Some(census), (!own.is_empty()).then_some(own.as_slice())))
            .flatten();
        let door = door_slot.as_ref().filter(|at| crate::helperdoor::read(&at.records_dir, seat).is_some_and(|d| d.coming()));
        let force = args.iter().any(|a| a == "--force");
        let held = door.map(|_| seat_pids(self, record, census, seat)).unwrap_or_default();
        let look = |busy: bool| door.map(|at| step_door(self, seat, &held, at, busy, at.knobs.for_exit(force)));
        let (mut over, mut until, mut unread, mut busy_held) = (false, shut.clone().unwrap_or_default(), None, false);
        match look(true) {
            None => {}
            Some(Ok(crate::helperdoor::Step::Due)) => over = true,
            Some(Ok(crate::helperdoor::Step::Waits(words))) => {
                busy_held = !words.contains("helper(s) of it run");
                until = words;
            }
            Some(Ok(crate::helperdoor::Step::Unread(why))) => unread = Some(why),
            Some(Err(why)) => until = format!("its restart door did not read ({why})"),
        }
        if let Some(why) = unread {
            self.tell_unread(records_dir, seat, record, &mut doc, &why);
            return self.queued_held(records_dir, seat, doc, &format!("its time is up, and {why}. That is never read as none, so nothing was typed and nothing ended; only `fleet seat relaunch {seat} --now \"WHY\"` from the owner or its lead goes past it"));
        }
        let own_turn_ended = own_turn_over_for(self, seat, record, census, now);
        let turn_open = !own_turn_ended && between_turns_with(self, seat, census, facts_pass).is_err() && !cli_turn_closed(self, record, &own);
        // No exit goes into a running turn, whatever the door says: one that still runs at the end is ended by the seat's own
        // hook between two tool calls ([`q::ends_turn`]), and a later look types the exit.
        let ends = over && is_claude && turn_open && turn_runs(self, record, now);
        if doc.contains_key(q::ENDS_TURN) != ends {
            if ends { doc.insert(q::ENDS_TURN.into(), json!(true)); } else { doc.remove(q::ENDS_TURN); }
            if let Err(why) = q::write(records_dir, seat, &doc) { return self.queued_held(records_dir, seat, doc, &format!("whether its turn is to end now did not write ({why})")); }
        }
        if ends { return self.queued_held(records_dir, seat, doc, "its time is up, so its turn ends after the tool call it is in, and then its exit is typed"); }
        if turn_open && (!over || !is_claude || doc.contains_key(q::TYPED_AGAIN)) {
            if !is_claude {
                self.tell_stalled_move(records_dir, seat, record, &mut doc, args, now);
            }
            let helpers_lead = until.contains("helper(s) of it run");
            let hold = if until.is_empty() {
                "its turn has not ended".to_owned()
            } else if helpers_lead {
                format!("{until}, so its turn has not ended")
            } else {
                format!("its turn has not ended; {until}")
            };
            if now - since <= drain_s {
                return self.queued_held(records_dir, seat, doc, &hold);
            }
            let live = q::pids(&doc).into_iter().filter(|(p, born)| !crate::relaunchstop::ended(&self.proc_root, *p, *born)).map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
            let (lead, bound) = if helpers_lead {
                (hold, String::new())
            } else {
                ("its turn has not ended".to_owned(), if until.is_empty() { until } else { format!("; {until}") })
            };
            let why = format!("{lead} within {}s and its pid {live} still runs, so nothing was typed, stopped or started; it stays queued and fires at its next turn end{bound} ({})", drain_s as i64, crate::relaunchstop::cuts_the_turn(seat, doc.get("exit").and_then(Value::as_str).filter(|x| !x.is_empty())));
            return self.queued_held(records_dir, seat, doc, &why);
        }
        if !over { stamp_quiet(records_dir, seat, &mut doc, now); }
        if !doc.contains_key(q::WAITS) {
            let past = over || force;
            let work = vendor_at_rest(self, record, Ok(()), &own, force)
                .or_else(|why| if past && !vendor_unknown(&why) { Ok(()) } else { Err(why) });
            let work = work.and_then(|()| {
                shut.as_ref()
                    .and_then(|_| door_of_with(self, record, None, Some(census), (!own.is_empty()).then_some(own.as_slice())))
                    .as_ref()
                    .and_then(helpers_hold)
                    .map_or(Ok(()), Err)
            });
            let work = work
                .map_err(|why| if until.is_empty() { why } else { format!("{why}; {until}") })
                .and_then(|()| match (!over).then(|| look(false)).flatten() {
                    None | Some(Ok(crate::helperdoor::Step::Due)) => Ok(()),
                    Some(Ok(crate::helperdoor::Step::Waits(why) | crate::helperdoor::Step::Unread(why))) => Err(why),
                    Some(Err(why)) => Err(format!("its restart door did not read ({why})")),
                });
            if let Err(why) = work {
                let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
                if vendor_unknown(&why) && (over || now - since > crate::helperdoor::Knobs::read(&hs).wait_s) {
                    self.tell_unread(records_dir, seat, record, &mut doc, &why);
                }
                let held = match self.helpers_running_with_census(record, census).filter(|&n| n > 0) {
                    Some(n) => {
                        let word = if n == 1 { "helper" } else { "helpers" };
                        let tail = if !until.is_empty() { ", or past that" } else { "" };
                        format!("its turn has ended; waits for {n} {word} ({why}), so nothing was typed; it fires at the first look that reads none{tail}")
                    }
                    None => format!("its turn has ended, and {why}, so nothing was typed; it fires at the first look that reads none"),
                };
                return self.queued_held(records_dir, seat, doc, &held);
            }
        }
        // What held it is read again first, as the ask reads it ([`drain_custody`]): a pane still too narrow to read, whatever
        // the time or `--force` says, then its own background work by the one reader. While either holds, a look does
        // nothing more. The time, and `--force`, go past work that is named; with none, its helpers' files must say so too.
        if doc.contains_key(q::WAITS) {
            let own: Vec<i64> = q::pids(&doc).into_iter().map(|(p, _)| i64::from(p)).collect();
            let read = doc.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).and_then(|handle| {
                resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch").ok().and_then(|host| tail_readable_in_pass(host.as_ref(), handle, crate::gather::PANE_TAIL_LINES_DEFAULT, pass).ok())
            });
            let (tail, fitted, narrow) = read.map_or((None, None, None), |r| (Some(r.screen), r.fitted, r.narrow));
            if let Some(said) = fitted {
                crate::wake::relaunch::append_log(records_dir, seat, &format!("{said}, before its queued relaunch types"));
            }
            // A lost exit's second typing never goes over a person's answer: the question stands now, or a look read it.
            if doc.contains_key(q::TYPED_AGAIN) {
                let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
                let handle = doc.get("handle").and_then(Value::as_str).unwrap_or("?").to_owned();
                if tail.as_deref().is_some_and(|screen| crate::relaunchstop::exit_dialog(screen, &crate::cliprompt::guarding(&hs), crate::relaunchstop::RELAUNCH_NOW_DIALOG).is_some()) {
                    doc.insert(q::QUESTION_SEEN.into(), json!(true));
                    return self.queued_held(records_dir, seat, doc, &format!("its pane {handle} shows the exit question, so nothing was typed; a person looks at the pane"));
                }
                if doc.contains_key(q::QUESTION_SEEN) {
                    return self.queued_held(records_dir, seat, doc, &format!("its exit was typed and its turn has ended, but its process still runs and pane {handle} shows no exit question fleet reads, so no key was typed; a person looks at the pane"));
                }
            }
            let when = if over { "its time is up" } else { "its turn has ended" };
            if let Some(why) = narrow {
                return self.queued_held(records_dir, seat, doc, &format!("{when}, and {why}, so nothing was typed; its exit is typed at the first look that can read the pane"));
            }
            let past = over || force;
            let work = background_work(self, record, tail.as_deref(), &own).or_else(|why| if past && !q::unknown(&why) { Ok(()) } else { Err(why) });
            // Its door is shut, so nothing else reads its helpers' own files here.
            let mut shut_summary: Option<crate::helperdoor::Reading> = None;
            let work = work.and_then(|()| {
                shut.as_ref()
                    .and(door_slot.as_ref())
                    .and_then(|at| {
                        let found = at.reading_summary();
                        let hold = (!found.idle()).then(|| found.unknown().unwrap_or_else(|| format!("{} helper(s) of it run", found.helpers.len())));
                        shut_summary = Some(found);
                        hold
                    })
                    .map_or(Ok(()), Err)
            });
            let work = work.map_err(|why| if until.is_empty() { why } else { format!("{why}; {until}") }).and_then(|()| {
                // `look(false)` only differs from `look(true)` when `look(true)` waited on `busy` alone (0 running helpers).
                if over { return Ok(()); }
                if !busy_held {
                    return if door.is_some() && !until.is_empty() { Err(until.clone()) } else { Ok(()) };
                }
                match look(false) {
                    None | Some(Ok(crate::helperdoor::Step::Due)) => Ok(()),
                    Some(Ok(crate::helperdoor::Step::Waits(why) | crate::helperdoor::Step::Unread(why))) => Err(why),
                    Some(Err(why)) => Err(format!("its restart door did not read ({why})")),
                }
            });
            if let Err(why) = work {
                let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
                if q::unknown(&why) && (over || now - since > crate::helperdoor::Knobs::read(&hs).wait_s) { self.tell_unread(records_dir, seat, record, &mut doc, &why); }
                let running_helpers = if !over && !q::unknown(&why) {
                    door.and_then(|at| crate::helperdoor::read(&at.records_dir, seat))
                        .map(|d| d.helpers.iter().filter(|h| h.fate == crate::helperdoor::Fate::Running).count())
                        .or_else(|| shut_summary.as_ref().map(|found| found.helpers.len()))
                        .or_else(|| {
                            door_slot
                                .as_ref()
                                .map(|at| at.reading_summary().helpers.len())
                        })
                        .unwrap_or(0)
                } else {
                    0
                };
                let held = if running_helpers > 0 {
                    helpers_wait_phrase(running_helpers, &until, q::shells_in(&why).as_deref())
                } else {
                    format!("{when}, and {why}, so nothing was typed; its exit is typed at the first look that reads none, or past that")
                };
                return self.queued_held(records_dir, seat, doc, &held);
            }
        }
        // A restart held by `hold_refused` is re-asked only when a NEW turn edge occurred since the last refusal (or after
        // 600 s when hooks date no edges), so idle ticks never busy-loop `relaunch_seat` or spam logs.
        if let Some(refused_at) = doc.get(q::REFUSED_AT).and_then(Value::as_f64) {
            let cur_edge = refused_turn_edge(self, record, now);
            let prev_edge = doc.get(q::REFUSED_EDGE).and_then(Value::as_f64);
            let new_turn = match (cur_edge, prev_edge) {
                (Some(cur), Some(prev)) => cur > prev,
                (Some(_), None) => true,
                _ => false,
            };
            if !new_turn && (prev_edge.is_some() || now - refused_at < drain_s.max(60.0)) {
                return None;
            }
        }
        let ans = relaunch_seat(self, call, args, RelaunchAnswer::AtEnd);
        pass.turn_census = None;
        pass.fresh_census = None;
        if ans.rc != 0 {
            let why = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
            // Said and written on the queue by [`hold_refused`]: this look's copy of it is older.
            if why.contains(crate::relaunchstop::BOX_UNREAD) { return None; }
            return self.queued_held(records_dir, seat, doc, &format!("its turn ended and the relaunch was refused: {why}"));
        }
        // A turn (or background work) that started again between this read and the relaunch's own queues it again with
        // nothing typed: still waiting, said once. A Claude Code drain's ask that typed its exit leaves the typed queue.
        if q::read(records_dir, seat).is_some_and(|d| d.get(q::TURN_END).and_then(Value::as_bool) == Some(true)) { return None; }
        Some(format!("{seat}: queued relaunch fired at its turn end: {}", ans.lines.join(" ")))
    }

    /// A restart an agent asked of a Claude Code seat ([`has_an_end`]) that did not come by its door's end, nor within
    /// `seats.restart_helpers_cut_s` after it, is called off once this look could not bring it either: its queue and door
    /// go, and the seat and the asker hear it once. So is one whose word was already taken back while its exit was typed,
    /// once that exit proved lost. One whose exit is typed stays: the queue is what starts the seat again. Some: the line of
    /// the call-off.
    fn past_its_end(&self, records_dir: &Path, seat: &str, doc: &Map<String, Value>, now: f64) -> Option<String> {
        use crate::relaunchqueue as q;
        if doc.get(q::TURN_END).and_then(Value::as_bool) != Some(true) { return None; }
        let knobs = crate::helperdoor::Knobs::read(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root });
        let end = match crate::helperdoor::read(records_dir, seat).filter(crate::helperdoor::Door::coming) {
            Some(door) => door.end(knobs),
            None if doc.contains_key(q::DOOR_HELD) => return None,
            None => doc.get(q::TAKEN_BACK).and_then(Value::as_f64)?,
        }.max(doc.get(q::TYPED_AT).and_then(Value::as_f64).unwrap_or(0.0));
        if now < end + knobs.cut_s { return None; }
        let mut line = match take_back(records_dir, seat, doc, "fleet", &format!("it did not come by {}, its end", crate::helperdoor::owner_clock(end))) {
            Ok(line) => line,
            Err(why) => return Some(why),
        };
        let word = |key: &str| doc.get(key).and_then(Value::as_str).unwrap_or("?");
        let (by, key) = (word("by"), format!("seats/restart-past-its-end/{seat}@{}", word("at")));
        let Some(tell) = &self.seat_tell else { return Some(line) };
        let mut unsaid = String::new();
        let words = format!("[ACT] @{seat} go on working with all your helpers: {line}. `fleet seat relaunch {seat}` asks anew.");
        if let Err(why) = tell(seat, &words, &key) { unsaid.push_str(&format!(". {seat} was not told ({why})")); }
        if by != seat {
            if let Err(why) = tell(by, &format!("[FYI] @{by} {seat}: {line}."), &format!("{key}/asker")) { unsaid.push_str(&format!(". {by} was not told ({why})")); }
        }
        line.push_str(&unsaid);
        Some(line)
    }

    /// THE PROMISE'S ONE END (crate::relaunchqueue `QUIET_AT`): stamp the first quiet turn of a queued restart, and
    /// [`crate::relaunchqueue::PROMISE_DEFAULT_S`] (600 s) past it take the word back, once. A restart door still inside its own bounds ends it
    /// itself. Some: the line of the take-back.
    fn promise_step(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, pass: &mut QueuedPass, now: f64) -> Option<String> {
        use crate::relaunchqueue as q;
        if doc.contains_key(q::TAKEN_BACK) { return None; }
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let tell_seat_and_lead = |line: &mut String, words: &str, key_prefix: &str, at: i64| {
            let Some(tell) = &self.seat_tell else { return };
            if let Err(err) = tell(seat, words, &format!("{key_prefix}/{seat}@{at}")) {
                line.push_str(&format!(". {seat} was not told ({err})"));
            }
            let settings = read_settings_map(&self.global_dir).unwrap_or_default();
            if let Some(lead) = self.lead_candidates(record, &|key| settings.get(key).cloned()).into_iter().find(|lead| lead != seat) {
                let body = format!("[FYI] @{lead} {seat}: {line}. `fleet seat status {seat}` shows the queue.");
                if let Err(err) = tell(&lead, &body, &format!("{key_prefix}/{seat}@{at}/lead")) {
                    line.push_str(&format!(". {lead} was not told ({err})"));
                }
            }
        };
        if q::is_fresh_start(doc) {
            let bound_h = q::FRESH_START_DRAIN_DEFAULT_H;
            if bound_h > 0.0 {
                let Some(q::FreshStartDrain::Expired { why, since, .. }) = q::fresh_start_drain_of(doc, now, bound_h) else {
                    return None;
                };
                doc.insert(q::TAKEN_BACK.into(), json!(now));
                doc.insert(q::DRAIN_EXPIRED.into(), json!(why));
                if let Err(err) = q::write(records_dir, seat, doc) {
                    return Some(format!("{why}, and recording it did not write ({err}), so nothing was said"));
                }
                let mut line = why.clone();
                let words = format!("[ACT] @{seat} go on working: {why}. The restart stays queued and still comes at a later turn end with nothing running; you owe it no pause now.");
                tell_seat_and_lead(&mut line, &words, "seats/fresh-start-drain-expired", since as i64);
                return Some(line);
            }
        }
        let bound = q::PROMISE_DEFAULT_S;
        if bound <= 0.0 { return None; }
        let Some(quiet) = doc.get(q::QUIET_AT).and_then(Value::as_f64) else {
            // A drain that typed nothing reads its turn anyway and stamps there ([`SeatsDuty::queued_turn_end`]).
            if doc.get(q::TURN_END).and_then(Value::as_bool) != Some(true) {
                let census = pass.turn_census.get_or_insert_with(|| self.walk_census_cached());
                let facts_pass = pass.facts_pass.get_or_insert_with(|| self.beacon_facts_pass());
                if between_turns_with(self, seat, census, facts_pass).is_ok() { stamp_quiet(records_dir, seat, doc, now); }
            }
            return None;
        };
        let since = promise_since(&hs, records_dir, seat, quiet);
        if now - since < bound { return None; }
        doc.insert(q::TAKEN_BACK.into(), json!(now));
        if let Err(why) = q::write(records_dir, seat, doc) {
            return Some(format!("its restart is overdue, and taking back its word did not write ({why}), so nothing was said"));
        }
        let by = doc.get("by").and_then(Value::as_str).unwrap_or("?").to_owned();
        let held = doc.get("held").and_then(Value::as_str).unwrap_or("nothing said why").to_owned();
        let minutes = ((now - since) / 60.0) as i64;
        let mut line = format!("the restart {by} asked did not come within {minutes} min of its quiet turn ({held}), so fleet took back its word; it stays queued");
        match crate::helperdoor::called_off(records_dir, seat, now) {
            Ok(told) if told.is_empty() => {}
            Ok(told) => line.push_str(&format!(". Helper(s) that were told to stop for it, to be continued by a message to their id: {}", told.join(", "))),
            Err(why) => line.push_str(&format!(". Its list of helpers was not cleared ({why})")),
        }
        let words = format!("[ACT] @{seat} go on working: the restart {by} asked did not come within {minutes} min of your quiet turn, so fleet takes back its word. It comes at a later turn end with nothing running; you owe it nothing.");
        tell_seat_and_lead(&mut line, &words, "seats/restart-taken-back", quiet as i64);
        Some(line)
    }

    fn long_turn_bound(&self) -> f64 {
        use crate::host::Settings;
        DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }.number(crate::relaunchqueue::LONG_TURN_S).unwrap_or(900.0)
    }

    /// Fleet starts `seat` no more on this boot (waketick.rs, an agent that died alone): its lead is told once, by the key.
    pub(crate) fn tell_stays_down(&self, seat: &str, boot: &str, why: &str) {
        let record = self.register().get_map(seat).ok().flatten().unwrap_or_default();
        let (Some(tell), Some(lead)) = (&self.seat_tell, lead_to_tell(self, seat, &record)) else { return };
        let words = format!("[ACT] @{lead} {seat} keeps ending and is down now: {why}. `fleet seat resume {seat}` starts it; `fleet seat status {seat}` says how it stood.");
        if let Err(why) = tell(&lead, &words, &format!("seats/stays-down/{seat}@{boot}")) {
            crate::wake::relaunch::append_log(&self.state_root.join("seats"), seat, &format!("{lead} was not told that {seat} stays down ({why})"));
        }
    }

    /// Chat's look::moving holds new work before the first quiet turn starts the promise clock.
    /// Date the hold by the queue, not hook edges: a vendor CLI can have none.
    fn tell_stalled_move(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, args: &[String], now: f64) {
        use crate::relaunchqueue as q;
        let Some(to) = cwd_arg(args) else { return };
        if record.get("worktree").and_then(Value::as_str).map(Path::new) == Some(Path::new(to))
            || doc.get(MOVE_TOLD).and_then(Value::as_str) == Some(to) || doc.contains_key(q::QUIET_AT)
            || doc.contains_key(q::TAKEN_BACK) || crate::pytext::py_truthy(record.get("frozen")) || q::is_fresh_start(doc) { return; }
        let Some(since) = doc.get(MOVE_QUEUED_AT).and_then(Value::as_f64).or_else(|| q::queued_epoch(doc)) else { return };
        let bound = self.long_turn_bound();
        if bound <= 0.0 || now - since < bound { return; }
        let (Some(tell), Some(lead)) = (&self.seat_tell, lead_to_tell(self, seat, record)) else { return };
        let words = format!("[FYI] @{lead} {seat}'s move to {to} still waits for its turn to end. New work is held until the move. `fleet seat status {seat}` shows the queue.");
        let target = &fleetd_infra::crypto::sha256_hex(to.as_bytes())[..12];
        if let Err(why) = tell(&lead, &words, &format!("seats/restart-move/{seat}@{}:{target}", since as i64)) {
            crate::wake::relaunch::append_log(records_dir, seat, &format!("{lead} was not told of the stalled move ({why}); the next look tries again"));
            return;
        }
        doc.insert(MOVE_TOLD.into(), json!(to));
        let _ = q::write(records_dir, seat, doc);
    }

    /// A QUEUED RESTART SAYS SO ONCE INTO A TURN THAT RUNS LONG. The chat row reaches the running turn by the seat's
    /// own tool boundary. The turn is the seat's own as its hooks date it (turn opened, no end after it): helpers that
    /// outlive an ended turn are not one, nor is a turn its CLI's store reads closed. A frozen seat and one whose word
    /// was taken back are told nothing, nor is a Claude Code seat with its door open, which works on till its end; a
    /// down or resting seat has no queue left by here. Some: the line that it was told.
    fn tell_long_turn(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, now: f64) -> Option<String> {
        use crate::relaunchqueue as q;
        if doc.contains_key(q::LONG_TURN_TOLD) || doc.contains_key(q::TAKEN_BACK) || crate::pytext::py_truthy(record.get("frozen")) { return None; }
        if claude_harness(record) && crate::helperdoor::read(records_dir, seat).is_some_and(|d| d.coming()) { return None; }
        let bound = self.long_turn_bound();
        let tell = self.seat_tell.as_ref().filter(|_| bound > 0.0)?;
        let session = record.get("session").and_then(Value::as_str)?;
        let (_, opened, ended) = crate::gather::hook_edges(&self.global_dir, session, now)?;
        let opened = opened.filter(|o| now - o >= bound && ended.is_none_or(|e| e < *o))?;
        let own: Vec<i32> = q::pids(doc).into_iter().map(|(p, _)| p).collect();
        if cli_turn_closed(self, record, &own) { return None; }
        let (what, hours) = (if q::is_fresh_start(doc) { "A fresh start" } else { "A restart" }, (now - opened) / 3600.0);
        let words = format!("[ACT] @{seat} {what} of this seat waits for the end of this turn, which has run {hours:.1} hours. Finish this piece, write your handoff note, start no new helper, then end the turn without another tool call; everything waiting comes back to you after the start.");
        let since = q::queued_epoch(doc).unwrap_or_default() as i64;
        if let Err(why) = tell(seat, &words, &format!("seats/restart-long-turn/{seat}@{since}")) {
            crate::wake::relaunch::append_log(records_dir, seat, &format!("its queued restart was not said into its long turn ({why}); the next look says it again"));
            return None;
        }
        doc.insert(q::LONG_TURN_TOLD.into(), json!(now));
        let _ = q::write(records_dir, seat, doc);
        Some(format!("its turn has run {hours:.1} hours under the queued restart (past {} {}s), so it was told once to end it", q::LONG_TURN_S, bound as i64))
    }

    /// The seat's lead told once that its restart waits past its bounds on a count that does not read; the queue keeps that
    /// it was told.
    fn tell_unread(&self, records_dir: &Path, seat: &str, record: &Map<String, Value>, doc: &mut Map<String, Value>, why: &str) {
        use crate::relaunchqueue as q;
        if doc.get(q::LEAD_TOLD).and_then(Value::as_bool) == Some(true) { return; }
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let lead = self.lead_candidates(record, &|key| settings.get(key).cloned()).into_iter().find(|lead| lead != seat);
        let (Some(tell), Some(lead)) = (&self.seat_tell, lead) else { return };
        let since = doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or_default();
        let by = doc.get("by").and_then(Value::as_str).unwrap_or("?");
        let body = format!("[ACT] @{lead} the restart of {seat} that {by} asked waits past its bounds: {why}. Nothing was typed or ended, and it stays queued until that reads. \
`fleet seat relaunch {seat} --now \"WHY\"` from you or the owner goes past it, and the seat's record then names who did; `fleet seat status {seat}` shows the queue");
        if tell(&lead, &body, &format!("seats/restart-unread/{seat}@{}", since as i64)).is_ok() {
            doc.insert(q::LEAD_TOLD.into(), json!(true));
            let _ = q::write(records_dir, seat, doc);
        }
    }

    /// The queued process still runs: when its pane shows the exit dialog (its turn ended into the queued exit), the
    /// one reader of its own background work ([`background_work`]) decides, and its answer goes through the one gated
    /// key door (`fleet seat type`/`key`'s: hold, presence; [`seat_gate`]). None runs, or the queue was `--force`d over
    /// work that is named: the dialog is confirmed on its [`crate::relaunchstop::RELAUNCH_NOW_DIALOG`] ("Exit and stop
    /// tasks") option. Some runs, or its reading is UNKNOWN: Esc backs the dialog out and the queue becomes a turn-end
    /// one with nothing typed, waiting on that work ([`queue_background_wait`]'s record), so the seat is back at its
    /// box and hears its wakes; its exit is typed again at the first look that reads none running. THE CLASS: the
    /// dialog was known by a bare substring of its tail, and a dialog held for work stayed up, so a pane at it was deaf
    /// until a person answered; a pane that did not read, or that asked another question, said nothing. Each now says
    /// why on the record (`fleet seat status`) and in its relaunch log. A pane gone too narrow to read is fitted first
    /// and read again; that decides nothing, [`background_work`] still does. One that stays narrow says so on the
    /// record, and a dialog read there all the same is backed out with Esc, since a screen cut at the pane's edge
    /// proves no work absent.
    fn queued_dialog(&self, records_dir: &Path, seat: &str, doc: &Map<String, Value>, record: &Map<String, Value>, pass: &mut QueuedPass) -> Option<String> {
        use crate::relaunchqueue as q;
        if doc.get("dialog_confirmed").and_then(Value::as_bool) == Some(true) { return None; }
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let option = crate::relaunchstop::RELAUNCH_NOW_DIALOG;
        let handle = doc.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty())?;
        let host = match resolve_host(self, record.get("pane_host").and_then(Value::as_str), "relaunch") {
            Ok(host) => host,
            Err(why) => return self.queued_held(records_dir, seat, doc.clone(), &format!("whether its pane shows the exit dialog is UNKNOWN: {why}")),
        };
        let crate::host::Readable { screen: tail, fitted, narrow } = match tail_readable_in_pass(host.as_ref(), handle, crate::gather::PANE_TAIL_LINES_DEFAULT, pass) {
            Ok(read) => read,
            Err(e) => return self.queued_held(records_dir, seat, doc.clone(), &format!("whether its pane {handle} shows the exit dialog is UNKNOWN: its screen did not read ({e})")),
        };
        if let Some(said) = &fitted {
            crate::wake::relaunch::append_log(records_dir, seat, &format!("{said}, to read what its typed exit opened"));
        }
        let rows = crate::cliprompt::guarding(&hs);
        let prompt = match crate::relaunchstop::exit_dialog(&tail, &rows, option) {
            None => {
                if let Some(why) = narrow {
                    return self.queued_held(records_dir, seat, doc.clone(), &format!("whether its pane shows the exit dialog is UNKNOWN: {why}, so no key was typed; a person can answer it in the pane"));
                }
                let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
                let mut doc = doc.clone();
                if exit_declined(self, record, &args, &doc, &tail, record::now_epoch()) {
                    doc.remove("held");
                    if !version_only(&args) { doc.insert(q::TYPED_AGAIN.into(), json!(true)); }
                    doc.insert(q::TURN_END.into(), json!(true));
                    doc.insert(q::WAITS.into(), json!("its typed exit did not end it (answered Stay, or dropped)"));
                    let _ = q::write(records_dir, seat, &doc);
                    let line = format!("its typed exit did not end it and no exit question stands in pane {handle}, so it waits again with nothing typed");
                    crate::wake::relaunch::append_log(records_dir, seat, &line);
                    return Some(format!("{seat}: {line}"));
                }
                // A typed exit that neither ended the seat nor opened a page fleet reads is named, never waited on in silence.
                let now = record::now_epoch();
                if now - doc.get(q::TYPED_AT).and_then(Value::as_f64).unwrap_or(now) >= EXIT_TAKES_S && turn_over(self, record, now) {
                    return self.queued_held(records_dir, seat, doc, &format!("its exit was typed and its turn has ended, but its process still runs and pane {handle} shows no exit question fleet reads, so no key was typed; a person looks at the pane"));
                }
                // The pane reads and asks nothing: what held it before is over.
                if doc.remove("held").is_some() { let _ = q::write(records_dir, seat, &doc); }
                return fitted.map(|said| format!("{seat}: {said}, to read what its typed exit opened"));
            }
            Some((asked, false)) => {
                // A screen cut at the pane's edge proves no option absent, so a narrow one never says which page asks.
                let what = match narrow {
                    Some(why) => format!("and whether that is its exit dialog is UNKNOWN: {why}, so no key was typed; a person can answer it in the pane"),
                    None => format!("which is not its exit dialog (no {option:?} option), so nothing was typed; a person answers it in the pane"),
                };
                return self.queued_held(records_dir, seat, doc.clone(), &format!("its pane {handle} asks {:?} (seats.blocking_prompts), {what}", asked.text));
            }
            Some((asked, true)) => asked.clone(),
        };
        // Kept before any key: a question read here and gone later, the process living, was answered ([`exit_declined`]).
        let mut read_doc = doc.clone();
        if read_doc.insert(q::QUESTION_SEEN.into(), json!(true)).is_none() { let _ = q::write(records_dir, seat, &read_doc); }
        let doc = &read_doc;
        // Neither `--force` nor a time that is up confirms over a reading that is UNKNOWN: a screen cut at the pane's edge, a
        // transcript or a helper's file that does not read.
        let own: Vec<i64> = q::pids(doc).into_iter().map(|(p, _)| i64::from(p)).collect();
        // A version alone, while it waits ([`holds_for_version`]), is not worth a helper, whatever the queue says: any that lives answers Stay.
        let args: Vec<String> = doc.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect();
        let now = record::now_epoch();
        let version = holds_for_version(self, &args, doc.get(q::QUEUED_AT).and_then(Value::as_f64).unwrap_or(now), now);
        let forced = !version && doc.get("forced").and_then(Value::as_bool) == Some(true);
        let work = if let Some(why) = narrow { Err(format!("{}: {why}", q::UNKNOWN)) } else {
            background_work(self, record, Some(&tail), &own).or_else(|why| if forced && !q::unknown(&why) { Ok(()) } else { Err(why) })
                .and_then(|()| if version_only(&args) {
                    door_of(self, record, None).ok_or_else(|| UNLISTED.to_owned()).and_then(|at| version_dialog_helpers(&at, seat, version))
                } else { helpers_read(self, record) })
        };
        let register = self.register();
        let holds = DutyHolds { duty: self, register: &register, now: None, asking: None };
        let gated = seat_gate(&hs, host.as_ref(), &holds, record);
        let step_s = self.timings.pane_busy_s.unwrap_or(crate::gather::PANE_BUSY_DEFAULT_S);
        let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
        let answer = match &work {
            Ok(()) => crate::cliprompt::Answer::Option(option.to_owned()),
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
                doc.remove("held");
                // Fleet's own Stay, not a person's.
                doc.remove(q::QUESTION_SEEN);
                doc.insert(q::TURN_END.into(), json!(true));
                // Even past the version deadline, Esc does not buy another day.
                if !version_only(&args) { doc.insert(q::QUEUED_AT.into(), json!(now)); }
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

    // danger: refusal: a seat whose first turn never landed stays silent without anyone knowing.
    #[test]
    fn first_turn_timeout_tells_only_its_project_lead_once_per_launch() {
        use crate::panewake_watches::{turn_watch, WatchOutcome};
        use std::{fs, sync::Mutex, time::Duration};
        let root = unique_dir("first-turn-timeout");
        fs::create_dir(root.join("seats")).unwrap();
        fs::write(root.join("settings.json"), "{}").unwrap();
        fs::write(root.join("registry.json"), r#"{"version":1,"projects":{"alpha":{"name":"alpha","path":"/x/alpha"}}}"#).unwrap();
        fs::write(root.join("registry-authored.json"), r#"{"version":1,"projects":{"alpha":{"path":"/x/alpha","team":{"v":1,"members":[{"seat":"lead-1","family":"claude","role":"lead"}]}}}}"#).unwrap();
        let bind = |pane: &str, at: f64| fs::write(record::record_path(&root, "toy"), json!({"seat":"toy", "handle":pane, "started_at":at, "project":"alpha"}).to_string()).unwrap();
        bind("p", 10.5);
        let rows = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        let inbox = rows.clone();
        let duty = SeatsDuty::new(&root, &root, None).with_seat_tell(Arc::new(move |to, body, key| {
            assert_eq!(to, "lead-1");
            assert!(body.contains("toy") && !body.contains("private"), "{body}");
            inbox.lock().unwrap().insert(key.to_owned(), body.to_owned());
            Ok(())
        }));
        let finish = |at, out: &WatchOutcome| log_typed_turn(&duty, "toy", "p", Some(at), Some(out));
        let timeout = |ready| turn_watch(duty.watches(), "toy", "p:10.5", "private".into(), Duration::ZERO, Duration::ZERO,
            || true, move || ready, |_, _| Err("private refusal".into())).worker.unwrap().join().unwrap();
        let (unknown, refused) = (timeout(false), timeout(true));
        assert!(matches!(unknown, WatchOutcome::Unknown(_)) && matches!(refused, WatchOutcome::Refused(_)));
        finish(10.5, &WatchOutcome::Sent);
        finish(10.5, &WatchOutcome::Covered("waiter".into()));
        finish(10.5, &WatchOutcome::Pending("queued".into()));
        log_typed_turn(&duty, "toy", "p", None, Some(&refused));
        bind("replacement", 10.5);
        finish(10.5, &refused);
        bind("p", 10.6);
        finish(10.5, &unknown);
        assert!(rows.lock().unwrap().is_empty());
        finish(10.6, &unknown);
        assert_eq!(rows.lock().unwrap().len(), 1);
        assert!(finish(10.6, &refused).contains("private refusal"));
        assert_eq!(rows.lock().unwrap().len(), 1);
        bind("p", 10.7);
        finish(10.7, &refused);
        bind("p", 10.8);
        duty.watches().stop();
        finish(10.8, &unknown);
        assert_eq!(rows.lock().unwrap().len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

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

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    /// Claude family: reads live helpers off the helpers' own files; unread files, missing transcript, remote nodes, and
    /// uncounted families answer None (UNKNOWN), never 0.
    #[test]
    fn the_live_helper_count_is_read_off_the_helpers_own_files() {
        let root = unique_dir("live-helper-claude");
        let helpers = root.join("cfg/projects/p/made-up-session/subagents");
        std::fs::create_dir_all(&helpers).unwrap();
        std::fs::write(root.join("cfg/projects/p/made-up-session.jsonl"), "{}\n").unwrap();
        let now = crate::record::now_epoch();
        for (id, finished, at) in [("running", false, now - 10.0), ("finished", true, now - 10.0), ("earlier", false, now - 9000.0)] {
            std::fs::write(helpers.join(format!("agent-{id}.meta.json")), json!({"description": id, "finished": finished}).to_string()).unwrap();
            let line = json!({"type": "assistant", "timestamp": crate::pytext::epoch_ts(at), "message": {"content": []}});
            std::fs::write(helpers.join(format!("agent-{id}.jsonl")), format!("{line}\n")).unwrap();
        }
        let duty = SeatsDuty::new(&root, &root, None);
        let rec = |extra: Value| {
            let mut m = json!({"seat": "s", "harness": "claude-native", "session": "made-up-session", "config_home": root.join("cfg"), "started_at": now - 100.0}).as_object().cloned().unwrap();
            if let Value::Object(e) = extra { m.extend(e); }
            m
        };
        assert_eq!(duty.helpers_running(&rec(json!({}))), Some(1));
        // Finish the running helper -> proven 0.
        std::fs::write(helpers.join("agent-running.meta.json"), json!({"description": "running", "finished": true}).to_string()).unwrap();
        assert_eq!(duty.helpers_running(&rec(json!({}))), Some(0));
        // Unreadable/corrupt meta file -> UNKNOWN (None), never 0.
        std::fs::write(helpers.join("agent-broken.meta.json"), "{not-json").unwrap();
        assert_eq!(duty.helpers_running(&rec(json!({}))), None);
        // Remote node or unknown family -> UNKNOWN (None).
        assert_eq!(duty.helpers_running(&rec(json!({"node": "node-a"}))), None);
        assert_eq!(duty.helpers_running(&rec(json!({"harness": "vendor-cli", "cli": "codex"}))), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    /// Agy family: counts live helpers over held conversations via `atrest::LiveSubagents` (the reader `Live::work` uses),
    /// deduplicating shared conversations across pids and answering None (UNKNOWN) on missing locks, unread transcripts, or
    /// census errors.
    #[test]
    fn agy_helpers_running_counts_live_subagents_and_fails_closed_on_unknown() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let root = unique_dir("live-helper-agy");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(proc_root.join("stat"), "btime 1700000000\n").unwrap();

        let (pid1, pid2) = (41_001, 41_002);
        let (sid1, sid2) = ("agy-conv-1", "agy-conv-2");
        let agy_home = root.join("agy");
        for sid in [sid1, sid2] {
            let tx = agy_home.join("brain").join(sid).join(".system_generated/logs/transcript.jsonl");
            std::fs::create_dir_all(tx.parent().unwrap()).unwrap();
            std::fs::write(&tx, "{}\n").unwrap();
        }
        for (pid, born) in [(pid1, 100), (pid2, 101)] {
            let pdir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(pdir.join("fd")).unwrap();
            std::fs::write(pdir.join("stat"), format!("{pid} (agy) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {born} 0 0 0\n")).unwrap();
        }
        std::os::unix::fs::symlink(agy_home.join("presence").join(format!("{sid1}.lock")), proc_root.join(pid1.to_string()).join("fd/9")).unwrap();
        // Second pid holds sid1 (deduplicated) and sid2 (concurrent conversation).
        std::os::unix::fs::symlink(agy_home.join("presence").join(format!("{sid1}.lock")), proc_root.join(pid2.to_string()).join("fd/9")).unwrap();
        std::os::unix::fs::symlink(agy_home.join("presence").join(format!("{sid2}.lock")), proc_root.join(pid2.to_string()).join("fd/10")).unwrap();

        let mut census = crate::census::Census::default();
        census.by_seat.insert("agy-s".into(), vec![pid1, pid2]);
        let c1 = Arc::new(AtomicI64::new(2));
        let c2 = Arc::new(AtomicI64::new(1));
        let (r1, r2) = (Arc::clone(&c1), Arc::clone(&c2));
        let mut duty = SeatsDuty::new(&root, &root, None).with_live_subagents(Arc::new(move |sid, _, _| {
            let v = if sid == sid1 { r1.load(Ordering::SeqCst) } else { r2.load(Ordering::SeqCst) };
            u64::try_from(v).map_err(|_| "unread".to_owned())
        }));
        duty.proc_root = proc_root.clone();
        duty.census_fn = Some(Arc::new(move |_| census.clone()));

        let Value::Object(agy_rec) = json!({"seat": "agy-s", "harness": "vendor-cli", "cli": "agy", "agent_cmd": "agy"}) else { unreachable!() };
        assert_eq!(duty.helpers_running(&agy_rec), Some(3), "concurrent conversations summed once each");

        c1.store(0, Ordering::SeqCst);
        c2.store(0, Ordering::SeqCst);
        assert_eq!(duty.helpers_running(&agy_rec), Some(0), "proven 0 helpers");

        // Census error -> UNKNOWN (None).
        c1.store(-1, Ordering::SeqCst);
        assert_eq!(duty.helpers_running(&agy_rec), None);
        c1.store(0, Ordering::SeqCst);

        // Missing transcript -> UNKNOWN (None).
        let tx2 = agy_home.join("brain").join(sid2).join(".system_generated/logs/transcript.jsonl");
        std::fs::remove_file(&tx2).unwrap();
        assert_eq!(duty.helpers_running(&agy_rec), None);
        std::fs::write(&tx2, "{}\n").unwrap();

        // Unbound census -> UNKNOWN (None).
        duty.live_subagents = None;
        assert_eq!(duty.helpers_running(&agy_rec), None);

        // No presence lock -> UNKNOWN (None).
        let mut no_lock_duty = SeatsDuty::new(&root, &root, None).with_live_subagents(Arc::new(|_, _, _| Ok(0)));
        no_lock_duty.proc_root = proc_root;
        let _ = std::fs::remove_file(no_lock_duty.proc_root.join(pid1.to_string()).join("fd/9"));
        let mut c_one = crate::census::Census::default();
        c_one.by_seat.insert("agy-s".into(), vec![pid1]);
        no_lock_duty.census_fn = Some(Arc::new(move |_| c_one.clone()));
        assert_eq!(no_lock_duty.helpers_running(&agy_rec), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    /// Devin family: counts live helpers over held conversations in the CLI's session store via `atrest::DevinSubagents`,
    /// answering None (UNKNOWN) on missing locks, unreadable locks, census errors, or unbound census.
    #[test]
    fn devin_helpers_running_counts_live_subagents_and_fails_closed_on_unknown() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let root = unique_dir("live-helper-devin");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(proc_root.join("stat"), "btime 1700000000\n").unwrap();

        let (pid1, pid2) = (42_001, 42_002);
        let (sid1, sid2) = ("devin-conv-1", "devin-conv-2");
        let devin_data = root.join("devin-data");
        let store = devin_data.join(crate::devinstore::STORE);
        let locks = store.parent().unwrap().join(crate::devinstore::LOCKS);
        std::fs::create_dir_all(&locks).unwrap();
        std::fs::write(&store, "").unwrap();
        std::fs::write(locks.join(format!("{sid1}.lock")), pid1.to_string()).unwrap();
        std::fs::write(locks.join(format!("{sid2}.lock")), pid2.to_string()).unwrap();
        for (pid, ppid, born) in [(pid1, 1, 100), (pid2, pid1, 101)] {
            let pdir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(pdir.join("stat"), format!("{pid} (devin) S {ppid} 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {born} 0 0 0\n")).unwrap();
        }

        let mut census = crate::census::Census::default();
        census.by_seat.insert("devin-s".into(), vec![pid1]);
        let c1 = Arc::new(AtomicI64::new(3));
        let c2 = Arc::new(AtomicI64::new(1));
        let (r1, r2) = (Arc::clone(&c1), Arc::clone(&c2));
        let mut duty = SeatsDuty::new(&root, &root, None).with_devin_subagents(Arc::new(move |_, sid, _| {
            let v = if sid == sid1 { r1.load(Ordering::SeqCst) } else { r2.load(Ordering::SeqCst) };
            u64::try_from(v).map_err(|_| "unread".to_owned())
        }));
        duty.proc_root = proc_root;
        duty.census_fn = Some(Arc::new(move |_| census.clone()));

        let Value::Object(devin_rec) = json!({"seat": "devin-s", "harness": "vendor-cli", "cli": "devin", "agent_cmd": format!("env XDG_DATA_HOME={} devin", devin_data.display())}) else { unreachable!() };
        assert_eq!(duty.helpers_running(&devin_rec), Some(4), "concurrent Devin conversations summed");

        c1.store(0, Ordering::SeqCst);
        c2.store(0, Ordering::SeqCst);
        assert_eq!(duty.helpers_running(&devin_rec), Some(0), "proven 0 Devin helpers");

        // Census error -> UNKNOWN (None).
        c1.store(-1, Ordering::SeqCst);
        assert_eq!(duty.helpers_running(&devin_rec), None);
        c1.store(0, Ordering::SeqCst);

        // Corrupt lock file -> UNKNOWN (None).
        std::fs::write(locks.join("bad.lock"), "not-a-pid").unwrap();
        assert_eq!(duty.helpers_running(&devin_rec), None);
        std::fs::remove_file(locks.join("bad.lock")).unwrap();

        // Missing store (CLI never made one) -> proven 0.
        std::fs::remove_file(&store).unwrap();
        assert_eq!(duty.helpers_running(&devin_rec), Some(0));
        std::fs::write(&store, "").unwrap();

        // Unbound census -> UNKNOWN (None).
        duty.devin_subagents = None;
        assert_eq!(duty.helpers_running(&devin_rec), None);

        let _ = std::fs::remove_dir_all(&root);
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

    #[test]
    fn queued_turn_end_reuses_census_cache_in_steady_state_and_reads_fresh_when_pid_ends() {
        let root = unique_dir("steady-cache");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(proc_root.join("stat"), "btime 1700000000\n").unwrap();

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
        duty.timings.version_restart_days = Some(0.0);
        duty.timings.census_ttl_s = Some(60.0);
        duty.proc_root = proc_root.clone();

        // Pass 1 populates the census cache once and records the initial held message.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let _ = duty.queued_relaunches_as_kernel();
        let pass1 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(r0);

        // Pass 2 within TTL must reuse the cached census instead of re-walking /proc for every queued seat.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let _ = duty.queued_relaunches_as_kernel();
        let pass2 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(r1);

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

    #[test]
    fn background_work_respects_helper_door_end_and_taken_back_for_unmatched_shell() {
        let root = unique_dir("bg-promise-bounds");
        let proc_root = root.join("proc");
        let home = root.join("home");
        let proj = home.join("projects/-w-p");
        let seats = root.join("seats");
        for d in [&proc_root, &proj, &seats] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(root.join("settings.json"), r#"{}"#).unwrap();

        let now = record::now_epoch();
        let pid: i64 = 41_000;
        let child: i64 = 41_001;
        for (p, kids, cmd) in [
            (pid, format!("{child}\n"), "claude\0".to_owned()),
            (child, String::new(), "/bin/bash\0-c\0source /h/shell-snapshots/snapshot-bash-1.sh && eval 'cargo build >/tmp/out 2>&1'\0".to_owned()),
        ] {
            let pdir = proc_root.join(p.to_string());
            std::fs::create_dir_all(pdir.join("task").join(p.to_string())).unwrap();
            std::fs::create_dir_all(pdir.join("fd")).unwrap();
            std::fs::write(pdir.join("task").join(p.to_string()).join("children"), kids).unwrap();
            std::fs::write(pdir.join("cmdline"), cmd).unwrap();
            std::fs::write(pdir.join("stat"), format!("{p} (bash) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 0 0")).unwrap();
        }
        let sid = "sess-unmatched";
        let lines = [
            json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "toolu_bg1", "name": "Bash",
                "input": {"command": "cargo build >/tmp/out 2>&1", "run_in_background": true, "description": "a redirected build"}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_bg1", "content": "started"}]},
                "toolUseResult": {"backgroundTaskId": "bash_bg1"}}),
            json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "started"}]}}),
        ];
        std::fs::write(proj.join(format!("{sid}.jsonl")), lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();

        let rec = json!({"seat": "s1", "config_home": home.display().to_string(), "session": sid});
        let rec = rec.as_object().unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.timings.version_restart_days = Some(0.0);
        duty.proc_root = proc_root;

        // 1. Control: quiet_at is older than restart_promise_s (700s ago) with no helperdoor and no TAKEN_BACK:
        //    the unmatched shell yields past the restart promise.
        let mut qdoc = Map::new();
        qdoc.insert("seat".into(), json!("s1"));
        qdoc.insert(crate::relaunchqueue::QUIET_AT.into(), json!(now - 700.0));
        crate::relaunchqueue::write(&seats, "s1", &qdoc).unwrap();
        assert!(crate::relaunchqueue::read(&seats, "s1").is_some(), "queued doc must read back");
        assert_eq!(
            background_work(&duty, rec, None, &[pid]),
            Ok(()),
            "control: past restart_promise_s with no helperdoor or TAKEN_BACK, an unmatched shell yields"
        );

        // 2. Same old quiet_at (700s ago), BUT helperdoor ended only 30s ago:
        //    the restart promise counts from max(quiet_at, door_end), so an unmatched running shell MUST still hold.
        let door = crate::helperdoor::Door {
            seat: "s1".into(),
            session: sid.into(),
            by: "fleetd".into(),
            phase: crate::helperdoor::Phase::Cut,
            asked_at: now - 700.0,
            until: now - 30.0,
            since: now - 700.0,
            started_at: None,
            work: None,
            drain_at: None,
            unread: Vec::new(),
            helpers: Vec::new(),
            counted: false,
            told_agents: Vec::new(),
            after_helpers: None,
        };
        let door_path = crate::helperdoor::path(&seats, "s1");
        std::fs::write(&door_path, serde_json::to_vec(&door).unwrap()).unwrap();
        assert!(
            background_work(&duty, rec, None, &[pid]).is_err(),
            "unmatched running shell must hold while now - max(quiet_at, door_end) < restart_promise_s"
        );

        // 3. Once TAKEN_BACK is recorded (seat was told to go on working; restart waits for nothing running),
        //    a still-running unmatched shell MUST hold rather than being dropped immediately.
        let _ = std::fs::remove_file(&door_path);
        qdoc.insert(crate::relaunchqueue::TAKEN_BACK.into(), json!(now - 10.0));
        crate::relaunchqueue::write(&seats, "s1", &qdoc).unwrap();
        assert!(
            background_work(&duty, rec, None, &[pid]).is_err(),
            "after TAKEN_BACK there is no active restart promise, so an unmatched running shell must still hold"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: seat-wake queued_relaunches reads 8 MiB CALLS_BYTES per active helper on every 30s tick (relaunch.rs living() + helperdoor::step) and re-reads all settled .meta.json files, breaching the 600ms bones clock job bar
    #[test]
    fn queued_relaunches_skip_calls_window_and_cache_settled_metas_for_active_helpers() {
        use crate::atrest::HelperVerdict;
        use crate::helperdoor::Runs;
        use crate::host::{HostError, Pane, PaneHost, Start};

        struct RowHost;
        impl PaneHost for RowHost {
            fn name(&self) -> &str { "fake" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
            fn start(&self, _: &Start) -> Result<String, HostError> { Ok("p1".into()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
                Ok("footer\n◯ builder Polling agent status 2m\n".into())
            }
            fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { Ok(()) }
            fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        }

        let root = unique_dir("queued-active-helpers-fast");
        let (proc_root, seats, home) = (root.join("proc"), root.join("seats"), root.join("home"));
        for d in [&proc_root, &seats, &home] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(proc_root.join("stat"), "btime 1700000000\n").unwrap();
        std::fs::write(root.join("settings.json"), json!({
            "seats.stale_binary_relaunch": true,
            "seats.relaunch_agent_row_marks": ["◯"], "seats.restart_helpers_wait_s": 900, "seats.restart_helpers_cut_s": 120
        }).to_string()).unwrap();

        let now = record::now_epoch();
        let filler = format!("{}\n", json!({"type": "progress", "timestamp": record::epoch_ts(now - 30.0).unwrap(), "pad": "x".repeat(4000)})).repeat(2300);
        let u = json!({"type": "user", "timestamp": record::epoch_ts(now - 40.0).unwrap(), "message": {"content": "work"}});
        let a = json!({"type": "assistant", "timestamp": record::epoch_ts(now - 5.0).unwrap(), "cwd": root, "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "echo ok"}}]}});
        let big = format!("{u}\n{filler}{a}\n");
        let old_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let mut all_rows: std::collections::HashMap<PathBuf, Vec<(String, PathBuf, HelperVerdict)>> = Default::default();

        let mut setup = |seat: &str, pid: i32, sid: &str, active_n: usize| {
            write_proc_pid(&proc_root, pid, 100, Some(seat));
            let proj = home.join(format!("projects/-p-{seat}"));
            let sub = proj.join(sid).join("subagents");
            std::fs::create_dir_all(&sub).unwrap();
            let main_t = proj.join(format!("{sid}.jsonl"));
            std::fs::write(&main_t, format!("{}\n", json!({"type": "assistant", "timestamp": record::epoch_ts(now - 600.0).unwrap(), "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}))).unwrap();
            let _ = std::fs::File::options().write(true).open(&main_t).unwrap().set_modified(old_mtime);
            let cp = crate::gather::counters_path(&root, sid);
            std::fs::create_dir_all(cp.parent().unwrap()).unwrap();
            std::fs::write(&cp, json!({"turn-ended-at": now - 600.0}).to_string()).unwrap();
            let mut rows = Vec::new();
            for i in 0..200 {
                let mp = sub.join(format!("agent-old{i:03}.meta.json"));
                std::fs::write(&mp, json!({"description": format!("old {i}"), "finished": true}).to_string()).unwrap();
                let _ = std::fs::File::options().write(true).open(&mp).unwrap().set_modified(old_mtime);
            }
            for i in 0..active_n {
                let id = format!("act{i:02}");
                std::fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": format!("active {i}"), "agentType": "general-purpose"}).to_string()).unwrap();
                let tp = sub.join(format!("agent-{id}.jsonl"));
                std::fs::write(&tp, &big).unwrap();
                rows.push((id, tp, HelperVerdict::Runs(Runs::Working)));
            }
            all_rows.insert(sub.clone(), rows);
            std::fs::write(seats.join(format!("{seat}.json")), json!({
                "seat": seat, "program": "claude", "harness": "claude-native", "pane_host": "fake",
                "handle": format!("pane-{seat}"), "config_home": home.display().to_string(),
                "session": sid, "started_at": now - 3600.0, "pid": pid
            }).to_string()).unwrap();
            sub
        };

        let _sub_a = setup("ver-seat", 51001, "11111111-1111-1111-1111-111111111111", 7);
        let sub_b = setup("door-seat", 51002, "22222222-2222-2222-2222-222222222222", 3);

        let mut qa = crate::relaunchqueue::record("ver-seat", &["ver-seat".into(), "--expect-pid".into(), "51001".into(), "--why".into(), "stale binary (seats.stale_binary_relaunch)".into()], "fleetd", &record::epoch_ts(now - 600.0).unwrap(), "pane-ver-seat", "/exit", &BTreeMap::from([(51001, Some(100))]), false);
        for (k, v) in [(crate::relaunchqueue::TURN_END, json!(true)), (crate::relaunchqueue::WAITS, json!("live background work (agent row \"◯ builder\")")), (crate::relaunchqueue::QUEUED_AT, json!(now - 600.0)), (crate::relaunchqueue::QUIET_AT, json!(now - 500.0)), (crate::relaunchqueue::SAID_AT, json!(now - 500.0)), (crate::relaunchqueue::TAKEN_BACK, json!(now - 500.0))] { qa.insert(k.into(), v); }
        crate::relaunchqueue::write(&seats, "ver-seat", &qa).unwrap();

        let mut qb = crate::relaunchqueue::record("door-seat", &["door-seat".into(), "--why".into(), "refresh".into()], "door-seat", &record::epoch_ts(now - 60.0).unwrap(), "pane-door-seat", "/exit", &BTreeMap::from([(51002, Some(100))]), false);
        for (k, v) in [(crate::relaunchqueue::TURN_END, json!(true)), (crate::relaunchqueue::WAITS, json!("live background work (agent row \"◯ builder\")")), (crate::relaunchqueue::QUEUED_AT, json!(now - 60.0)), (crate::relaunchqueue::QUIET_AT, json!(now - 50.0))] { qb.insert(k.into(), v); }
        crate::relaunchqueue::write(&seats, "door-seat", &qb).unwrap();

        let rows_map = all_rows.clone();
        let claude_rows: crate::atrest::ClaudeHelperRows = Arc::new(move |dir: &Path| Ok(rows_map.get(dir).cloned().unwrap_or_default()));
        crate::helperdoor::open(&seats, "door-seat", "22222222-2222-2222-2222-222222222222", &[sub_b], now - 3600.0, crate::helperdoor::Ask { by: "door-seat", work: None, at_once: false, drain: false }, crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 }, now - 60.0, Some(&claude_rows)).unwrap();

        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.timings.version_restart_days = Some(0.0);
        duty.proc_root = proc_root;
        duty.host_fn = Some(Arc::new(|_| Ok(Box::new(RowHost))));
        duty.helper_census = Some(crate::atrest::HelperCensus { claude_rows, seat_helpers: Arc::new(|_, _, _| Ok(0)), devin_sessions: Arc::new(|_, _, _| Ok(BTreeMap::new())) });

        let _ = duty.queued_relaunches_as_kernel();
        let held_a = crate::relaunchqueue::read(&seats, "ver-seat").unwrap()["held"].as_str().unwrap_or("").to_owned();
        let held_b = crate::relaunchqueue::read(&seats, "door-seat").unwrap()["held"].as_str().unwrap_or("").to_owned();
        assert!(held_a.contains("waits for 7 helpers"), "ver-seat held: {held_a}");
        assert!(held_b.contains("waits for 3 helpers"), "door-seat held: {held_b}");

        // Simulate active helpers writing 1 new line between 30s ticks (busting settled digest_cache, as live helpers do).
        let tick_line = format!("{}\n", json!({"type": "assistant", "timestamp": record::epoch_ts(now - 1.0).unwrap(), "message": {"content": [{"type": "text", "text": "tick"}]}}));
        for rows in all_rows.values() {
            for (_, tp, _) in rows {
                use std::io::Write as _;
                std::fs::OpenOptions::new().append(true).open(tp).unwrap().write_all(tick_line.as_bytes()).unwrap();
            }
        }
        let (cpu0, r0, t0) = (fleetd_infra::proc::thread_cpu(), fleetd_infra::proc::thread_read_bytes(), std::time::Instant::now());
        let _ = duty.queued_relaunches_as_kernel();
        let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = cpu0.zip(fleetd_infra::proc::thread_cpu()).map_or(0.0, |(a, b)| b.saturating_sub(a).as_secs_f64() * 1000.0);
        let read_b = r0.zip(fleetd_infra::proc::thread_read_bytes()).map_or(0, |(a, b)| b.saturating_sub(a));
        eprintln!("MEASURED queued_relaunches pass2 (7+3 active 9.3MiB helpers + 400 settled metas): cpu={cpu_ms:.1}ms wall={wall_ms:.1}ms read={:.2}MiB", read_b as f64 / (1024.0 * 1024.0));

        let _ = std::fs::remove_dir_all(&root);
        assert!(read_b < 4 * 1024 * 1024, "warm queued_relaunches pass over 10 active 9.3 MiB helpers must not read CALLS_BYTES (< 4 MiB, got {read_b} B, cpu={cpu_ms:.1}ms)");
    }

    // danger: release: prevents TIMER_RECORDS_CACHE from retaining stale rows past its window or growing past TIMER_CACHE_MAX_BYTES
    #[test]
    fn timer_cache_prunes_old_offsets_and_evicts_over_byte_budget() {
        let mut scan = CachedTimerScan {
            #[cfg(unix)]
            file_id: (1, 1),
            start_offset: 0,
            read_to: 1000,
            next_line_no: 4,
            pending: Vec::new(),
            records: Vec::new(),
            rows_bytes: 0,
            tick: 1,
        };
        for i in 0..4u64 {
            scan.push_row(CachedTimerRow::new(i * 250, i as i64 + 1, json!({"content": format!("row-{i}")})));
        }
        let before = scan.rows_bytes;
        assert_eq!(scan.records.len(), 4);
        scan.prune_before(500);
        assert_eq!(scan.start_offset, 500);
        assert_eq!(scan.records.len(), 2);
        assert!(scan.rows_bytes < before && scan.rows_bytes > 0);
        assert_eq!(scan.records[0].offset, 500);

        let mut cache = TimerCache::default();
        let big_val = json!({"content": "X".repeat(6 << 20)});
        for i in 0..4u64 {
            let p = PathBuf::from(format!("/tmp/t{i}.jsonl"));
            let mut s = CachedTimerScan {
                #[cfg(unix)]
                file_id: (1, i),
                start_offset: 0,
                read_to: 100,
                next_line_no: 1,
                pending: Vec::new(),
                records: Vec::new(),
                rows_bytes: 0,
                tick: i + 1,
            };
            s.push_row(CachedTimerRow::new(0, 1, big_val.clone()));
            cache.entries.insert(p.clone(), s);
            cache.evict_over_budget(Some(&p));
        }
        assert!(
            cache.total_bytes() <= TIMER_CACHE_MAX_BYTES,
            "cache must evict oldest entries to stay <= TIMER_CACHE_MAX_BYTES ({} > {TIMER_CACHE_MAX_BYTES})",
            cache.total_bytes()
        );
        assert!(cache.entries.contains_key(Path::new("/tmp/t3.jsonl")), "most recent entry must be retained");
        assert!(!cache.entries.contains_key(Path::new("/tmp/t0.jsonl")), "oldest entry must be evicted under byte pressure");
    }
}
