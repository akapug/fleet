//! `fleet seat relaunch`'s stop-first: the seat's old process ends before its new one starts, so a seat never runs twice.

use crate::census::Census;
use crate::host::{BoxClock, BoxWait, HostError, PaneHost, Settings, Stopped};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Label passed to `wait_empty` when `--now` waits for a person's draft to clear.
const DRAFT_WAIT_LABEL: &str = "relaunch draft wait";
/// Shipped wait for the seat's input box to hold no person's text on `relaunch --now` (120 s).
pub const DRAFT_WAIT_DEFAULT_S: f64 = 120.0;
/// Shipped wait for the seat's old process to exit on `relaunch --now` / `stop` (60 s).
pub const NOW_EXIT_DEFAULT_S: f64 = 60.0;
/// Shipped poll interval while waiting for the old process to exit on `relaunch --now` (2 s).
pub const NOW_LOOK_DEFAULT_S: f64 = 2.0;
pub const ESCAPE: &str = "\u{1b}";
pub const ENTER: &str = "\r";

/// How the old process is ended.
pub enum Stop<'a> {
    /// `--now`: Escape, then the family's exit text, each once the box holds no person's draft. `keep`: somebody asked for
    /// this restart by name, so a box that does not read lets it go on, the last screen kept in that file. None: such a
    /// box ends it ([`BOX_UNREAD`]).
    Interrupt { exit_text: &'a str, keep: Option<&'a Path> },
    /// `--no-drain`: its pane's process is ended, and its tab kept where the host can.
    Close,
    /// `fleet seat stop` and `close`: as [`Stop::Close`] for half the bound, then the pane is closed.
    End,
}

pub struct Bounds {
    pub draft_wait_s: f64,
    pub settle_s: f64,
    pub exit_s: f64,
    pub look_s: f64,
    pub dialog: String,
    pub tail_lines: usize,
    pub presence_settle_s: f64,
    /// The `seats.blocking_prompts` table the exit dialog's question is read by ([`exit_dialog`]).
    pub questions: Vec<crate::cliprompt::Prompt>,
}

/// Shipped settle wait after interrupting a running turn on `relaunch --now` (1 s).
const RELAUNCH_NOW_SETTLE_S: f64 = 1.0;
/// Shipped drain wait for a queued relaunch's turn to end before reporting overdue (600 s).
pub const RELAUNCH_DRAIN_DEFAULT_S: f64 = 600.0;
/// Claude Code exit dialog confirmation option ("Exit and stop tasks").
pub const RELAUNCH_NOW_DIALOG: &str = "Exit and stop tasks";

impl Bounds {
    /// Every bound, or the first one that does not read (a relaunch then refuses, nothing typed).
    pub fn read(settings: &dyn Settings) -> Result<Bounds, HostError> {
        let finite = |key: &str| -> Result<f64, HostError> {
            let v = settings.number(key)?;
            if v.is_finite() { Ok(v) } else { Err(HostError::unreadable(format!("{key} must be finite"))) }
        };
        Ok(Bounds {
            draft_wait_s: DRAFT_WAIT_DEFAULT_S,
            settle_s: RELAUNCH_NOW_SETTLE_S,
            exit_s: NOW_EXIT_DEFAULT_S,
            look_s: NOW_LOOK_DEFAULT_S,
            dialog: RELAUNCH_NOW_DIALOG.to_owned(),
            tail_lines: crate::gather::PANE_TAIL_LINES_DEFAULT,
            presence_settle_s: finite("seats.presence_settle_s")?,
            questions: crate::cliprompt::guarding(settings),
        })
    }
}

/// CLAUDE CODE'S EXIT DIALOG. It is a `seats.blocking_prompts` row, NAMED ONLY: whether an exit may end the seat's
/// background work is the relaunch's call ([`crate::relaunchqueue`]), never a start watch's or the health sensor's,
/// and while it shows every typed line is refused, as at every row. The page is known by its row's question AND by
/// its menu drawing `option` ([`RELAUNCH_NOW_DIALOG`], "Exit and stop tasks"), read as every question is read
/// (crate::cliprompt: its drawing stripped, wrapped lines joined, no input box under it), never by a bare
/// substring. -> the question the screen waits on, and whether it is the exit dialog; None when no row's question
/// shows.
pub fn exit_dialog<'a>(screen: &str, rows: &'a [crate::cliprompt::Prompt], option: &str) -> Option<(&'a crate::cliprompt::Prompt, bool)> {
    let asked = crate::cliprompt::asking(screen, rows)?;
    Some((asked, !option.is_empty() && crate::cliprompt::draws_option(screen, asked, option)))
}

/// `prompt` (the exit dialog's row, named only) answered by `answer`: its `option` (the cursor walked there and Enter
/// pressed only on a screen that shows it there), or Escape, which backs out of it with the exit not taken.
pub fn exit_dialog_answer(prompt: &crate::cliprompt::Prompt, answer: crate::cliprompt::Answer) -> crate::cliprompt::Prompt {
    let spelled = match &answer {
        crate::cliprompt::Answer::Option(option) => format!("option: {option}"),
        crate::cliprompt::Answer::Keys(_) => "esc".to_owned(),
    };
    crate::cliprompt::Prompt { text: prompt.text.clone(), answer: Some(answer), spelled }
}

/// `--now`'s and `fleet fleet drain`'s confirm: when `handle`'s screen shows the exit dialog, its option is chosen
/// through [`PaneHost::answer`] (every other send is refused at a `seats.blocking_prompts` question). A pane shrunk
/// too narrow to read after the exit was typed is fitted first ([`PaneHost::tail_readable`]). True once Enter went on it.
pub(crate) fn confirm_exit_dialog(host: &dyn PaneHost, handle: &str, bounds: &Bounds, step_s: f64, clock: &mut BoxClock<'_>) -> bool {
    let Ok(shown) = host.tail_readable(handle, bounds.tail_lines) else { return false };
    let Some((prompt, true)) = exit_dialog(&shown.screen, &bounds.questions, &bounds.dialog).map(|(p, is)| (p.clone(), is)) else { return false };
    let read = || host.tail(handle, bounds.tail_lines).map_err(|e| e.to_string());
    let answer = exit_dialog_answer(&prompt, crate::cliprompt::Answer::Option(bounds.dialog.clone()));
    let send = |keys: &str| host.answer(handle, keys).map_err(|e| e.to_string());
    crate::cliprompt::answer(&answer, step_s, &read, &send, &mut |s| (clock.sleep)(s)).is_ok()
}

/// Text typed into a Claude Code pane to end its CLI cleanly (prior default of seats.relaunch_now_exit_text).
const CLAUDE_EXIT_TEXT: &str = "/exit";

pub fn exit_text(record: &Map<String, Value>, _settings: &dyn Settings) -> Option<String> {
    match record.get("harness").and_then(Value::as_str) {
        Some("claude" | "claude-native" | "claude-proxy") => Some(CLAUDE_EXIT_TEXT.to_owned()),
        Some(crate::recipe::VENDOR_CLI) => crate::recipe::program_row(record).and_then(|f| f.exit_text).map(str::to_owned),
        _ => None,
    }
}

/// The relaunch of `seat` that does not wait for its turn to end, as its family takes it: `--now` types the family's exit
/// text ([`exit_text`]), and a family that names none is ended by its pane. Every message that gives this advice asks here.
pub fn at_once(seat: &str, exit_text: Option<&str>) -> String {
    format!("fleet seat relaunch {seat} {}", if exit_text.is_some() { "--now" } else { "--no-drain" })
}

/// [`at_once`] as a message says it, with what it does to the turn.
pub fn cuts_the_turn(seat: &str, exit_text: Option<&str>) -> String {
    let verb = at_once(seat, exit_text);
    if exit_text.is_some() { format!("`{verb} \"WHY\"` interrupts the turn") } else { format!("`{verb}` ends its pane's process and the turn with it") }
}

/// The seat's live main processes, each with the start time it was seen at (a later process under the same pid is not
/// it), and the session leaders and env pane handles that tie it to a pane.
struct Old {
    pids: BTreeMap<i32, Option<u64>>,
    leaders: BTreeSet<i64>,
    env_panes: BTreeSet<String>,
}

