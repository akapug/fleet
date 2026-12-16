//! `fleet seat relaunch`'s stop-first: the seat's old process ends before its new one starts, so a seat never runs twice.
//!
//! Each step is gen3 fleetd/seats/verbs.py at 44710a080e:
//! - the seat's live harness pids, by the census's main rows and the holders of its session (`_harness_pids`, :4374-4385);
//! - its pane, by PID custody first: only a pane whose host names its leader, and whose leader is one of this seat's own
//!   processes, is typed into or closed; a foreign or unknown leader refuses with nothing typed (`_relaunch_target_pane`,
//!   :4386-4423);
//! - `--now` (`_interrupt_and_start`, :4429-4488): the input box is proved empty before the Escape (:4452-4458), ONE
//!   Escape (:4459-4465, interrupts.py:234-263), `seats.relaunch_now_settle_s` (:4466), the box proved empty again inside
//!   the same `seats.relaunch_draft_wait_s` bound, since an interrupted turn can hand its queued words back (:4467-4469),
//!   then the family's exit text with Enter (:4470-4472, harnesses.py:1094-1099). A person's draft is waited out through
//!   [`crate::host::wait_empty`] (presence.py `wait_empty`) and refused naming it; Ctrl+U is never typed (:4841-4847);
//! - `--no-drain`: its pane's process is ended, the tab kept where the host can ([`PaneHost::stop_in_place`]; gen3 closed the pane,
//!   `_relaunch_run` :4740-4762 -> `_launch`'s stop-first arm, `_stop_pane` :2707). A process that does not end in the
//!   bound keeps its tab: closing the pane sends it nothing stronger (Orca 1.4.310) and would cost the seat its place;
//! - neither (a claude seat): its exit is typed with no Escape and Claude Code holds it to the turn end; the seat waker
//!   starts the seat once its process is gone (crate::relaunchqueue), through the same [`custody_pane`];
//! - then `_await_exit` (:4498-4522): wait `seats.relaunch_now_exit_s` for every pid to end, looking every
//!   `seats.relaunch_now_look_s` and confirming the harness's exit dialog (`seats.relaunch_now_dialog`) once with Enter
//!   when its tail shows it. A process still alive then is refused naming its pid, and nothing is started (:4476-4480).
//!
//! gen3 starts right after a `--no-drain` close; this port waits for the process there too, so a host whose close leaves the
//! harness running cannot make a second one. One bound covers the pane's wait and the process's.
//!
//! NOT CARRIED: gen3's interrupt note and DM (interrupts.py `leave`/`mark`, :242-262; gen5 ports no interrupts module, so
//! the Escape goes in with no note), and Orca's `capture_pane`/`replace` custody (:4448-4453, `_launch` :2604-2611): gen5's
//! start makes a new pane once the old process is proved gone.

use crate::census::Census;
use crate::host::{BoxClock, HostError, PaneHost, Settings, Stopped};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// How long `--now` waits for the seat's input box to hold no person's text (gen3 `DRAFT_WAIT`, verbs.py:4847).
pub const DRAFT_WAIT: &str = "seats.relaunch_draft_wait_s";
/// The keys `--now` types raw: Escape interrupts a turn (one only: two on an empty input open the rewind menu), a carriage
/// return confirms the exit dialog (gen3 `ESCAPE, ENTER`, verbs.py:4844).
pub const ESCAPE: &str = "\u{1b}";
pub const ENTER: &str = "\r";

/// How the old process is ended.
pub enum Stop<'a> {
    /// `--now`: Escape, then the family's exit text, each once the box holds no person's draft.
    Interrupt { exit_text: &'a str },
    /// `--no-drain`: its pane's process is ended, and its tab kept where the host can.
    Close,
    /// `fleet seat stop` and `close`: as [`Stop::Close`] for half the bound, then the pane is closed.
    End,
}

/// The bounds a stop-first reads, all settings (`fleetd/defaults.d/seats.json`; gen5's catalog `shipped_fleet.json`).
pub struct Bounds {
    pub draft_wait_s: f64,
    pub settle_s: f64,
    pub exit_s: f64,
    pub look_s: f64,
    pub dialog: String,
    pub tail_lines: usize,
    pub presence_settle_s: f64,
}

impl Bounds {
    /// Every bound, or the first one that does not read (a relaunch then refuses, nothing typed).
    pub fn read(settings: &dyn Settings) -> Result<Bounds, HostError> {
        let finite = |key: &str| -> Result<f64, HostError> {
            let v = settings.number(key)?;
            if v.is_finite() { Ok(v) } else { Err(HostError::unreadable(format!("{key} must be finite"))) }
        };
        Ok(Bounds {
            draft_wait_s: finite(DRAFT_WAIT)?,
            settle_s: finite("seats.relaunch_now_settle_s")?,
            exit_s: finite("seats.relaunch_now_exit_s")?,
            look_s: finite("seats.relaunch_now_look_s")?,
            dialog: settings.text("seats.relaunch_now_dialog")?,
            tail_lines: finite("seats.pane_tail_lines")?.max(1.0) as usize,
            presence_settle_s: finite("seats.presence_settle_s")?,
        })
    }
}