fn old_processes(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> Old {
    let mut old = Old { pids: BTreeMap::new(), leaders: BTreeSet::new(), env_panes: BTreeSet::new() };
    let mains = census.rows.iter().filter(|r| !r.child && !r.headless);
    for row in mains.filter(|r| r.seat.as_deref() == Some(seat) || census.by_seat.get(seat).is_some_and(|p| p.contains(&r.pid))) {
        old.pids.insert(row.pid, Some(row.starttime));
        old.leaders.extend(row.leader.map(i64::from));
        old.env_panes.extend(row.pane.clone());
    }
    let not_main = |pid: &i32| census.rows.iter().any(|r| r.pid == *pid && (r.child || r.headless));
    let unrowed = census.by_seat.get(seat).into_iter().flatten().copied().filter(|p| !not_main(p));
    let holders = crate::wake::relaunch::session_holders(record, proc_root).unwrap_or_default().into_iter().filter(|pid| !census.stranger(*pid));
    for pid in unrowed.chain(holders) {
        old.pids.entry(pid).or_insert_with(|| crate::wake::relaunch::stat_info(proc_root, pid).ok().map(|(_, born)| born));
    }
    old.leaders.extend(old.pids.keys().map(|p| i64::from(*p)));
    // A seat started through a launch shell (`/bin/sh -c <cli> …`, the vendor-cli launch line) has that shell as its
    // pane's leader. The session leader that is the direct parent of one of the seat's own processes is the seat's
    // too; any other leader is not.
    let proc = crate::census::RealProc { root: proc_root.to_owned() };
    for pid in old.pids.keys().copied().collect::<Vec<_>>() {
        if let Ok(Some(stat)) = crate::census::ProcFs::stat(&proc, pid) {
            if stat.ppid > 1 && stat.ppid == stat.session {
                old.leaders.insert(i64::from(stat.ppid));
            }
        }
    }
    old
}

/// The processes a relaunch of `seat` would end, by the one census its stop acts on ([`custody_pane`]): what they still hold is
/// asked of each before it ends them. None named is no proof that none runs.
pub(crate) fn would_end(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path) -> Vec<i32> {
    old_processes(seat, record, census, proc_root).pids.into_keys().collect()
}

/// Whether `pid` is the one process a relaunch of `seat` would end: `--expect-pid`, asked by the callers that judged ONE process (crate::seatmem, crate::harnessver), so a seat that came back on another process since, or that runs two, is left alone.
pub fn expect_held(seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, pid: i32) -> Result<(), String> {
    if !census.complete() {
        return Err(format!("its process census did not read complete, so whether {seat} still runs as the process {pid} that was asked about is UNKNOWN"));
    }
    let old = old_processes(seat, record, census, proc_root).pids;
    let named = |p: &i32| census.by_seat.get(seat).is_some_and(|pids| pids.contains(p)) || census.rows.iter().any(|r| r.pid == *p && r.seat.as_deref() == Some(seat));
    let mains: BTreeMap<i32, Option<u64>> = old.iter().filter(|(p, _)| named(p)).map(|(p, born)| (*p, *born)).collect();
    let live = if mains.is_empty() { old } else { mains };
    if live.keys().eq([&pid]) { return Ok(()); }
    if ended(proc_root, pid, None) { return Err(format!("process {pid} is not running")); }
    Err(format!("{seat} runs as {} now, not the process {pid} that was asked about", if live.is_empty() { "nothing".to_owned() } else { pid_list(&live) }))
}

fn pid_list(pids: &BTreeMap<i32, Option<u64>>) -> String {
    pids.keys().map(|p| format!("pid {p}")).collect::<Vec<_>>().join(", ")
}

/// Whether `pid` (seen born at `born`) has ended: no stat, a zombie, or another process under its pid. A stat that will not
/// read for another reason is not proof it ended.
pub(crate) fn ended(proc_root: &Path, pid: i32, born: Option<u64>) -> bool { matches!(runs(proc_root, pid, born), Ok(false)) }

/// Whether `pid` still runs as the process seen born at `born`; Err when that cannot be told, which proves neither.
pub(crate) fn runs(proc_root: &Path, pid: i32, born: Option<u64>) -> Result<bool, String> {
    match crate::wake::relaunch::stat_info(proc_root, pid) {
        Err(std::io::ErrorKind::NotFound) => Ok(false),
        Err(why) => Err(format!("pid {pid} did not read ({why})")),
        Ok((state, _)) if matches!(state.as_str(), "Z" | "X" | "x") => Ok(false),
        Ok((_, now)) => born.map(|b| b == now).ok_or_else(|| format!("pid {pid} runs, but the start time it was queued with is not on record")),
    }
}

/// The pane `seat`'s live process runs in, by PID custody, and that process's pids with the start time each was seen at:
/// `Ok((handle, pids))`, else `Err(why)` naming what did not prove, with nothing typed. The one custody read every key a
/// relaunch types goes through: `--now`'s Escape and exit, `--no-drain`'s close, and the queued relaunch's exit
/// (crate::relaunchqueue). `verb` heads each refusal.
pub fn custody_pane(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, verb: &str) -> Result<(String, BTreeMap<i32, Option<u64>>), String> {
    custody_target(host, seat, record, census, proc_root, verb).map(|(pane, pids)| (pane.handle, pids))
}

pub(crate) fn custody_target(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, verb: &str) -> Result<(crate::host::Pane, BTreeMap<i32, Option<u64>>), String> {
    let old = old_processes(seat, record, census, proc_root);
    if old.pids.is_empty() {
        return Err(format!("{verb}: {seat}'s process is live by its family's proof, but no pid{} names it, so nothing can be typed into its pane or waited on; nothing was typed, stopped or started", census.unproven(seat).map(|why| format!(" of this fleet home ({why})")).unwrap_or_default()));
    }
    let runs = pid_list(&old.pids);
    let panes = host.list(None).map_err(|e| format!("{verb}: {seat} runs ({runs}) but its pane host did not answer ({e}), so nothing was typed into it, nothing was stopped and nothing was started"))?;
    let live: Vec<_> = panes.iter().filter(|p| p.live()).collect();
    let by_pid = live.iter().find(|p| p.leader.is_some_and(|l| old.leaders.contains(&l)))
        .or_else(|| live.iter().find(|p| old.env_panes.contains(&p.handle)));
    let by_handle = record.get("handle").and_then(Value::as_str).and_then(|h| live.iter().find(|p| p.handle == h));
    let owns = |pid, session| owns_process(&old.pids, proc_root, pid, session);
    let mut refusal = None;
    for pane in [by_pid, by_handle].into_iter().flatten() {
        let leader = host.custody_leader(pane, &owns).map_err(|e| format!("{verb}: {seat} runs ({runs}) but {e}; nothing was typed, stopped or started"))?;
        match leader {
            Some(leader) if old.leaders.contains(&leader) => {
                let mut target = (**pane).clone();
                target.leader = Some(leader);
                return Ok((target, old.pids));
            }
            None => { refusal.get_or_insert_with(|| format!("its pane {} names no leader process, so whether it is still {seat}'s is unknown", pane.handle)); }
            Some(leader) => { refusal.get_or_insert_with(|| format!("its pane {} is now held by another process (leader {leader}, not one of {seat}'s own)", pane.handle)); }
        }
    }
    let why = refusal.unwrap_or_else(|| "no live pane is its".to_owned());
    Err(format!("{verb}: {seat} runs ({runs}) but {why}, so nothing was typed into it, nothing was stopped and nothing was started"))
}

/// The proof a close by handle needs when no live process of the seat's own names its pane: a handle may have passed to
/// somebody else (a tmux name is free again once its program is gone). `pane` is `seat`'s only when a process of the seat's
/// runs in it, its leader is the process the record names (pid and birth), it is the very pane the record names for good
/// ([`crate::record::PANE_KEY`]), its leader carries the mark a start in this pane leaves ([`crate::freezer::PANE_ENV`]), or
/// the host's own record of the process proves it. A herdr pane without the seat's process has none of these: no record keeps
/// its `terminal_id`, and a label passes on. -> its leader with its birth, for a wait or a signal; `Err` says what stands there.
pub(crate) fn proven_pane(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, pane: &crate::host::Pane) -> Result<Option<(i32, u64)>, String> {
    use crate::census::{ProcFs, RealProc};
    let proc = RealProc { root: proc_root.to_owned() };
    // A host whose list names no leader is asked for this one pane's, as a stop's custody asks it ([`custody_target`]).
    let asked = || {
        let old = old_processes(seat, record, census, proc_root);
        if old.pids.is_empty() { return None; }
        host.custody_leader(pane, &|pid, session| owns_process(&old.pids, proc_root, pid, session)).ok().flatten().filter(|l| old.leaders.contains(l))
    };
    let leader = pane.leader.or_else(asked).and_then(|p| i32::try_from(p).ok()).filter(|&p| p > 0);
    let birth = |pid| match crate::wake::relaunch::stat_info(proc_root, pid) {
        Ok((state, _)) if matches!(state.as_str(), "Z" | "X" | "x") => Ok(None),
        Ok((_, born)) => Ok(Some((pid, born))),
        Err(std::io::ErrorKind::NotFound) => Ok(None),
        Err(kind) => Err(format!("its pane {} leader pid {pid} did not read ({kind:?}), so whether it ended cannot be proven", pane.handle)),
    };
    let led = leader.map_or(Ok(None), birth)?;
    let here = |r: &&crate::census::Row| !r.child && !r.headless && if leader.is_some() { r.leader == leader } else { r.pane.as_deref() == Some(pane.handle.as_str()) };
    let mains: Vec<_> = census.rows.iter().filter(here).filter_map(|r| r.seat.as_deref()).collect();
    let text = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let recorded = || led.is_some_and(|(pid, born)| record.get("session_pid").and_then(Value::as_i64) == Some(i64::from(pid)) && text("session_pid_identity") == Some(format!("proc:{born}").as_str()));
    let keyed = || pane.pane_key.is_some() && pane.pane_key.as_deref() == text(crate::record::PANE_KEY);
    // The mark is in the leader's environ, or, where the shell tmux started stays the leader, at the head of the one line it
    // was given: `<shell> -c LINE`, nothing after it.
    let marked = |pid: i32| {
        let word = format!("{}={}", crate::freezer::PANE_ENV, pane.handle);
        let given = format!("export {word}; ");
        let words = |name: &str| proc.file(pid, name).unwrap_or_default().split(|b| *b == 0).filter(|w| !w.is_empty()).map(<[u8]>::to_vec).collect::<Vec<_>>();
        words("environ").iter().any(|kv| kv == word.as_bytes()) || matches!(words("cmdline").as_slice(), [_, flag, line] if flag == b"-c" && line.starts_with(given.as_bytes()))
    };
    let proven = mains.contains(&seat) || mains.is_empty() && (recorded() || keyed() || led.is_some_and(|(pid, _)| marked(pid)) || host.vouches(pane));
    // The leader read last is the one the proof was read from.
    if proven && leader.map_or(Ok(None), birth)? == led { return Ok(led); }
    let what = match (mains.first(), leader) {
        (Some(other), _) => format!("seat {other} runs in it"),
        (None, Some(pid)) => format!("process {pid} ({}) leads it", proc.file(pid, "comm").map_or("name unread".into(), |c| String::from_utf8_lossy(&c).trim().to_owned())),
        (None, None) => "its host names no process in it".to_owned(),
    };
    Err(format!("nothing proves its pane {} on {} is still its own ({what}); look at it, and close it yourself if you do not need it", pane.handle, host.name()))
}

/// The seat's original process, still in the session that the host reports for this pane.
fn owns_process(pids: &BTreeMap<i32, Option<u64>>, proc_root: &Path, pid: i32, session: i32) -> bool {
    use crate::census::{ProcFs, RealProc};
    let Some(&Some(born)) = pids.get(&pid) else { return false };
    let proc = RealProc { root: proc_root.to_owned() };
    matches!(proc.stat(pid), Ok(Some(stat)) if stat.session == session && stat.starttime == born)
}

/// `NotYet` includes an unread list. After the wait a handle alone is no reason to close a tab:
/// require the same live pty and leader, and a surviving original process in that session. If we
/// cannot prove this, leave the tab alone and let the ordinary exit wait decide the result.
fn still_in_pane(host: &dyn PaneHost, target: &crate::host::Pane, pids: &BTreeMap<i32, Option<u64>>, census: &Census, proc_root: &Path, left: f64) -> bool {
    let Some(leader) = target.leader else { return false };
    if left <= 0.0 || !left.is_finite() || target.pty.as_deref().is_none_or(str::is_empty) { return false; }
    let Ok(rows) = host.list(Some(left)) else { return false };
    let mut named = rows.iter().filter(|p| p.handle == target.handle);
    let Some(pane) = named.next() else { return false };
    if named.next().is_some() || !pane.live() || pane.pty != target.pty || pane.leader != target.leader { return false; }
    pids.iter().any(|(&pid, born)| {
        let in_session = i64::from(pid) == leader || census.rows.iter().any(|r| r.pid == pid && r.leader.map(i64::from) == Some(leader));
        in_session && born.is_some() && crate::wake::relaunch::stat_info(proc_root, pid)
            .is_ok_and(|(state, at)| !matches!(state.as_str(), "Z" | "X" | "x") && *born == Some(at))
    })
}

/// The way past a box `--now` will not type over: `--no-drain` ends the pane's process whatever its box holds, and the text in it goes with the process.
fn past_a_held_box(seat: &str) -> String {
    format!("`fleet seat relaunch {seat} --no-drain` ends its pane's process instead, with what its box holds")
}

/// What a restart nobody asked for by name ends on ([`Stop::Interrupt`]). NOT KNOWN IS NOT EMPTY: its exit went
/// into a box fleet could not read, and what a person had half typed there would have gone with the program.
pub const BOX_UNREAD: &str = "its input box did not read, so whether a person's line stands in it is not known";

/// The screen of `handle` kept in `file` (private: it may show anything), the newest over the last; what the answer says of it.
fn keep_screen(host: &dyn PaneHost, handle: &str, file: &Path, lines: usize) -> String {
    let kept = host.tail(handle, lines).map_err(|e| e.to_string()).and_then(|screen| {
        if screen.trim().is_empty() { return Err("the screen read blank".to_owned()); }
        fleetd_infra::fs::replace_atomic(file, screen.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
    });
    match kept {
        Ok(_) => format!("the box could not be read; the last screen is kept in {}", file.display()),
        Err(why) => format!("the box could not be read, and nothing could be kept ({why})"),
    }
}

/// What a stop refused by its `still` says: the seat may be stopped only between turns, and it no longer reads so.
pub const TURN_STARTED: &str = "a turn started, or its turn did not read, at its stop";

/// Heads the line of a stop's answer that names what still runs.
pub(crate) const LEFT_RUNNING: &str = "still running, started under it";

/// Programs that serve more than one agent, by `comm`: never ended for one, whosever words they carry.
const SHARED: [&str; 5] = ["fleetd", "fabd", "sccache", "tmux: server", "gpg-agent"];

/// Whether `proc_dir` (`/proc/<pid>`) is an OpenSSH ControlMaster mux process.
/// OpenSSH rewrites `argv[0]` via `setproctitle("ssh: %s [mux]", ...)` while leaving `/proc/<pid>/comm` as `"ssh"`,
/// so checking `cmdline` spares a shared mux master while still ending an ordinary `ssh` command a seat ran.
pub(crate) fn is_ssh_control_master(proc_dir: &Path) -> bool {
    // fail-open-allow: an unread comm cannot prove a ControlMaster; cmdline check or caller's fail-open comm check decides.
    if std::fs::read_to_string(proc_dir.join("comm")).is_ok_and(|c| c.trim_end().starts_with("ssh:")) {
        return true;
    }
    // fail-open-allow: an unread cmdline (process already exited or permission denied) proves no ControlMaster.
    std::fs::read(proc_dir.join("cmdline")).is_ok_and(|raw| raw.starts_with(b"ssh:"))
}

/// Whether `proc_dir` (`/proc/<pid>`) is a shared server that serves more than one agent and must not be ended for one.
pub(crate) fn is_shared_server(proc_dir: &Path) -> bool {
    // fail-open-allow: a name that does not read counts as shared, so its process is left alone.
    let Ok(comm) = std::fs::read_to_string(proc_dir.join("comm")) else { return true };
    SHARED.contains(&comm.trim_end()) || is_ssh_control_master(proc_dir)
}

/// What runs below a seat's processes, each with its birth, noted while they live: one that outlives its parent is under
/// process 1, and nothing then says whose it was. What the census names another seat's or a stranger's is never signalled,
/// and nothing below it is read.
pub(crate) struct Below<'a> {
    seat: &'a str,
    census: &'a Census,
    proc_root: &'a Path,
    own: BTreeMap<i32, Option<u64>>,
    theirs: BTreeMap<i32, Option<u64>>,
}

impl<'a> Below<'a> {
    pub(crate) fn new(seat: &'a str, census: &'a Census, proc_root: &'a Path) -> Self {
        Below { seat, census, proc_root, own: BTreeMap::new(), theirs: BTreeMap::new() }
    }

    /// What is another seat's or a stranger's, and so is never signalled and nothing below it is read.
    pub(crate) fn another_s(&self, pid: i32) -> bool {
        let named = |r: &crate::census::Row| r.pid == pid && r.seat.as_deref().is_some_and(|s| s != self.seat);
        self.census.stranger(pid) || self.census.rows.iter().any(named) || self.census.waiters.iter().any(|(s, pids)| s != self.seat && pids.contains(&pid))
    }

    /// Adds what runs now below `roots`, and below what was noted before, while each still is the process seen.
    pub(crate) fn note(&mut self, roots: &BTreeMap<i32, Option<u64>>) {
        let at: Vec<i32> = roots.iter().chain(&self.own).filter(|&(&p, &b)| runs(self.proc_root, p, b) == Ok(true)).map(|(p, _)| *p).collect();
        for root in at {
            let found = crate::working::below(self.proc_root, i64::from(root), &|p| self.another_s(p));
            for (pid, born, _) in found.into_iter().filter(|(pid, ..)| !roots.contains_key(pid)) {
                let theirs = self.another_s(pid);
                if theirs { &mut self.theirs } else { &mut self.own }.insert(pid, Some(born));
            }
        }
    }

    /// Adds what the seat started and left in the background: its parent has ended, so no walk of parents reaches it.
    /// Proven this seat's only by all three words that what a start runs in its pane inherits: the seat's name, this
    /// pane's `handle` and this fleet home. A person's own shell may carry the seat's name and is not it. An environ that
    /// does not read proves nothing. Asked before the stop begins, so nothing a later start runs is taken.
    pub(crate) fn left_behind(&mut self, handle: &str, global_dir: &Path) {
        if self.proc_root != Path::new("/proc") { return; }
        // fail-open-allow: a table that does not list finds nothing, and nothing is ended.
        let Ok(listed) = std::fs::read_dir(self.proc_root) else { return };
        for pid in listed.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok()) {
            let at = self.proc_root.join(pid.to_string());
            // fail-open-allow: an environ that does not read proves nothing, so its process is left alone.
            let Ok(raw) = std::fs::read(at.join("environ")) else { continue };
            let env = crate::wake::waiters::env_of(&raw);
            let says = |name: &str, word: &str| env.get(name).is_some_and(|v| v == word);
            if !says("FLEET_CHAT_NAME", self.seat) || !says(crate::freezer::PANE_ENV, handle) || !crate::census::of_fleet_home(&env, global_dir) {
                continue;
            }
            let Ok((_, born)) = crate::wake::relaunch::stat_info(self.proc_root, pid) else { continue };
            let shared = is_shared_server(&at);
            if shared || self.another_s(pid) { &mut self.theirs } else { &mut self.own }.insert(pid, Some(born));
        }
    }

    /// Once the seat's processes have ended: what they left gets a moment to end itself, then SIGTERM, then SIGKILL. -> the
    /// line that names by pid what still runs, when anything does.
    pub(crate) fn end(mut self, typed: &mut Vec<String>) -> Option<String> {
        use fleetd_infra::proc::{SIGKILL, SIGTERM};
        let proc_root = self.proc_root;
        let prune = |m: &mut BTreeMap<i32, Option<u64>>| m.retain(|p, b| !ended(proc_root, *p, *b));
        for (sig, wait_s) in [(None, POST_CLOSE_GRACE_S), (Some((SIGTERM, "SIGTERM")), SIGTERM_GRACE_S), (Some((SIGKILL, "SIGKILL")), SIGKILL_REAP_S)] {
            prune(&mut self.own);
            if self.own.is_empty() || proc_root != Path::new("/proc") { break; }
            if let Some((sig, name)) = sig {
                self.note(&BTreeMap::new());
                let sent = self.own.iter().filter(|&(&p, &b)| signals(p, b, sig)).count();
                if sent > 0 { typed.push(format!("{name} to {sent} process(es) it had started")); }
            }
            let until = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(wait_s);
            for &pid in self.own.keys() {
                // A wait that does not answer is no proof: the look below decides.
                if let Ok(pid) = u32::try_from(pid) { let _ = fleetd_infra::wait::wait_gone(pid, Some(until.saturating_duration_since(std::time::Instant::now()))); }
            }
        }
        prune(&mut self.own);
        prune(&mut self.theirs);
        let named = |m: &BTreeMap<i32, Option<u64>>, why: &str| m.keys().map(|p| format!("pid {p} {why}")).collect::<Vec<_>>();
        let left = [named(&self.own, "(did not end)"), named(&self.theirs, "(not its own, left alone)")].concat();
        (!left.is_empty()).then(|| format!("{LEFT_RUNNING}: {}; look with `ps` and end each by its number", left.join(", ")))
    }
}

/// Bounded escalation windows inside `NOW_EXIT_DEFAULT_S` after a pane closes:
/// give pane closure (`SIGHUP`/EOF) a brief window to finish cleanly, then `SIGTERM`, then `SIGKILL` + reap wait.
const POST_CLOSE_GRACE_S: f64 = 2.0;
const SIGTERM_GRACE_S: f64 = 5.0;
/// The share of a short exit bound each window may take, so that a kill and its reap always have time left.
const POST_CLOSE_SHARE: f64 = 0.25;
const SIGTERM_SHARE: f64 = 0.7;
const SIGKILL_REAP_S: f64 = 2.0;

/// Deliver `sig` to each surviving proved seat PID (or its own process group when it is a group leader, sparing
/// our own PID/PGID and any recycled PID whose start time no longer matches). Returns true if at least one signal
/// was delivered.
fn escalate_live(live: &BTreeMap<i32, Option<u64>>, sig: i32) -> bool {
    live.iter().fold(false, |signaled, (&pid, &born)| signals(pid, born, sig) || signaled)
}

/// The end of one hung CLI process (crate::hangrestart), the way a stop ends one: SIGTERM to it (pid AND start), its grace,
/// then SIGKILL to its running commands and to it. `still` is asked right before the first signal: its Err ends nothing.
pub(crate) fn end_one(proc_root: &Path, pid: i32, born: u64, still: &dyn Fn() -> Result<(), String>) -> Result<Vec<&'static str>, String> {
    still()?;
    let gone = |within_s: f64| {
        let until = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(within_s);
        while !ended(proc_root, pid, Some(born)) {
            if std::time::Instant::now() >= until { return false; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        true
    };
    if !signals(pid, Some(born), fleetd_infra::proc::SIGTERM) {
        return Err(format!("pid {pid} could not be signalled as the process it was; nothing was ended"));
    }
    if gone(SIGTERM_GRACE_S) { return Ok(vec!["SIGTERM"]); }
    let shells = crate::working::tool_trees(proc_root, i64::from(pid)).into_iter().map(|(pid, born)| (pid, Some(born))).collect();
    escalate_live(&shells, fleetd_infra::proc::SIGKILL);
    signals(pid, Some(born), fleetd_infra::proc::SIGKILL);
    if gone(SIGKILL_REAP_S) { Ok(vec!["SIGTERM", "SIGKILL"]) } else { Err(format!("pid {pid} still runs after SIGKILL")) }
}

/// Whether `sig` went to this one process; signal 0 asks whether one may, and sends none.
fn signals(pid: i32, born: Option<u64>, sig: i32) -> bool {
    use fleetd_infra::proc::VerifiedSignalOutcome::{SignaledGroup, SignaledPid};
    let (Some(start), Ok(pid)) = (born, u32::try_from(pid)) else { return false };
    matches!(fleetd_infra::proc::signal_verified(pid, start, sig), Ok(SignaledGroup | SignaledPid))
}

fn still_running_err(verb: &str, seat: &str, how: &Stop<'_>, bounds: &Bounds, live: &BTreeMap<i32, Option<u64>>, typed: &[String]) -> String {
    if matches!(how, Stop::End) {
        let raw_pids = live.keys().map(i32::to_string).collect::<Vec<_>>().join(" ");
        let first = live.keys().next().copied().unwrap_or(0);
        return format!(
            "{verb}: {seat} is still running after {}s ({}); it was sent {} and did not exit, so it is NOT stopped. End it by hand with `kill -9 {raw_pids}` (or `kill -9 -- -{first}` if it leads its process group)",
            bounds.exit_s,
            pid_list(live),
            typed.join(", ")
        );
    }
    format!(
        "{verb}: {seat} is still running after {}s ({}); it was sent {} and nothing was started, so the seat never runs twice. Once it has ended, `fleet seat relaunch {seat}` starts it; `fleet seat stop {seat}` ends it by its pane",
        bounds.exit_s,
        pid_list(live),
        typed.join(", ")
    )
}

/// The one wait a stop runs: while any pid of `live` still runs as the process seen born, note what runs below it,
/// escalate `SIGTERM` then `SIGKILL` (its running commands first, spared what another seat runs) once
/// `can_escalate`, and look again — inside `deadline`, or the `SIGKILL` reap window once a SIGKILL went. `typed`
/// takes each escalation line as it goes. `after_each_sleep`, when given, runs after every sleep and its `Some(line)`
/// joins `typed` (`stop_first`'s exit-dialog confirm). `Ok(())` only once every process is proven gone; `Err` names
/// the processes still alive at the refusal, for [`still_running_err`].
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn wait_live_ended(
    live: &mut BTreeMap<i32, Option<u64>>,
    below: &mut Below<'_>,
    typed: &mut Vec<String>,
    proc_root: &Path,
    bounds: &Bounds,
    deadline: f64,
    can_escalate: bool,
    clock: &mut BoxClock<'_>,
    mut after_each_sleep: Option<&mut dyn FnMut(&mut BoxClock<'_>, f64) -> Option<String>>,
) -> Result<(), BTreeMap<i32, Option<u64>>> {
    let look_s = if bounds.look_s.is_finite() { bounds.look_s.max(0.01) } else { 0.01 };
    let wait_start = (clock.now)();
    let remaining = (deadline - wait_start).max(0.0);
    let post_close_grace = POST_CLOSE_GRACE_S.min(remaining * POST_CLOSE_SHARE);
    let after_term = (remaining - post_close_grace).max(0.0);
    let term_grace = SIGTERM_GRACE_S.min(after_term * SIGTERM_SHARE);
    let term_at = wait_start + post_close_grace;
    let kill_at = term_at + term_grace;
    let mut sent_term = false;
    let mut sent_kill = false;
    let mut kill_deadline: Option<f64> = None;
    loop {
        live.retain(|pid, b| !ended(proc_root, *pid, *b));
        if live.is_empty() {
            break;
        }
        below.note(live);
        let now = (clock.now)();
        let left = deadline - now;
        if can_escalate && !sent_term && now >= term_at {
            sent_term = true;
            if escalate_live(live, fleetd_infra::proc::SIGTERM) {
                typed.push("SIGTERM".to_owned());
            }
            live.retain(|pid, b| !ended(proc_root, *pid, *b));
            if live.is_empty() {
                break;
            }
        }
        if can_escalate && sent_term && !sent_kill && now >= kill_at {
            sent_kill = true;
            let shells: BTreeMap<i32, Option<u64>> = live.iter()
                .filter(|&(&pid, &b)| signals(pid, b, 0))
                .flat_map(|(pid, _)| crate::working::tool_trees(proc_root, i64::from(*pid))).filter(|(pid, _)| !below.another_s(*pid)).map(|(pid, born)| (pid, Some(born))).collect();
            if escalate_live(&shells, fleetd_infra::proc::SIGKILL) {
                typed.push(format!("SIGKILL to {} process(es) of its running commands", shells.len()));
            }
            if escalate_live(live, fleetd_infra::proc::SIGKILL) {
                typed.push("SIGKILL".to_owned());
                kill_deadline = Some((now + SIGKILL_REAP_S).min(deadline));
            }
            live.retain(|pid, b| !ended(proc_root, *pid, *b));
            if live.is_empty() {
                break;
            }
        }
        let eff_deadline = kill_deadline.unwrap_or(deadline);
        let eff_left = eff_deadline - now;
        if !eff_left.is_finite() || eff_left <= 0.0 || !left.is_finite() || left <= 0.0 {
            return Err(std::mem::take(live));
        }
        let next_step = if can_escalate {
            let next_stage = if !sent_term {
                (term_at - now).max(1e-6)
            } else if !sent_kill {
                (kill_at - now).max(1e-6)
            } else {
                eff_left
            };
            let poll_cap = if sent_term { look_s.min(0.25) } else { look_s };
            eff_left.min(poll_cap).min(next_stage)
        } else {
            left.min(look_s)
        };
        (clock.sleep)(next_step);
        if let Some(line) = after_each_sleep.as_mut().and_then(|after| (*after)(clock, look_s)) {
            typed.push(line);
        }
    }
    Ok(())
}

/// Wait for one pane leader `leader` (born at `born`) to exit after `host.stop(handle)` in the no-census-row
/// fallback path of `fleet seat stop`/`close`, escalating `SIGTERM` -> `SIGKILL` within `bounds.exit_s`.
/// Returns `Ok(())` only once the process is proven gone; else `Err` naming the surviving PID and `kill -9`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_pane_leader_ended(
    seat: &str,
    handle: &str,
    leader: i32,
    born: u64,
    proc_root: &Path,
    bounds: &Bounds,
    verb: &str,
    clock: &mut BoxClock<'_>,
    mut below: Below<'_>,
) -> Result<Option<String>, String> {
    let exit_s = if bounds.exit_s.is_finite() { bounds.exit_s.max(0.0) } else { 0.0 };
    let deadline = (clock.now)() + exit_s;
    let can_escalate = proc_root == Path::new("/proc") && exit_s > 0.0;
    let mut live = BTreeMap::from([(leader, Some(born))]);
    let mut typed = vec![format!("its pane {handle} closed")];
    let live_at_refusal = wait_live_ended(&mut live, &mut below, &mut typed, proc_root, bounds, deadline, can_escalate, clock, None).err();
    if let Some(live) = live_at_refusal {
        return Err(still_running_err(verb, seat, &Stop::End, bounds, &live, &typed));
    }
    Ok(below.end(&mut typed))
}

/// [`stop_first`] on `bounds` and the box's own clock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stop_first_now(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, how: &Stop<'_>, still: &dyn Fn() -> Result<(), String>, bounds: &Bounds, verb: &str) -> Result<Vec<String>, String> {
    let t0 = std::time::Instant::now();
    let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
    let mut clock = BoxClock { sleep: &mut sleep, now: &mut now };
    stop_first(host, seat, record, census, proc_root, how, still, bounds, verb, &mut clock)
}