/// What a family types to end its CLI at its prompt: a claude seat's `seats.relaunch_now_exit_text`, a vendor CLI's
/// family word, else `None` (`--now` cannot end it by its pane; gen3 `harnesses.exit_text`, harnesses.py:1094-1099).
pub fn exit_text(record: &Map<String, Value>, settings: &dyn Settings) -> Option<String> {
    match record.get("harness").and_then(Value::as_str) {
        Some("claude" | "claude-native" | "claude-proxy") => settings.text("seats.relaunch_now_exit_text").ok().filter(|t| !t.is_empty()),
        Some(crate::recipe::VENDOR_CLI) => crate::recipe::family_of(record).and_then(|f| f.exit_text).map(str::to_owned),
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
    let holders = crate::wake::relaunch::session_holders(record, proc_root).unwrap_or_default();
    for pid in unrowed.chain(holders) {
        old.pids.entry(pid).or_insert_with(|| crate::wake::relaunch::stat_info(proc_root, pid).ok().map(|(_, born)| born));
    }
    old.leaders.extend(old.pids.keys().map(|p| i64::from(*p)));
    old
}

/// Whether `pid` is the one process a relaunch of `seat` would end: `--expect-pid` (gen3 verbs.py `_expect_held`, fleet-codex
/// 11-27), asked by the callers that judged ONE process (crate::seatmem, crate::harnessver), so a seat that came back on
/// another process since, or that runs two, is left alone. Read from the census the stop itself acts on
/// ([`custody_pane`]), so the process proven here is the one typed into or closed. Its main processes decide; a holder of
/// its session decides only when the census names none (a vendor CLI proven live by its family's own lock).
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
pub(crate) fn ended(proc_root: &Path, pid: i32, born: Option<u64>) -> bool {
    match crate::wake::relaunch::stat_info(proc_root, pid) {
        Err(std::io::ErrorKind::NotFound) => true,
        Err(_) => false,
        Ok((state, _)) if state == "Z" => true,
        Ok((_, now)) => born.is_some_and(|b| b != now),
    }
}

/// The pane `seat`'s live process runs in, by PID custody, and that process's pids with the start time each was seen at:
/// `Ok((handle, pids))`, else `Err(why)` naming what did not prove, with nothing typed. The one custody read every key a
/// relaunch types goes through: `--now`'s Escape and exit, `--no-drain`'s close, and the queued relaunch's exit
/// (crate::relaunchqueue). `verb` heads each refusal.
pub fn custody_pane(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, verb: &str) -> Result<(String, BTreeMap<i32, Option<u64>>), String> {
    custody_target(host, seat, record, census, proc_root, verb).map(|(pane, pids)| (pane.handle, pids))
}

fn custody_target(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, verb: &str) -> Result<(crate::host::Pane, BTreeMap<i32, Option<u64>>), String> {
    let old = old_processes(seat, record, census, proc_root);
    if old.pids.is_empty() {
        return Err(format!("{verb}: {seat}'s process is live by its family's proof, but no pid names it, so nothing can be typed into its pane or waited on; nothing was typed, stopped or started"));
    }
    let runs = pid_list(&old.pids);
    let panes = host.list(None).map_err(|e| format!("{verb}: {seat} runs ({runs}) but its pane host did not answer ({e}), so nothing was typed into it, nothing was stopped and nothing was started"))?;
    // A HANDLE IS NEVER IDENTITY (gen3 :4402-4407): the env and record handles only find a candidate; the host's leader for
    // it must be one of this seat's own processes before a key goes in.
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
            .is_ok_and(|(state, at)| state != "Z" && *born == Some(at))
    })
}

/// The way past a box `--now` will not type over (12-12 18:52Z and 19:45Z, fleet-rebuild-qwen: a pi box held 1410 chars,
/// `--now` refused twice after 120 s and the pi pid ran on): `--no-drain` ends the pane's process whatever its box
/// holds, and the text in it goes with the process.
fn past_a_held_box(seat: &str) -> String {
    format!("`fleet seat relaunch {seat} --no-drain` ends its pane's process instead, with what its box holds")
}

/// What a stop refused by its `still` says: the seat may be stopped only between turns, and it no longer reads so.
pub const TURN_STARTED: &str = "a turn started, or its turn did not read, at its stop";