/// End `seat`'s live process `how` and wait for it: `Ok(typed)` (what went into its pane) once every one of its processes
/// is gone, else `Err(why)`, with nothing started. `still` is asked last before the first key or close: an `Err` of it
/// leaves the process untouched ([`TURN_STARTED`]). `verb` heads each refusal (`fleet seat relaunch --now`).
#[allow(clippy::too_many_arguments)] // stop-and-start inputs: seat, record, census, pane host, bounds, clock
pub fn stop_first(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, how: &Stop<'_>, still: &dyn Fn() -> Result<(), String>, bounds: &Bounds, verb: &str, clock: &mut BoxClock<'_>) -> Result<Vec<String>, String> {
    let (target, pids) = custody_target(host, seat, record, census, proc_root, verb)?;
    let handle = target.handle.clone();
    // Noted before a key or a close, and again at every look while the seat's processes live.
    let mut below = Below::new(seat, census, proc_root);
    below.note(&pids);
    let still = || still().map_err(|why| format!("{verb}: {seat}: {TURN_STARTED} ({why}); nothing was typed, stopped or started"));
    let mut typed: Vec<String> = Vec::new();
    let refused_key = |e: HostError, typed: &[String]| format!("{verb}: the pane host refused what was typed into {seat} ({e}), after {}; nothing was started",
        if typed.is_empty() { "nothing".to_owned() } else { typed.join(", ") })
        + &if e.code() == Some(crate::cliprompt::ASKING) { format!("; {}", past_a_held_box(seat)) } else { String::new() };
    let exit_s = if bounds.exit_s.is_finite() { bounds.exit_s.max(0.0) } else { 0.0 };
    let mut deadline = (clock.now)() + exit_s;
    let mut escalate = false;
    match how {
        Stop::Interrupt { exit_text, keep } => {
            // NO EXIT GOES WHERE ITS DIALOG CANNOT BE READ: fit a narrow pane before Escape/exit_text so `--now`
            // never strands a seat deaf at an unreadable exit dialog with no relaunch queue record.
            if !bounds.dialog.is_empty() {
                if let Ok(read) = host.tail_readable(&handle, bounds.tail_lines) {
                    if let Some(why) = read.narrow {
                        return Err(format!("{verb}: {seat}: {why}, so {exit_text} would open an exit dialog nobody can read; nothing was typed, nothing was stopped and nothing was started. `fleet seat relaunch {seat} --no-drain` ends its pane's process instead"));
                    }
                    if let Some(said) = read.fitted {
                        typed.push(said);
                    }
                }
            }
            let why = format!("`fleet seat relaunch {seat} --now`");
            let box_deadline = (clock.now)() + bounds.draft_wait_s.max(0.0);
            let mut screen = None;
            let mut box_free = |typed: &mut Vec<String>, clock: &mut BoxClock<'_>| -> Result<Option<String>, String> {
                let found = crate::host::wait_empty(host, &handle, box_deadline - (clock.now)(), &why, DRAFT_WAIT_LABEL, bounds.presence_settle_s, clock).map_err(|e| refused_key(e, typed))?;
                Ok(match (found, keep) {
                    (BoxWait::Empty, _) => None,
                    (BoxWait::Held(held), _) => Some(held),
                    (BoxWait::Unread, None) => Some(format!("{BOX_UNREAD}, and nobody asked for this restart by name (`fleet seat relaunch {seat} --now \"WHY\"` goes on and keeps the last screen)")),
                    (BoxWait::Unread, Some(file)) => {
                        // Before the first key that ends anything: the Escape may hand the box more, never take from this.
                        if screen.is_none() { typed.push(screen.insert(keep_screen(host, &handle, file, bounds.tail_lines)).clone()); }
                        None
                    }
                })
            };
            if let Some(held) = box_free(&mut typed, clock)? {
                return Err(format!("{verb}: {seat}: {held}; nothing was typed into it, nothing was stopped and nothing was started. Ask again once the box is empty; {}", past_a_held_box(seat)));
            }
            still()?;
            host.send(&handle, ESCAPE, false).map_err(|e| refused_key(e, &typed))?;
            typed.push("Escape".to_owned());
            (clock.sleep)(bounds.settle_s.max(0.0));
            if let Some(held) = box_free(&mut typed, clock)? {
                return Err(format!("{verb}: {seat} was sent Escape, and then {held}; its exit was not typed, nothing was stopped and nothing was started; {}", past_a_held_box(seat)));
            }
            host.send(&handle, exit_text, true).map_err(|e| refused_key(e, &typed))?;
            typed.push((*exit_text).to_owned());
            deadline = (clock.now)() + exit_s;
        }
        Stop::Close | Stop::End => {
            still()?;
            let refused = |e: HostError| format!("{verb}: the pane host refused to close {seat}'s pane {handle} ({e}); nothing was started");
            let ends = matches!(how, Stop::End);
            let owns = |pid, session| owns_process(&pids, proc_root, pid, session);
            typed.push(match host.stop_owned(&target, if ends { exit_s / 2.0 } else { exit_s }, &owns).map_err(refused)? {
                Stopped::InPlace => {
                    escalate = ends;
                    format!("the process in its pane {handle} ended, its tab kept")
                }
                Stopped::NotYet if ends && still_in_pane(host, &target, &pids, census, proc_root, deadline - (clock.now)()) => {
                    host.close_proven(&target).map_err(refused)?;
                    escalate = true;
                    format!("its pane {handle} closed (its process had not ended)")
                }
                Stopped::NotYet => {
                    escalate = ends;
                    format!("a stop of the process in its pane {handle}, its tab kept")
                }
                Stopped::Closed(why) if why.is_empty() => {
                    escalate = true;
                    format!("its pane {handle} closed")
                }
                Stopped::Closed(why) => {
                    escalate = true;
                    format!("its pane {handle} closed ({why})")
                }
            });
        }
    }
    let mut live = pids;
    let can_escalate = escalate && proc_root == Path::new("/proc") && exit_s > 0.0;
    let mut confirmed = bounds.dialog.is_empty() || !matches!(how, Stop::Interrupt { .. });
    let mut confirm_after_sleep = |clock: &mut BoxClock<'_>, step_s: f64| -> Option<String> {
        if confirmed { return None; }
        if confirm_exit_dialog(host, &handle, bounds, step_s, clock) {
            confirmed = true;
            Some(format!("Enter on {:?} (its exit dialog)", bounds.dialog))
        } else { None }
    };
    if let Some(live) = wait_live_ended(&mut live, &mut below, &mut typed, proc_root, bounds, deadline, can_escalate, clock, Some(&mut confirm_after_sleep)).err() {
        return Err(still_running_err(verb, seat, how, bounds, &live, &typed));
    }
    if let Some(left) = below.end(&mut typed) { typed.push(left); }
    Ok(typed)
}