/// End `seat`'s live process `how` and wait for it: `Ok(typed)` (what went into its pane) once every one of its processes
/// is gone, else `Err(why)`, with nothing started. `still` is asked last before the first key or close: an `Err` of it
/// leaves the process untouched ([`TURN_STARTED`]). `verb` heads each refusal (`fleet seat relaunch --now`).
#[allow(clippy::too_many_arguments)] // gen3 `_interrupt_and_start`'s own inputs (verbs.py:4429): seat, record, census, pane host, bounds
pub fn stop_first(host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, census: &Census, proc_root: &Path, how: &Stop<'_>, still: &dyn Fn() -> Result<(), String>, bounds: &Bounds, verb: &str, clock: &mut BoxClock<'_>) -> Result<Vec<String>, String> {
    let (target, pids) = custody_target(host, seat, record, census, proc_root, verb)?;
    let handle = target.handle.clone();
    let still = || still().map_err(|why| format!("{verb}: {seat}: {TURN_STARTED} ({why}); nothing was typed, stopped or started"));
    let mut typed: Vec<String> = Vec::new();
    let refused_key = |e: HostError, typed: &[String]| format!("{verb}: the pane host refused what was typed into {seat} ({e}), after {}; nothing was started",
        if typed.is_empty() { "nothing".to_owned() } else { typed.join(", ") })
        + &if e.code() == Some(crate::cliprompt::ASKING) { format!("; {}", past_a_held_box(seat)) } else { String::new() };
    let exit_s = if bounds.exit_s.is_finite() { bounds.exit_s.max(0.0) } else { 0.0 };
    let mut deadline = (clock.now)() + exit_s;
    match how {
        Stop::Interrupt { exit_text } => {
            let why = format!("`fleet seat relaunch {seat} --now`");
            let box_deadline = (clock.now)() + bounds.draft_wait_s.max(0.0);
            let held = crate::host::wait_empty(host, &handle, box_deadline - (clock.now)(), &why, DRAFT_WAIT, bounds.presence_settle_s, clock).map_err(|e| refused_key(e, &typed))?;
            if let Some(held) = held {
                return Err(format!("{verb}: {seat}: {held}; nothing was typed into it, nothing was stopped and nothing was started. Ask again once the box is empty; {}", past_a_held_box(seat)));
            }
            still()?;
            host.send(&handle, ESCAPE, false).map_err(|e| refused_key(e, &typed))?;
            typed.push("Escape".to_owned());
            (clock.sleep)(bounds.settle_s.max(0.0));
            let held = crate::host::wait_empty(host, &handle, box_deadline - (clock.now)(), &why, DRAFT_WAIT, bounds.presence_settle_s, clock).map_err(|e| refused_key(e, &typed))?;
            if let Some(held) = held {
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
                Stopped::InPlace => format!("the process in its pane {handle} ended, its tab kept"),
                Stopped::NotYet if ends && still_in_pane(host, &target, &pids, census, proc_root, deadline - (clock.now)()) => {
                    host.stop(&handle).map_err(refused)?;
                    format!("its pane {handle} closed (its process had not ended)")
                }
                Stopped::NotYet => format!("a stop of the process in its pane {handle}, its tab kept"),
                Stopped::Closed(why) if why.is_empty() => format!("its pane {handle} closed"),
                Stopped::Closed(why) => format!("its pane {handle} closed ({why})"),
            });
        }
    }
    // gen3 `_await_exit` (:4498-4522).
    let look_s = if bounds.look_s.is_finite() { bounds.look_s.max(0.01) } else { 0.01 };
    let mut confirmed = bounds.dialog.is_empty() || !matches!(how, Stop::Interrupt { .. });
    let mut live = pids;
    loop {
        live.retain(|pid, born| !ended(proc_root, *pid, *born));
        let left = deadline - (clock.now)();
        if live.is_empty() {
            return Ok(typed);
        }
        if !left.is_finite() || left <= 0.0 {
            return Err(format!("{verb}: {seat} is still running after {}s, seats.relaunch_now_exit_s ({}); it was sent {} and nothing was started, so the seat never runs twice. Once it has ended, `fleet seat relaunch {seat}` starts it; `fleet seat stop {seat}` ends it by its pane",
                bounds.exit_s, pid_list(&live), typed.join(", ")));
        }
        (clock.sleep)(left.min(look_s));
        if !confirmed && host.tail(&handle, bounds.tail_lines).is_ok_and(|tail| tail.contains(&bounds.dialog)) && host.send(&handle, ENTER, false).is_ok() {
            typed.push("Enter (its exit dialog)".to_owned());
            confirmed = true;
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::host::{Pane, Start};

    use std::sync::atomic::{AtomicBool, Ordering};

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
            dialog: String::new(), tail_lines: 1, presence_settle_s: 0.0 };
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
}