#[cfg(test)]
mod left_behind_tests {
    use super::*;

    /// A process whose parent has ended, as `setsid nohup sleep &` in an agent's tool shell leaves it.
    /// `arg`: the seconds `sleep` waits, the pipe the script reads.
    fn detached(program: &Path, arg: &str, vars: &[(&str, &str)]) -> i32 {
        let mut sh = std::process::Command::new("/bin/sh");
        sh.args(["-c", "setsid \"$0\" \"$1\" >/dev/null 2>&1 & echo $!"]).arg(program).arg(arg).env_clear().env("PATH", "/usr/bin:/bin").envs(vars.iter().copied());
        let said = sh.output().expect("sh runs");
        let pid: i32 = String::from_utf8_lossy(&said.stdout).trim().parse().expect("its pid");
        let name = program.file_name().unwrap().to_string_lossy().into_owned();
        crate::testwait::until("the detached program runs", || std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim_end() == name));
        pid
    }

    /// What carries all three words is ended; a person's shell, another seat, another fleet home and a shared server
    /// run on.
    #[test]
    fn a_stop_ends_what_the_seat_detached_and_nothing_else() {
        if !Path::new("/proc/self/environ").exists() { return; }
        let root = std::env::temp_dir().join(format!("left-behind-{}", std::process::id()));
        let (global, other) = (root.join("home/_global"), root.join("other"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let shared = root.join("sccache");
        // A script that waits on a pipe nobody writes: a copy of `sleep` ends at once under this name where all of coreutils
        // is one program that goes by its own name (Ubuntu 26.04).
        std::fs::write(&shared, "#!/bin/sh\nread -r _ <\"$1\"\n").unwrap();
        std::fs::set_permissions(&shared, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let pipe = root.join("pipe").to_string_lossy().into_owned();
        assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&pipe).status().unwrap().success());
        let (home, other) = (root.join("home").to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
        let seat = format!("left-{}", std::process::id());
        let ours = [("FLEET_CHAT_NAME", seat.as_str()), ("ORCA_TERMINAL_HANDLE", "seat-left"), ("FLEET_HOME", home.as_str())];
        let sleep = Path::new("/bin/sleep");
        let ended_one = detached(sleep, "120", &ours);
        let kept = [
            ("a person's shell with the seat's name", detached(sleep, "120", &[ours[0], ours[2]])),
            ("another seat", detached(sleep, "120", &[("FLEET_CHAT_NAME", "somebody-else"), ours[1], ours[2]])),
            ("another fleet home", detached(sleep, "120", &[ours[0], ours[1], ("FLEET_HOME", other.as_str())])),
            ("a shared server", detached(&shared, &pipe, &ours)),
        ];
        let census = Census::default();
        let mut below = Below::new(&seat, &census, Path::new("/proc"));
        below.left_behind("seat-left", &global);
        let said = below.end(&mut Vec::new());
        let runs = |pid: i32| std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.rsplit(')').next().unwrap().trim_start().starts_with('Z'));
        let outcome: Vec<(&str, bool)> = kept.iter().map(|(who, pid)| (*who, runs(*pid))).collect();
        let ours_runs = runs(ended_one);
        for pid in kept.iter().map(|k| k.1).chain([ended_one]) {
            let _ = std::process::Command::new("/bin/kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(!ours_runs, "what the seat detached still runs");
        assert!(outcome.iter().all(|(_, runs)| *runs), "ended what was not proven the seat's: {outcome:?}");
        let said = said.expect("the shared server is named");
        assert!(said.contains(&format!("pid {} (not its own", kept[3].1)), "{said}");
    }

    #[test]
    fn shared_server_spares_gpg_agent_and_ssh_control_master_but_not_plain_ssh() {
        let root = std::env::temp_dir().join(format!("shared-server-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |name: &str, comm: Option<&str>, cmdline: Option<&[u8]>| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(c) = comm { std::fs::write(dir.join("comm"), format!("{c}\n")).unwrap(); }
            if let Some(cmd) = cmdline { std::fs::write(dir.join("cmdline"), cmd).unwrap(); }
            dir
        };
        assert!(is_shared_server(&mk("fleetd", Some("fleetd"), Some(b"fleetd\0"))));
        assert!(is_shared_server(&mk("fabd", Some("fabd"), Some(b"fabd\0"))));
        assert!(is_shared_server(&mk("sccache", Some("sccache"), Some(b"sccache\0"))));
        assert!(is_shared_server(&mk("tmux", Some("tmux: server"), Some(b"tmux\0"))));
        assert!(is_shared_server(&mk("gpg", Some("gpg-agent"), Some(b"gpg-agent\0--daemon\0"))));
        assert!(is_shared_server(&mk("ssh-mux", Some("ssh"), Some(b"ssh: /tmp/cm-sock [mux]\0"))));
        assert!(is_shared_server(&mk("ssh-comm", Some("ssh: /tmp/cm"), Some(b"ssh\0"))));
        assert!(is_shared_server(&mk("unreadable", None, None)));
        assert!(!is_shared_server(&mk("plain-ssh", Some("ssh"), Some(b"ssh\0host\0sleep\x0060\0"))));
        assert!(!is_shared_server(&mk("sleep", Some("sleep"), Some(b"sleep\x0060\0"))));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::host::{Pane, Start};

    use std::sync::atomic::{AtomicBool, Ordering};

    /// 369599 was the seat's own launch shell (`/bin/sh -c agy …`), session leader and parent of the seat's process
    /// 370303. A session leader that is the direct parent of one of the seat's own processes is the seat's; any other
    /// leader still is not.
    #[test]
    fn the_launch_shell_leading_the_seats_session_is_the_seats_own() {
        let root = std::env::temp_dir().join(format!("relaunch-wrapper-leader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let stat = |pid: i32, comm: &str, ppid: i32, session: i32, start: u64| {
            let dir = root.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut f: Vec<String> = vec!["S".into(), ppid.to_string(), session.to_string(), session.to_string()];
            f.extend(std::iter::repeat_n("0".to_string(), 15));
            f.push(start.to_string());
            f.extend(std::iter::repeat_n("0".to_string(), 30));
            std::fs::write(dir.join("stat"), format!("{pid} ({comm}) {}\n", f.join(" "))).unwrap();
        };
        stat(199, "sh", 1, 199, 50);
        stat(200, "agy", 199, 199, 51);
        stat(300, "sh", 1, 300, 60);
        stat(301, "agy", 300, 290, 61);
        let mut census = Census::default();
        census.by_seat.insert("s".into(), vec![200, 301]);
        let old = old_processes("s", &Map::new(), &census, &root);
        assert!(old.leaders.contains(&199), "the launch shell leading the seat's session is its own: {:?}", old.leaders);
        assert!(!old.leaders.contains(&300), "a parent that does not lead the seat's session is not: {:?}", old.leaders);
        assert!(!old.leaders.contains(&1), "init is never a seat's: {:?}", old.leaders);
        let _ = std::fs::remove_dir_all(&root);
    }


    #[derive(Default)]
    struct FakeHost {
        leader: i64,
        after_wait: Option<Vec<Pane>>,
        waited: AtomicBool,
        closed: AtomicBool,
    }

    impl PaneHost for FakeHost {
        fn name(&self) -> &str { "fake" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            if self.waited.load(Ordering::Relaxed) {
                return self.after_wait.clone().ok_or_else(|| HostError::unreadable("no fresh list"));
            }
            Ok(vec![Pane { handle: "p1".into(), alive: true, leader: Some(self.leader), pty: Some("orig".into()), ..Pane::default() }])
        }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Ok("p1".into()) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn send(&self, _handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> { Ok(()) }
        fn stop(&self, _handle: &str) -> Result<(), HostError> {
            self.closed.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn stop_in_place(&self, _: &str, _: f64) -> Result<Stopped, HostError> {
            self.waited.store(true, Ordering::Relaxed);
            Ok(Stopped::NotYet)
        }
    }

    #[test]
    fn delayed_close_requires_the_original_live_pane_after_the_wait() {
        let pid = std::process::id() as i32;
        let leader = i64::from(pid);
        let mut census = Census::default();
        census.by_seat.insert("s".into(), vec![pid]);
        let bounds = Bounds { draft_wait_s: 0.0, settle_s: 0.0, exit_s: 2.0, look_s: 0.1,
            dialog: String::new(), tail_lines: 1, presence_settle_s: 0.0, questions: Vec::new() };
        let pane = Pane { handle: "p1".into(), leader: Some(leader), pty: Some("orig".into()), alive: true, ..Pane::default() };
        for (after_wait, close) in [
            (Some(vec![Pane { leader: Some(leader + 1), ..pane.clone() }]), false),
            (Some(vec![Pane { pty: Some("changed".into()), ..pane.clone() }]), false),
            (Some(vec![]), false), (None, false), (Some(vec![pane]), true),
        ] {
            let host = FakeHost { leader, after_wait, ..Default::default() };
            let time = std::cell::Cell::new(0.0);
            let mut clock = BoxClock { now: &mut || time.get(), sleep: &mut |s| time.set(time.get() + s) };
            // The test process stays alive: even a successful mock close must not report exit.
            let result = stop_first(&host, "s", &Map::new(), &census, Path::new("/proc"), &Stop::End, &|| Ok(()), &bounds, "test", &mut clock);
            assert!(result.is_err() && host.waited.load(Ordering::Relaxed));
            assert_eq!(host.closed.load(Ordering::Relaxed), close, "after wait: {:?}", host.after_wait);
        }
    }

    #[test]
    fn stop_first_terminates_immediately_on_nan_exit_bound() {
        let pid = std::process::id() as i32;
        let host = FakeHost { leader: i64::from(pid), ..Default::default() };
        let mut census = Census::default();
        census.by_seat.insert("s".into(), vec![pid]);
        let bounds = Bounds {
            draft_wait_s: 1.0,
            settle_s: 0.0,
            exit_s: f64::NAN,
            look_s: f64::NAN,
            dialog: String::new(),
            tail_lines: 10,
            presence_settle_s: 0.0,
            questions: Vec::new(),
        };
        let mut sleeps = 0usize;
        let mut now = || 1000.0;
        let mut sleep = |_: f64| {
            sleeps += 1;
            assert!(sleeps <= 5, "stop_first entered an infinite loop on NaN exit_s");
        };
        let mut clock = BoxClock { sleep: &mut sleep, now: &mut now };
        let err = stop_first(&host, "s", &Map::new(), &census, Path::new("/proc"), &Stop::Close, &|| Ok(()), &bounds, "test", &mut clock).unwrap_err();
        assert!(err.contains("still running"), "{err}");
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn ended_reads_live_survivor_reused_birth_and_missing_pid_through_infra_seam() {
        use crate::census::ProcFs;

        let pid = std::process::id() as i32;
        let proc_root = Path::new("/proc");
        let stat = crate::census::RealProc::default()
            .stat(pid)
            .expect("live RealProc stat")
            .expect("live process is not zombie");
        let (state, start) = crate::wake::relaunch::stat_info(proc_root, pid)
            .expect("stat_info on /proc must read live process");
        assert_ne!(state, "Z");
        assert_eq!(start, stat.starttime, "stat_info and RealProc::stat must share the exact starttime unit");
        assert!(!ended(proc_root, pid, None), "live survivor must not read as ended");
        assert!(!ended(proc_root, pid, Some(stat.starttime)), "matching birth must not read as ended");
        assert!(ended(proc_root, pid, Some(stat.starttime.wrapping_add(1))), "mismatched birth proves pid reuse");
        assert!(ended(proc_root, 999_999_999, None), "absent pid must read as ended");
    }

    #[test]
    fn exit_dead_stat_reads_as_ended_and_gone() {
        let root = std::env::temp_dir().join(format!("fleet-relaunchstop-exit-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pid_dir = root.join("4242");
        std::fs::create_dir_all(&pid_dir).unwrap();
        let write_state = |state: &str| {
            let line = format!(
                "4242 (sh) {state} 1 4242 4242 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0 0\n"
            );
            std::fs::write(pid_dir.join("stat"), line).unwrap();
        };
        let mark = crate::wake::relaunch::ResidentMark { pid: 4242, born: Some(777) };

        write_state("S");
        assert!(!ended(&root, 4242, Some(777)));
        assert_eq!(crate::wake::relaunch::check_writer(&root, &mark), crate::wake::relaunch::WriterState::Alive);
        assert_eq!(crate::wake::rebind::proc_birth_identity(&root, 4242).as_deref(), Some("proc:777"));

        for dead in ["Z", "X", "x"] {
            write_state(dead);
            assert!(ended(&root, 4242, Some(777)), "state {dead} must read as ended");
            assert_eq!(
                crate::wake::relaunch::check_writer(&root, &mark),
                crate::wake::relaunch::WriterState::Gone,
                "state {dead} must read as WriterState::Gone",
            );
            assert_eq!(
                crate::wake::rebind::proc_birth_identity(&root, 4242),
                None,
                "state {dead} must carry no live birth identity",
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, unix))]
mod stop_escalation_tests {
    use super::*;
    use crate::host::{Pane, Start};
    use std::cell::Cell;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Ensures any spawned process group is cleaned up even if an assertion panics.
    struct GroupGuard {
        child: Option<Child>,
        pgid: i32,
        /// What its processes said on stderr: a file, so that reading it waits for none of them.
        stderr: std::fs::File,
    }

    impl GroupGuard {
        fn spawn(script: &str) -> (Self, BufReader<std::process::ChildStdout>) {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let said = std::env::temp_dir().join(format!("relaunchstop-{}-{}.err", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            // fail-open-allow: a stderr file that does not open fails the test here
            let stderr = std::fs::OpenOptions::new().read(true).append(true).create_new(true).open(&said).expect("the child's stderr file");
            std::fs::remove_file(&said).expect("its name goes, the file stays open");
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(stderr.try_clone().expect("the child's stderr"))
                .process_group(0)
                .spawn()
                .expect("spawn test process group");
            let pgid = child.id() as i32;
            let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
            (Self { child: Some(child), pgid, stderr }, stdout)
        }

        /// The first line its script prints; when it ends with none, how it ended and what it said.
        fn handshake(&mut self, out: &mut BufReader<std::process::ChildStdout>) -> String {
            use std::io::{Read, Seek};
            let mut line = String::new();
            if out.read_line(&mut line).expect("read child handshake") > 0 { return line.trim().to_owned(); }
            let status = self.wait();
            let mut said = String::new();
            let read = self.stderr.rewind().and_then(|()| self.stderr.read_to_string(&mut said));
            panic!("child exited before handshake: {status}; stderr {said:?} ({read:?})");
        }

        fn pid(&self) -> i32 {
            self.pgid
        }

        fn wait(&mut self) -> std::process::ExitStatus {
            self.child.as_mut().expect("child still owned").wait().expect("wait child")
        }
    }

    impl Drop for GroupGuard {
        fn drop(&mut self) {
            if self.pgid > 1 {
                let _ = fleetd_infra::proc::signal_group(self.pgid, fleetd_infra::proc::SIGKILL);
            }
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Mimics a pane host like tmux whose `stop` closes the pane without ending a SIGHUP-immune process.
    struct FakeCloseHost {
        leader: i64,
        closed: AtomicBool,
    }

    impl FakeCloseHost {
        fn new(leader: i32) -> Self {
            Self { leader: i64::from(leader), closed: AtomicBool::new(false) }
        }
    }

    impl PaneHost for FakeCloseHost {
        fn name(&self) -> &str { "fake-tmux" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            Ok(vec![Pane { handle: "p1".into(), alive: true, leader: Some(self.leader), pty: Some("pty0".into()), ..Pane::default() }])
        }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Ok("p1".into()) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn send(&self, _handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> { Ok(()) }
        fn stop(&self, _handle: &str) -> Result<(), HostError> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Mimics an Orca-style host that keeps the tab (`Stopped::NotYet`) on `stop_in_place`.
    struct FakeKeepTabHost {
        leader: i64,
    }

    impl PaneHost for FakeKeepTabHost {
        fn name(&self) -> &str { "fake-orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
            Ok(vec![Pane { handle: "p1".into(), alive: true, leader: Some(self.leader), pty: Some("pty0".into()), ..Pane::default() }])
        }
        fn start(&self, _start: &Start) -> Result<String, HostError> { Ok("p1".into()) }
        fn tail(&self, _handle: &str, _lines: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn send(&self, _handle: &str, _text: &str, _enter: bool) -> Result<(), HostError> { Ok(()) }
        fn stop(&self, _handle: &str) -> Result<(), HostError> { Ok(()) }
        fn stop_in_place(&self, _handle: &str, _within_s: f64) -> Result<Stopped, HostError> {
            Ok(Stopped::NotYet)
        }
    }

    fn census_for(pid: i32, starttime: u64) -> Census {
        let mut census = Census::default();
        census.rows.push(crate::census::Row {
            pid,
            ppid: 1,
            starttime,
            comm: "opencode".into(),
            kind: crate::census::Kind::Vendor,
            cli: "vendor",
            seat: Some("demo".into()),
            home: None,
            attribution: "test",
            session: None,
            session_via: None,
            family_env: None,
            session_shared: false,
            harness_pid: None,
            cwd: None,
            pane: Some("p1".into()),
            leader: Some(pid),
            parent_pid: None,
            headless: false,
            child: false,
        });
        census.by_seat.insert("demo".into(), vec![pid]);
        census
    }

    fn stop_bounds() -> Bounds {
        Bounds {
            draft_wait_s: 0.0,
            settle_s: 0.0,
            exit_s: 20.0,
            look_s: 0.5,
            dialog: String::new(),
            tail_lines: 1,
            presence_settle_s: 0.0,
            questions: Vec::new(),
        }
    }

    /// The limit one of these tests gives the kernel's `wait_gone` for the event it waits on (the group is gone). It is
    /// a limit on waiting, never a budget the test spends: the group dies when it dies, and 2 s of wall clock is not
    /// the thing being waited for. The short stages stay short on purpose — they are what forces the escalation the
    /// test is about.
    const GONE_LIMIT: Duration = Duration::from_secs(60);

    /// Runs `stop_first` with a deterministic virtual clock plus one kernel `wait_gone` check per escalation stage
    /// (zero `std::thread::sleep`), so real signal delivery is observed deterministically without wall-clock races.
    fn run_stop_with_clock(
        host: &dyn PaneHost,
        census: &Census,
        how: &Stop<'_>,
        watch_pid: Option<u32>,
        term_wait: Duration,
        kill_wait: Duration,
    ) -> Result<Vec<String>, String> {
        let bounds = stop_bounds();
        let now = Cell::new(0.0f64);
        let waited_term = Cell::new(false);
        let waited_kill = Cell::new(false);
        let mut clock_now = || now.get();
        let mut clock_sleep = |dt: f64| {
            if let Some(pid) = watch_pid {
                let t = now.get();
                if t >= 2.0 && !waited_term.replace(true) {
                    let _ = fleetd_infra::wait::wait_gone(pid, Some(term_wait));
                } else if t >= 7.0 && !waited_kill.replace(true) {
                    let _ = fleetd_infra::wait::wait_gone(pid, Some(kill_wait));
                }
            }
            now.set(now.get() + dt);
        };
        let mut clock = BoxClock { sleep: &mut clock_sleep, now: &mut clock_now };
        stop_first(host, "demo", &Map::new(), census, Path::new("/proc"), how, &|| Ok(()), &bounds, "fleet seat stop", &mut clock)
    }

    // danger: stuck: "stopped" is said and what the agent started works on.
    #[test]
    fn a_stop_leaves_nothing_the_agent_started_running_unnamed() {
        let child = |trap: &str| format!("setsid sh -c '{trap} echo $$; exec sleep 60' &");
        let script = format!("{} {} {} wait", child(""), child("trap \"\" TERM HUP;"), child(""));
        let (mut group, mut out) = GroupGuard::spawn(&script);
        let mut started: Vec<i32> = (0..3).map(|_| group.handshake(&mut out).parse().expect("a child's pid")).collect();
        let theirs = started.pop().expect("three children");
        let (mut stranger, mut said) = GroupGuard::spawn("echo ready; exec sleep 60");
        assert_eq!(stranger.handshake(&mut said), "ready");
        let born = |pid: i32| crate::wake::relaunch::stat_info(Path::new("/proc"), pid).expect("a live process").1;
        let leader = group.pid();
        let mut census = census_for(leader, born(leader));
        let mut other = census.rows[0].clone();
        (other.pid, other.starttime, other.seat) = (theirs, born(theirs), Some("another".into()));
        census.rows.push(other);
        let (theirs_born, strangers_born) = (born(theirs), born(stranger.pid()));

        let wait = Duration::from_secs(5);
        let typed = run_stop_with_clock(&FakeCloseHost::new(leader), &census, &Stop::End, Some(leader as u32), wait, wait);
        let left: Vec<i32> = started.iter().copied().filter(|&p| !fleetd_infra::wait::wait_gone(p as u32, Some(Duration::from_secs(5))).expect("wait_gone")).collect();
        let (theirs_runs, stranger_runs) = (!ended(Path::new("/proc"), theirs, Some(theirs_born)), !ended(Path::new("/proc"), stranger.pid(), Some(strangers_born)));
        for pid in started.iter().chain([&theirs]) {
            let _ = fleetd_infra::proc::signal_group(*pid, fleetd_infra::proc::SIGKILL);
        }
        let typed = typed.expect("the agent ends");
        assert_eq!(left, Vec::<i32>::new(), "what it started runs on: {typed:?}");
        assert!(theirs_runs && stranger_runs, "another seat's ({theirs_runs}) and a stranger ({stranger_runs}) live: {typed:?}");
        assert!(typed.iter().any(|s| s.contains(&format!("pid {theirs} "))), "the one left running is named: {typed:?}");
    }

    #[test]
    fn stop_end_escalates_to_sigterm_and_cleans_up_process_group_children() {
        let (mut group, mut out) = GroupGuard::spawn(
            "trap '' HUP; sleep 300 >/dev/null 2>&1 & echo \"$!\"; wait",
        );
        let child_pid: u32 = group.handshake(&mut out).parse().expect("grandchild pid");
        let leader_pid = group.pid();
        let (_, leader_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), leader_pid)
            .expect("live leader stat_info");
        let census = census_for(leader_pid, leader_start);
        let host = FakeCloseHost::new(leader_pid);

        let typed = run_stop_with_clock(
            &host,
            &census,
            &Stop::End,
            Some(leader_pid as u32),
            GONE_LIMIT,
            GONE_LIMIT,
        )
        .expect("stop_first must terminate a SIGHUP-immune process group via SIGTERM");

        assert!(host.closed.load(Ordering::SeqCst), "pane was closed first");
        assert!(typed.iter().any(|s| s.contains("SIGTERM")), "expected SIGTERM in {typed:?}");
        assert!(!typed.iter().any(|s| s.contains("SIGKILL")), "clean SIGTERM exit must not escalate to SIGKILL: {typed:?}");
        let status = group.wait();
        assert_eq!(status.signal(), Some(fleetd_infra::proc::SIGTERM), "leader must end via SIGTERM: {status:?}");
        assert!(
            fleetd_infra::wait::wait_gone(child_pid, Some(Duration::from_secs(5))).expect("wait_gone child"),
            "process-group child {child_pid} must die with its leader"
        );
    }

    #[test]
    fn a_killed_seat_leaves_no_command_shell_behind() {
        let (mut group, mut out) = GroupGuard::spawn(
            "trap '' HUP TERM; setsid sh -c 'trap \"\" HUP; echo $$; : /shell-snapshots/snapshot-x; sleep 300; :' & wait",
        );
        let shell: u32 = group.handshake(&mut out).parse().expect("the shell's pid");
        let leader_pid = group.pid();
        let (_, leader_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), leader_pid).expect("live leader");
        let typed = run_stop_with_clock(
            &FakeCloseHost::new(leader_pid),
            &census_for(leader_pid, leader_start),
            &Stop::End,
            Some(leader_pid as u32),
            Duration::from_millis(100),
            GONE_LIMIT,
        )
        .expect("the seat ends");
        assert!(typed.iter().any(|s| s.contains("of its running commands")), "{typed:?}");
        group.wait();
        assert!(fleetd_infra::wait::wait_gone(shell, Some(Duration::from_secs(5))).expect("wait_gone"), "its command runs on: {shell}");
    }

    #[test]
    fn stop_end_escalates_to_sigkill_when_process_ignores_sigterm() {
        let (mut group, mut out) = GroupGuard::spawn(
            "trap '' HUP TERM; (trap '' HUP TERM; exec sleep 300) >/dev/null 2>&1 & echo \"$!\"; wait",
        );
        let child_pid: u32 = group.handshake(&mut out).parse().expect("grandchild pid");
        let leader_pid = group.pid();
        let (_, leader_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), leader_pid)
            .expect("live leader stat_info");
        let census = census_for(leader_pid, leader_start);
        let host = FakeCloseHost::new(leader_pid);

        let typed = run_stop_with_clock(
            &host,
            &census,
            &Stop::End,
            Some(leader_pid as u32),
            Duration::from_millis(100),
            GONE_LIMIT,
        )
        .expect("stop_first must fall back to SIGKILL when SIGTERM is ignored");

        assert!(typed.iter().any(|s| s.contains("SIGTERM")), "expected SIGTERM before SIGKILL: {typed:?}");
        assert!(typed.iter().any(|s| s.contains("SIGKILL")), "expected SIGKILL fallback in {typed:?}");
        let status = group.wait();
        assert_eq!(status.signal(), Some(fleetd_infra::proc::SIGKILL), "leader must end via SIGKILL: {status:?}");
        assert!(
            fleetd_infra::wait::wait_gone(child_pid, Some(Duration::from_secs(5))).expect("wait_gone child"),
            "SIGTERM-immune process-group child {child_pid} must die on SIGKILL"
        );
    }

    #[test]
    fn stop_end_signals_only_target_pid_when_not_group_leader() {
        let (mut group, mut out) = GroupGuard::spawn(
            "sleep 300 >/dev/null 2>&1 & t=$!; sleep 300 >/dev/null 2>&1 & b=$!; echo \"$t $b\"; wait",
        );
        let line = group.handshake(&mut out);
        let mut parts = line.split_whitespace();
        let target_pid: i32 = parts.next().expect("target pid").parse().expect("parse target");
        let bystander_pid: i32 = parts.next().expect("bystander pid").parse().expect("parse bystander");
        let (_, target_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), target_pid)
            .expect("target stat_info");
        let (_, bystander_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), bystander_pid)
            .expect("bystander stat_info");
        let census = census_for(target_pid, target_start);
        let host = FakeCloseHost::new(target_pid);

        let typed = run_stop_with_clock(
            &host,
            &census,
            &Stop::End,
            Some(target_pid as u32),
            GONE_LIMIT,
            GONE_LIMIT,
        )
        .expect("non-group-leader target must be signaled by pid");

        assert!(typed.iter().any(|s| s.contains("SIGTERM")), "expected SIGTERM in {typed:?}");
        assert!(
            fleetd_infra::wait::wait_gone(target_pid as u32, Some(Duration::from_secs(5))).expect("wait_gone target"),
            "target pid {target_pid} must be gone"
        );
        assert!(
            !ended(Path::new("/proc"), bystander_pid, Some(bystander_start)),
            "shared-group sibling {bystander_pid} must survive when target is not group leader"
        );
    }

    #[test]
    fn stop_end_spares_recycled_pid_and_refuses_self_pid_and_pgid() {
        // 1. Recycled PID: mismatched start time must leave the unrelated live process untouched.
        let (mut bystander, mut out) = GroupGuard::spawn("echo ready; exec sleep 300");
        assert_eq!(bystander.handshake(&mut out), "ready");
        let bystander_pid = bystander.pid();
        let (_, real_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), bystander_pid)
            .expect("bystander stat_info");
        let stale_census = census_for(bystander_pid, real_start.wrapping_add(1));
        let host = FakeCloseHost::new(bystander_pid);
        let _ = run_stop_with_clock(&host, &stale_census, &Stop::End, None, Duration::ZERO, Duration::ZERO);
        assert!(
            !ended(Path::new("/proc"), bystander_pid, Some(real_start)),
            "recycled pid {bystander_pid} with mismatched starttime must never be signaled"
        );

        // 2. Own PID: stop_first must refuse to signal itself and return still-running, and a command this process runs
        // lives on with it.
        let (mut command, mut out) = GroupGuard::spawn(": /shell-snapshots/snapshot-x; echo ready; sleep 300; :");
        assert_eq!(command.handshake(&mut out), "ready");
        let command_pid = command.pid();
        let (_, command_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), command_pid).expect("command stat_info");
        let own_pid = std::process::id() as i32;
        let (_, own_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), own_pid)
            .expect("own stat_info");
        let self_census = census_for(own_pid, own_start);
        let self_host = FakeCloseHost::new(own_pid);
        let err = run_stop_with_clock(&self_host, &self_census, &Stop::End, None, Duration::ZERO, Duration::ZERO)
            .expect_err("self pid must never be signaled");
        assert!(err.contains("still running") && !err.contains("SIGTERM") && !err.contains("SIGKILL"), "{err}");

        assert!(!ended(Path::new("/proc"), command_pid, Some(command_start)), "a command of a process no stop may signal was ended");

        // 3. Own PGID (when distinct from own PID, e.g. test runner process group leader): must never be signaled.
        // fail-open-allow: test reads own /proc/self/stat to obtain test runner pgid
        let own_pgid = std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|raw| raw.rsplit_once(')').and_then(|(_, tail)| tail.split_whitespace().nth(2)?.parse::<i32>().ok()))
            .filter(|&pg| pg > 1 && pg != own_pid);
        if let Some(own_pgid) = own_pgid {
            if let Ok((_, pgid_start)) = crate::wake::relaunch::stat_info(Path::new("/proc"), own_pgid) {
                let pgid_census = census_for(own_pgid, pgid_start);
                let pgid_host = FakeCloseHost::new(own_pgid);
                let err = run_stop_with_clock(&pgid_host, &pgid_census, &Stop::End, None, Duration::ZERO, Duration::ZERO)
                    .expect_err("own pgid leader must never be signaled");
                assert!(err.contains("still running") && !err.contains("SIGTERM") && !err.contains("SIGKILL"), "{err}");
                assert!(!ended(Path::new("/proc"), own_pgid, Some(pgid_start)), "own pgid leader must remain alive");
            }
        }
    }

    #[test]
    fn stop_close_escalates_after_pane_closed_but_not_when_tab_kept() {
        // 1. Host closed the pane (tmux `relaunch --no-drain`): surviving process escalates via SIGTERM.
        let (mut group, mut out) = GroupGuard::spawn("trap '' HUP; echo ready; exec sleep 300");
        assert_eq!(group.handshake(&mut out), "ready");
        let leader_pid = group.pid();
        let (_, leader_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), leader_pid)
            .expect("leader stat_info");
        let census = census_for(leader_pid, leader_start);
        let close_host = FakeCloseHost::new(leader_pid);
        let typed = run_stop_with_clock(
            &close_host,
            &census,
            &Stop::Close,
            Some(leader_pid as u32),
            GONE_LIMIT,
            GONE_LIMIT,
        )
        .expect("Stop::Close after Stopped::Closed must escalate to SIGTERM");
        assert!(typed.iter().any(|s| s.contains("SIGTERM")), "{typed:?}");
        let status = group.wait();
        assert_eq!(status.signal(), Some(fleetd_infra::proc::SIGTERM), "{status:?}");

        // 2. Host kept the tab (`Stopped::NotYet`, Orca same-pane): Stop::Close must NOT signal the process.
        let (mut kept, mut out2) = GroupGuard::spawn("echo ready; exec sleep 300");
        assert_eq!(kept.handshake(&mut out2), "ready");
        let kept_pid = kept.pid();
        let (_, kept_start) = crate::wake::relaunch::stat_info(Path::new("/proc"), kept_pid)
            .expect("kept stat_info");
        let kept_census = census_for(kept_pid, kept_start);
        let keep_host = FakeKeepTabHost { leader: i64::from(kept_pid) };
        let err = run_stop_with_clock(&keep_host, &kept_census, &Stop::Close, None, Duration::ZERO, Duration::ZERO)
            .expect_err("Stop::Close with Stopped::NotYet must keep the tab and refuse without signaling");
        assert!(err.contains("still running") && !err.contains("SIGTERM") && !err.contains("SIGKILL"), "{err}");
        assert!(!ended(Path::new("/proc"), kept_pid, Some(kept_start)), "process in kept tab must remain alive");
    }
}
